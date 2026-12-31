#!/usr/bin/env python3
"""ci-local: the projects' CI, run on Murph beside (or, on a private repository, instead of) GitHub Actions (RAL-144).

Watches the repositories in repos.toml. For each push to main, and each open pull request whose
branch lives in the same repository (never a fork's), it checks out the commit, runs the jobs its
`.ci/local.toml` lists, each capped in its own systemd scope, and posts one commit status per job
to GitHub, named `local/<job>`. See docs/ci-local.md.

  ci_local.py serve                       watch and run (what the systemd unit runs)
  ci_local.py run <repo> <sha> [--post]   run one commit's jobs by hand; posts only with --post
  ci_local.py check-config <checkout>     the drift check: every workflow job mapped or manual

Standard library only (Python 3.11+), so the runner needs nothing installed.
"""

from __future__ import annotations

import argparse
import concurrent.futures
import contextlib
import fcntl
import itertools
import json
import os
import re
import shlex
import shutil
import subprocess
import sys
import threading
import time
import tomllib
import urllib.error
import urllib.request
from dataclasses import dataclass, field
from pathlib import Path

HERE = Path(__file__).resolve().parent
HOME = Path.home()
ROOT = Path(os.environ.get("CI_LOCAL_ROOT", HOME / ".cache" / "ci"))
SLOTS_FILE = Path(os.environ.get("CI_LOCAL_SLOTS_FILE", HOME / ".config" / "ci-local.slots"))
DEFAULT_SLOTS = 2
# RAL-333: how many runs of a repository's job may go side by side, each in a target directory of its own (a "lane"), as
# lines of `rally/check 2`; and which pull requests go first, in order, as lines of `rally 426`. Both are read at each
# turn, so either can be changed while the runner works.
LANES_FILE = Path(os.environ.get("CI_LOCAL_LANES_FILE", HOME / ".config" / "ci-local.lanes"))
FIRST_FILE = Path(os.environ.get("CI_LOCAL_FIRST_FILE", HOME / ".config" / "ci-local.first"))
MAX_LANES = 4
# RAL-248: the most the cargo target directories under ROOT/target may hold together, in GB, read
# from this file before each prune (like the slots); and how long one may go unused.
TARGET_CAP_FILE = Path(os.environ.get("CI_LOCAL_TARGET_CAP_FILE",
                                      HOME / ".config" / "ci-local.target-cap"))
# Sized from 12-18's targets (RAL-249): marshal's four 71 G, rally's 29 G, RootyRoopsDAW's 5.9 G, so
# about 106 G for the repositories it builds. Under that, every prune would evict a target the next
# run rebuilds.
DEFAULT_TARGET_CAP_GB = 120
TARGET_IDLE_DAYS = 14
PRUNE_EVERY = 3600              # seconds between prunes while serving
ARTIFACT_KEEP_DAYS = 3          # an artifact of a crate rebuilt since is kept this long (RAL-256)
USED_STAMP = ".ci-local-used"   # touched in a target directory each time a job takes it
POLL_SECONDS = 60
# RAL-259: written by rename at the end of every poll, for the watchdog (ci_local_watchdog.py).
HEARTBEAT = Path(os.environ.get("CI_LOCAL_HEARTBEAT", ROOT / "heartbeat.json"))
# Below this many requests left in the hour, the poller sleeps until GitHub's reset time.
RATE_FLOOR = 300
# While GitHub refuses the token (RAL-236), the poller tries again after twice the last wait,
# from two polls up to this, rather than every poll.
AUTH_BACKOFF_CAP = 30 * 60
# The Rally CLI the token alarm is raised and closed with, and the name it's declared under.
RALLY = os.environ.get("CI_LOCAL_RALLY", "rally")
ALARM_NAME = "ci-local"
# New jobs wait while the machine has less than this free (Murph has no swap, /tmp is RAM).
MEM_FLOOR_KB = 6 * 1024 * 1024
# While Josh's game window is open: one job at a time, at the lowest priority, on less CPU.
PLAY_CPU_QUOTA = "200%"
PLAY_PATTERN = re.compile(r"godot( [^ ]+)* --path \S*/Documents/GitHub/Discoteque(-play)?( |$)")
CONFIG_PATH = ".ci/local.toml"
API = "https://api.github.com"
# Triggers a workflow may keep (RAL-144: none of them spends minutes on its own).
ALLOWED_TRIGGERS = {"workflow_dispatch", "workflow_call"}
# Runner labels that bill even on a public repository: GitHub's larger runners, named with their
# size, such as `ubuntu-latest-4-cores` or `windows-2022-xlarge`.
PAID_RUNNER = re.compile(r"(^|-)(x*large|\d+-cores?|gpu)($|-)")


def log(*parts: object) -> None:
    stamp = time.strftime("%Y-%m-%d %H:%M:%S")
    print(stamp, *parts, flush=True)


# --- Configuration ---------------------------------------------------------------------------


@dataclass
class Job:
    name: str
    run: str = ""
    mem: str = "6G"
    cpu: str = "400%"
    timeout_min: float = 30
    env: dict[str, str] = field(default_factory=dict)
    postgres: bool = False      # a scratch Postgres cluster, its URL in $CI_POSTGRES_URL
    manual: str = ""            # non-empty: not run here, and why (macOS, Windows, ...)
    needs: list[str] = field(default_factory=list)  # an aggregate: passes when all of these pass


@dataclass
class RepoConfig:
    workflows: list[str]
    jobs: dict[str, Job]
    exempt: dict[str, str] = field(default_factory=dict)   # workflow -> why it may keep a trigger
    # Why GitHub's hosted runs may stay on (a public repository, where standard runners bill
    # nothing); empty when every workflow must be dispatch-only.
    hosted_runs: str = ""

    def runnable(self) -> list[Job]:
        """Jobs with commands to run here (not manual, not aggregates)."""
        return [j for j in self.jobs.values() if j.run]

    def aggregates(self) -> list[Job]:
        return [j for j in self.jobs.values() if j.needs]


def parse_config(text: str) -> RepoConfig:
    data = tomllib.loads(text)
    unknown = set(data) - {"workflows", "jobs", "exempt", "hosted_runs"}
    if unknown:
        raise ValueError(f"unknown keys in {CONFIG_PATH}: {sorted(unknown)}")
    jobs: dict[str, Job] = {}
    for name, spec in data.get("jobs", {}).items():
        extra = set(spec) - {"run", "mem", "cpu", "timeout_min", "env", "postgres", "manual",
                             "needs"}
        if extra:
            raise ValueError(f"job {name}: unknown keys {sorted(extra)}")
        job = Job(name=name, **spec)
        if [bool(job.run), bool(job.manual), bool(job.needs)].count(True) != 1:
            raise ValueError(f"job {name}: give exactly one of `run`, `manual` or `needs`")
        if not re.fullmatch(r"[A-Za-z0-9_.-]+", name):
            raise ValueError(f"job {name}: names are letters, digits, '.', '_' and '-'")
        jobs[name] = job
    if not jobs:
        raise ValueError(f"{CONFIG_PATH} lists no jobs")
    for job in jobs.values():
        for n in job.needs:
            if n not in jobs or not jobs[n].run:
                raise ValueError(f"job {job.name}: needs `{n}`, which isn't a job run here")
    exempt = dict(data.get("exempt", {}))
    for wf, why in exempt.items():
        if not isinstance(why, str) or not why.strip():
            raise ValueError(f"exempt workflow {wf}: say why")
    hosted_runs = data.get("hosted_runs", "")
    if "hosted_runs" in data and (not isinstance(hosted_runs, str) or not hosted_runs.strip()):
        raise ValueError("hosted_runs: say why GitHub's hosted runs may stay on")
    return RepoConfig(workflows=list(data.get("workflows", [])), jobs=jobs, exempt=exempt,
                      hosted_runs=hosted_runs)


def load_repos(path: Path = HERE / "repos.toml") -> dict[str, str]:
    """Name -> owner/repo."""
    data = tomllib.loads(path.read_text())
    return {name: spec["github"] for name, spec in data["repos"].items()}


# --- The drift check -------------------------------------------------------------------------


def workflow_triggers(doc: dict) -> set[str]:
    # YAML 1.1 reads a bare `on:` key as the boolean True.
    on = doc.get("on", doc.get(True))
    if isinstance(on, str):
        return {on}
    if isinstance(on, list):
        return set(on)
    if isinstance(on, dict):
        return set(on)
    return set()


def ungated_jobs(doc: dict) -> set[str]:
    """Jobs that could run here. A job is gated when its `if` names `github.repository ==`, or when
    every job it needs is gated and its `if` can't override a skipped need (no always(),
    failure() or cancelled())."""
    jobs = doc.get("jobs") or {}
    gated: dict[str, bool] = {}

    def is_gated(name: str, seen: frozenset = frozenset()) -> bool:
        if name in gated:
            return gated[name]
        spec = jobs.get(name) or {}
        cond = re.sub(r"\s+", " ", str(spec.get("if", "")))
        needs = spec.get("needs") or []
        needs = [needs] if isinstance(needs, str) else list(needs)
        if re.search(r"github\.repository ?==", cond):
            ok = True
        elif needs and name not in seen and not re.search(r"always\(\)|failure\(\)|cancelled\(\)", cond):
            ok = all(is_gated(n, seen | {name}) for n in needs)
        else:
            ok = False
        gated[name] = ok
        return ok

    return {j for j in jobs if not is_gated(j)}


def paid_runners(doc: dict) -> list[tuple[str, str]]:
    """(job, label) for each job whose `runs-on` names a larger runner, which bills even on a
    public repository."""
    found = []
    for name, spec in (doc.get("jobs") or {}).items():
        runs_on = (spec or {}).get("runs-on", [])
        if isinstance(runs_on, dict):
            runs_on = runs_on.get("labels", [])
        labels = [runs_on] if isinstance(runs_on, str) else list(runs_on or [])
        found += [(name, str(label)) for label in labels if PAID_RUNNER.search(str(label))]
    return found


def check_config(checkout: Path, public: bool | None = None) -> list[str]:
    """Problems with a checkout's local CI config; empty when it's in step with its workflows.

    `public` is GitHub's answer for the repository: True public, False private, None not
    confirmed. A checkout declares `hosted_runs` itself, so it's honoured only when GitHub says the
    repository is public; otherwise it's a problem, and the workflows are held to the
    dispatch-only rule as if it weren't there (a private repository's hosted runs bill)."""
    import yaml  # only the drift check needs it; the runner itself doesn't

    cfg_file = checkout / CONFIG_PATH
    if not cfg_file.exists():
        return [f"no {CONFIG_PATH}"]
    try:
        cfg = parse_config(cfg_file.read_text())
    except (ValueError, tomllib.TOMLDecodeError) as e:
        return [f"{CONFIG_PATH}: {e}"]
    problems = []
    hosted = bool(cfg.hosted_runs) and public is True
    if cfg.hosted_runs and public is False:
        # Not worded `.ci/local.toml: ...`: that prefix means the config can't be read at all, and
        # stops every job; this only holds the workflows to the dispatch-only rule.
        problems.append("hosted_runs set on a private repository, where GitHub's hosted runs bill "
                        "minutes")
    elif cfg.hosted_runs and public is None:
        problems.append("hosted_runs is set, but couldn't confirm with GitHub that the repository "
                        "is public")
    wf_dir = checkout / ".github" / "workflows"
    on_disk = sorted(p.name for p in wf_dir.glob("*.y*ml")) if wf_dir.is_dir() else []
    for name in on_disk:
        doc = yaml.safe_load((wf_dir / name).read_text()) or {}
        spend = workflow_triggers(doc) - ALLOWED_TRIGGERS
        if hosted:
            # A public repository's standard runners bill nothing, so its workflows keep their
            # triggers; only a larger runner would spend.
            for job, label in paid_runners(doc):
                problems.append(f"{name}: job `{job}` runs on `{label}`, a larger runner, which "
                                f"bills even on a public repository")
        elif spend and name in cfg.exempt:
            # Allowed only when no job can run here: each is gated to another repository (marshal's
            # upstream workflows, kept as upstream wrote them, run on upstream's runners only).
            for job in sorted(ungated_jobs(doc)):
                problems.append(f"{name}: exempt, but job `{job}` isn't gated to another "
                                f"repository (`if: github.repository == ...`), so it would run")
        elif spend:
            problems.append(f"{name}: triggers {sorted(spend)} would run on GitHub's runners; "
                            f"keep only {sorted(ALLOWED_TRIGGERS)}")
    for name in cfg.exempt:
        if name not in on_disk:
            problems.append(f"{CONFIG_PATH} exempts workflow {name}, which isn't there")
    for name in cfg.workflows:
        path = wf_dir / name
        if not path.exists():
            problems.append(f"{CONFIG_PATH} names workflow {name}, which isn't there")
            continue
        doc = yaml.safe_load(path.read_text()) or {}
        for job in doc.get("jobs", {}):
            if job not in cfg.jobs:
                problems.append(f"{name}: job `{job}` is neither run here nor marked manual "
                                f"in {CONFIG_PATH}")
    return problems


# --- GitHub ----------------------------------------------------------------------------------


class GitHub:
    """The few calls the runner needs, with ETags and a rate-limit floor."""

    def __init__(self, token: str | None, opener=urllib.request.urlopen):
        self.token = token
        self.opener = opener
        self.etags: dict[str, tuple[str, object]] = {}
        self.remaining: int | None = None
        self.reset_at: float = 0.0
        self.lock = threading.Lock()

    def _request(self, method: str, path: str, body: dict | None = None,
                 conditional: bool = False):
        url = API + path
        req = urllib.request.Request(url, method=method)
        if self.token:      # none: only public answers, as for anyone
            req.add_header("Authorization", f"Bearer {self.token}")
        req.add_header("Accept", "application/vnd.github+json")
        req.add_header("X-GitHub-Api-Version", "2022-11-28")
        req.add_header("User-Agent", "ci-local")
        cached = self.etags.get(url) if conditional else None
        if cached:
            req.add_header("If-None-Match", cached[0])
        data = None
        if body is not None:
            data = json.dumps(body).encode()
            req.add_header("Content-Type", "application/json")
        try:
            with self.opener(req, data=data, timeout=30) as resp:
                self._note_limits(resp.headers)
                payload = json.loads(resp.read() or b"null")
                if conditional and resp.headers.get("ETag"):
                    self.etags[url] = (resp.headers["ETag"], payload)
                return payload
        except urllib.error.HTTPError as e:
            self._note_limits(e.headers)
            if e.code == 304 and cached:      # unchanged: free, and the cached answer stands
                return cached[1]
            raise

    def _note_limits(self, headers) -> None:
        if headers is None:
            return
        with self.lock:
            if headers.get("X-RateLimit-Remaining") is not None:
                self.remaining = int(headers["X-RateLimit-Remaining"])
            if headers.get("X-RateLimit-Reset") is not None:
                self.reset_at = float(headers["X-RateLimit-Reset"])

    def backoff_seconds(self, now: float | None = None) -> float:
        """How long to wait before polling again because of the rate limit (0: go ahead)."""
        now = time.time() if now is None else now
        if self.remaining is not None and self.remaining < RATE_FLOOR and self.reset_at > now:
            return self.reset_at - now + 5
        return 0.0

    def heads(self, full: str) -> list[dict]:
        """What to test: main's head and each open pull request's head, marked fork or not."""
        out = []
        main = self._request("GET", f"/repos/{full}/branches/main", conditional=True)
        out.append({"sha": main["commit"]["sha"], "ref": "main", "fork": False})
        pulls = self._request("GET", f"/repos/{full}/pulls?state=open&per_page=100",
                              conditional=True)
        for pr in pulls:
            head_repo = (pr.get("head") or {}).get("repo") or {}
            out.append({
                "sha": pr["head"]["sha"],
                "ref": f"pull/{pr['number']}",
                "fork": head_repo.get("full_name") != full,
            })
        return out

    def is_public(self, full: str) -> bool | None:
        """GitHub's word on whether the repository is public: True or False, or None when it
        couldn't be asked or didn't say (a private repository asked without a token is a 404)."""
        try:
            repo = self._request("GET", f"/repos/{full}", conditional=True)
        except urllib.error.HTTPError as e:
            if self.token and refused(e):
                # A dead token says nothing about the repository (RAL-236): a public one answers
                # anyone, so ask as anyone rather than fail local/ci-config for want of a token.
                log(f"{full}: GitHub refused the token reading the repository's visibility; "
                    f"asking without it")
                return GitHub(None, opener=self.opener).is_public(full)
            log(f"{full}: couldn't read the repository's visibility: {e}")
            return None
        except (urllib.error.URLError, OSError, ValueError) as e:
            log(f"{full}: couldn't read the repository's visibility: {e}")
            return None
        if not isinstance(repo, dict) or not isinstance(repo.get("private"), bool):
            return None
        return repo["private"] is False and repo.get("visibility", "public") == "public"

    def post_status(self, full: str, sha: str, context: str, state: str, description: str):
        body = {"state": state, "context": context, "description": description[:140]}
        return self._request("POST", f"/repos/{full}/statuses/{sha}", body)


# How long to wait on a rate limit that doesn't say (GitHub's secondary limit without Retry-After):
# the crew's standing rule for a 403.
LIMIT_WAIT = 5 * 60
RATE_WORDS = re.compile(r"rate limit|abuse", re.I)


def github_error(e: Exception) -> tuple[str, float]:
    """What a refusal from GitHub means for the poller (RAL-236), and for a limit how long to wait:

    - `refused`: a 401, the token itself (dead, revoked, expired), on every call alike;
    - `limited`: a 403 that's a rate limit, the primary (no requests left) or the secondary, which
      answers 403 with the primary quota untouched, often with Retry-After, and whose body names a
      rate or abuse limit. Every agent shares one account, so a burst from any of them can cause it;
      the token is fine;
    - `forbidden`: any other 403, such as a token that doesn't cover that one repository;
    - `other`: anything else (a 404, a 500, the network)."""
    if not isinstance(e, urllib.error.HTTPError):
        return "other", 0.0
    if e.code == 401:
        return "refused", 0.0
    if e.code != 403:
        return "other", 0.0
    headers = e.headers
    retry = headers.get("Retry-After") if headers is not None else None
    try:
        body = (e.read() or b"").decode(errors="replace")
    except Exception:
        body = ""
    if retry is not None or RATE_WORDS.search(body) or (
            headers is not None and headers.get("X-RateLimit-Remaining") == "0"):
        try:
            wait = float(retry) if retry is not None else float(LIMIT_WAIT)
        except ValueError:
            wait = float(LIMIT_WAIT)
        return "limited", max(wait, 1.0)
    return "forbidden", 0.0


def refused(e: Exception) -> bool:
    """Whether GitHub refused the token itself: a 401 (RAL-236)."""
    return github_error(e)[0] == "refused"


def rally_inbox(*args: str) -> dict:
    """Runs `rally inbox ...` under the name ci-local, and gives what it printed, read as JSON."""
    env = {**os.environ, "RALLY_NAME": ALARM_NAME}
    out = subprocess.run([RALLY, "inbox", *args], env=env, capture_output=True, text=True,
                         timeout=60)
    if out.returncode != 0:
        raise RuntimeError((out.stderr or out.stdout).strip()[:300] or f"exit {out.returncode}")
    try:
        return json.loads(out.stdout)
    except ValueError:
        m = re.search(r'"recorded":\s*(\d+)', out.stdout)
        return {"recorded": int(m.group(1))} if m else {}


def describe(e: Exception) -> str:
    code = getattr(e, "code", None)
    return f"HTTP {code}" if code else str(e)


class TokenAlarm:
    """What the poller does while GitHub refuses its token (RAL-236). From 11-24 to 12-18 a dead
    token was refused on every poll, about 4,960 log lines a day, and nobody was told. Now:

    - it backs off: two polls, then twice the last wait, up to AUTH_BACKOFF_CAP;
    - it raises one urgent action in the operator's Rally inbox per outage, kept in `path`, so a
      restart mid-outage doesn't raise another, and closes it itself once GitHub answers again;
    - it logs a line when that changes (refused, the alarm raised or closed, answered again), not
      one per poll.

    If the alarm can't be raised (Rally unreachable), it's tried again at the next refusal."""

    def __init__(self, path: Path | None = None, inbox=rally_inbox, now=time.time):
        self.path = path or ROOT / "token-alarm.json"
        self.inbox = inbox
        self.now = now
        self.since: float | None = None
        self.delay = 0.0
        try:
            self.item: int | None = json.loads(self.path.read_text()).get("item")
        except (OSError, ValueError, AttributeError):
            self.item = None

    def _keep(self) -> None:
        self.path.parent.mkdir(parents=True, exist_ok=True)
        tmp = self.path.with_suffix(".tmp")
        tmp.write_text(json.dumps({"item": self.item}))
        tmp.replace(self.path)

    def refused(self, full: str, e: Exception) -> float:
        """GitHub refused the token: says so once, raises the alarm if it isn't up, and gives how
        long to wait before polling again."""
        if self.since is None:
            self.since = self.now()
            self.delay = float(POLL_SECONDS)
            log(f"GitHub refuses the token ({full}: {e}); no commit is listed, run or posted "
                f"until it's replaced. Backing off, up to {AUTH_BACKOFF_CAP // 60} min between "
                f"tries; said once, not every poll")
        self.delay = min(self.delay * 2, float(AUTH_BACKOFF_CAP))
        if self.item is None:
            stamp = time.strftime("%Y-%m-%d %H:%M", time.localtime(self.since))
            try:
                out = self.inbox(
                    "add", "--team", ALARM_NAME, "--action", "--urgent",
                    "--note", f"ci-local: GitHub refuses its token ({describe(e)}) "
                              f"since {stamp}; no local/* check is run or posted on any repository",
                    "--ask", f"make a new fine-grained token as docs/ci-local.md says and put it in "
                             f"{token_file()} (chmod 600); ci-local picks it up on restart and "
                             f"closes this item itself once GitHub answers")
                self.item = int(out["recorded"])
                self._keep()
                log(f"token alarm: raised in the operator's inbox as item {self.item}")
            except Exception as err:      # Rally down or refusing: try again at the next refusal
                log(f"token alarm: couldn't raise it in Rally's inbox ({err}); trying again at "
                    f"the next refusal")
        return self.delay

    def answered(self) -> None:
        """GitHub answered: if it had been refusing, says so, and closes the alarm."""
        if self.since is not None:
            log(f"GitHub answers again after {int(self.now() - self.since)} s of refusals; "
                f"polling every {POLL_SECONDS} s")
        self.since = None
        self.delay = 0.0
        if self.item is not None:
            try:
                self.inbox("done", str(self.item), "--note",
                           "closed by ci-local: GitHub accepts its token again")
                log(f"token alarm: closed item {self.item}")
                self.item = None
                self._keep()
            except Exception as err:
                log(f"token alarm: couldn't close item {self.item} ({err}); trying again at the "
                    f"next poll")


TOKEN_FILE_DEFAULT = HOME / ".config" / "ci-local" / "token"


def token_file() -> Path:
    return Path(os.environ.get("CI_LOCAL_TOKEN_FILE") or TOKEN_FILE_DEFAULT)


def token(posting: bool) -> str | None:
    """The token for GitHub's API. Posting (serve, run --post) needs the fine-grained token in its
    file and fails closed without it: never Josh's full-scope `gh` token. A run that doesn't post
    uses no token at all for the API."""
    path = token_file()
    if path.exists():
        if path.stat().st_mode & 0o077:
            raise SystemExit(f"ci-local: {path} must be readable by its owner only (chmod 600)")
        return path.read_text().strip()
    if posting:
        raise SystemExit(f"ci-local: posting statuses needs the fine-grained token in {path} "
                         "(docs/ci-local.md, setting it up); it won't fall back to gh's token")
    return None


# --- The machine -----------------------------------------------------------------------------


def mem_available_kb(meminfo: str | None = None) -> int:
    text = meminfo if meminfo is not None else Path("/proc/meminfo").read_text()
    m = re.search(r"^MemAvailable:\s+(\d+) kB", text, re.M)
    return int(m.group(1)) if m else 0


def mem_total_kb(meminfo: str | None = None) -> int:
    text = meminfo if meminfo is not None else Path("/proc/meminfo").read_text()
    m = re.search(r"^MemTotal:\s+(\d+) kB", text, re.M)
    return int(m.group(1)) if m else 0


def mem_kb(cap: str) -> int:
    """A job's memory cap, as systemd reads it (`10G`), in kB; one it can't read counts as more than there is."""
    m = re.fullmatch(r"(\d+)([KMGT])", cap.strip())
    return int(m.group(1)) * 1024 ** "KMGT".index(m.group(2)) if m else 1 << 50


def another_fits(mem: str) -> bool:
    """Whether a job may start beside another of its own line (RAL-333): its whole cap fits, with a fifth of the
    computer's memory left, and Josh isn't playing."""
    return mem_available_kb() - mem_kb(mem) >= mem_total_kb() // 5 and not playing()


def _lines(path: Path) -> list[list[str]]:
    try:
        return [w for w in (line.split("#", 1)[0].split() for line in path.read_text().splitlines()) if w]
    except (OSError, ValueError):
        return []


def lane_count(name: str, job: str) -> int:
    for words in _lines(LANES_FILE):
        if len(words) == 2 and words[0] == f"{name}/{job}" and words[1].isdigit():
            return min(max(1, int(words[1])), MAX_LANES)
    return 1


def lane_dir(job: str, lane: int) -> str:
    """The name of a lane's target directory, and of its lock: the first is the job's own, as it always was. A `+` can't
    be in a job's name, so no other job has it."""
    return job if lane == 1 else f"{job}+{lane}"


def first_refs(name: str) -> list[str]:
    """The pull requests of a repository that go first, in order, as refs."""
    return [f"pull/{w[1]}" for w in _lines(FIRST_FILE) if len(w) == 2 and w[0] == name]


def playing(cmdlines: list[str] | None = None) -> bool:
    """Josh's DiscoSim window is open (a godot on his play or dev checkout that isn't headless)."""
    if cmdlines is None:
        cmdlines = []
        for p in Path("/proc").glob("[0-9]*/cmdline"):
            try:
                cmdlines.append(p.read_bytes().replace(b"\0", b" ").decode(errors="replace"))
            except OSError:
                continue
    for c in cmdlines:
        if PLAY_PATTERN.search(c) and "--headless" not in c and " --editor" not in c:
            return True
    return False


def slot_count(play: bool) -> int:
    if play:
        return 1
    try:
        return max(1, int(SLOTS_FILE.read_text().strip()))
    except (OSError, ValueError):
        return DEFAULT_SLOTS


class SlotQueue:
    """Who takes the next free slot (RAL-260): main's runs first, then pull requests, each first-come
    by when it began to wait for a slot. Before it, a waiter looked every 5 s, and when a job ended
    the next job of the same target directory got its turn and took the freed slot in the same
    second, so with 2 slots two busy directories handed their slots on to their own successors and
    every other job waited (12-21, 10:52 to 11:06: no marshal/check started with 20 queued). Only the
    first waiter may take a slot, and a slot given back wakes the waiters at once. The slot files
    are still locked, for runs outside this process."""

    def __init__(self):
        self.cond = threading.Condition()
        self.waiting: list[tuple[int, int]] = []
        self.seq = itertools.count()

    def depth(self) -> int:
        with self.cond:
            return len(self.waiting)


SLOTS = SlotQueue()


class Slot:
    """One of N machine-wide job slots, as dsm-heavy's: a lock file each, handed out in order
    ([`SlotQueue`])."""

    def __init__(self, stop: threading.Event | None = None, ref: str = "main",
                 drop: Drop | None = None):
        self.stop = stop or threading.Event()
        self.ref = ref
        self.drop = drop
        self.fd = None
        self.number = 0

    def _take(self) -> bool:
        locks = ROOT / "locks"
        locks.mkdir(parents=True, exist_ok=True)
        for i in range(1, slot_count(playing()) + 1):
            fd = os.open(locks / f"slot.{i}.lock", os.O_CREAT | os.O_RDWR, 0o600)
            try:
                fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError:
                os.close(fd)
                continue
            self.fd, self.number = fd, i
            return True
        return False

    def __enter__(self):
        queue = SLOTS
        me = (0 if self.ref == "main" else 1, next(queue.seq))
        announced = False
        with queue.cond:
            queue.waiting.append(me)
            try:
                while not self.stop.is_set():
                    if self.drop is not None and self.drop.is_set():
                        raise Superseded(self.drop.reason)      # leaves the queue
                    if min(queue.waiting) != me:
                        why = "an earlier job is first"
                    elif mem_available_kb() < MEM_FLOOR_KB:
                        why = "MemAvailable under 6 GB"
                    elif self._take():
                        return self
                    else:
                        why = "all slots busy"
                    if not announced:
                        log(f"waiting for a slot: {why}")
                        announced = True
                    # A slot given back here notifies; one given back outside this process, a
                    # stop, or memory freed doesn't: look again every 5 s.
                    queue.cond.wait(5)
            finally:
                queue.waiting.remove(me)
                queue.cond.notify_all()
        raise InterruptedError("stopping")

    def __exit__(self, *exc):
        if self.fd is not None:
            fcntl.flock(self.fd, fcntl.LOCK_UN)
            os.close(self.fd)
            self.fd = None
            with SLOTS.cond:
                SLOTS.cond.notify_all()


# --- Running a commit ------------------------------------------------------------------------


# git asks this for credentials: the fine-grained token's file when there is one (it has Contents:
# read on the four repositories), otherwise gh's (only for runs that don't post; the public
# repositories need none).
_FILE_HELPER = ('!f() { test "$1" = get || exit 0; echo username=x-access-token; '
                'printf "password=%s\\n" "$(cat "$CI_LOCAL_TOKEN_FILE")"; }; f')


def git(*args: str, cwd: Path | None = None, check: bool = True) -> str:
    env = dict(os.environ, GIT_TERMINAL_PROMPT="0")
    if token_file().exists():
        env["CI_LOCAL_TOKEN_FILE"] = str(token_file())
        helper = _FILE_HELPER
    else:
        helper = "!gh auth git-credential"
    return subprocess.run(["git", "-c", "credential.helper=", "-c", f"credential.helper={helper}",
                           *args], cwd=cwd, check=check, capture_output=True, text=True,
                          env=env).stdout


_repo_locks: dict[str, threading.Lock] = {}
_repo_locks_guard = threading.Lock()


def repo_lock(name: str) -> threading.Lock:
    """Serialises git operations on one mirror (fetches and worktree adds would race)."""
    with _repo_locks_guard:
        return _repo_locks.setdefault(name, threading.Lock())


def mirror(name: str, full: str) -> Path:
    path = ROOT / "mirror" / f"{name}.git"
    if not path.exists():
        path.parent.mkdir(parents=True, exist_ok=True)
        git("clone", "--bare", "--quiet", f"https://github.com/{full}.git", str(path))
        git("config", "remote.origin.fetch", "+refs/heads/*:refs/heads/*", cwd=path)
        git("config", "--add", "remote.origin.fetch", "+refs/pull/*/head:refs/pull/*/head", cwd=path)
    return path


def fetch(path: Path, sha: str) -> None:
    git("fetch", "--quiet", "--prune", "origin", cwd=path)
    git("cat-file", "-e", f"{sha}^{{commit}}", cwd=path)


_VERSION_LINE = re.compile(r'(?m)^version\s*=\s*"([^"]+)"')
_releases: dict[str, bool] = {}


def is_release(name: str, full: str, sha: str) -> bool:
    """Whether a commit on main is a release (RAL-376): a tag points at it, or it changes the version
    in the root Cargo.toml from its first parent's. Such a head keeps its queued jobs when main moves
    on, so that the commit a release is built from always has its own check (0.2.0's was dropped a
    minute after it merged). When it can't be told, it counts as one: a check too many, never one too
    few. An answer is kept; a doubt is asked again."""
    key = f"{name}@{sha}"
    if key in _releases:
        return _releases[key]
    try:
        with repo_lock(name):
            path = mirror(name, full)
            fetch(path, sha)
            tagged = bool(git("tag", "--points-at", sha, cwd=path).strip())

            def version(rev: str) -> str | None:
                found = _VERSION_LINE.search(git("show", f"{rev}:Cargo.toml", cwd=path, check=False))
                return found.group(1) if found else None
            now = version(sha)
            _releases[key] = tagged or (now is not None and now != version(f"{sha}^1"))
    except (subprocess.CalledProcessError, OSError):
        return True
    return _releases[key]


def job_command(job: Job, play: bool, unit: str | None = None) -> list[str]:
    """The job inside its systemd scope: capped memory and CPU, and `timeout` as the backstop.
    `unit` names the scope, so the run can be stopped by it (RAL-288)."""
    cpu = job.cpu
    if play:
        cpu = PLAY_CPU_QUOTA if _pct(job.cpu) > _pct(PLAY_CPU_QUOTA) else job.cpu
    # --expand-environment=no: systemd-run would otherwise expand ${VAR} in the script itself,
    # from its own environment, before bash sees it (muster's ${BUN_VERSION} came out empty).
    cmd = ["systemd-run", "--user", "--scope", "--quiet", "--collect", "--expand-environment=no",
           "-p", f"MemoryMax={job.mem}", "-p", "MemorySwapMax=0", "-p", f"CPUQuota={cpu}"]
    if unit:
        cmd += [f"--unit={unit}", "-p", f"TimeoutStopSec={STOP_GRACE_SECS}"]
    if play:
        cmd.append("--nice=19")
    cmd += ["--", "timeout", "--kill-after=30s", f"{job.timeout_min}m",
            "bash", "-eo", "pipefail", "-c", job.run]
    return cmd


# How long a stopped run has to end by itself before systemd kills what's left of its scope.
STOP_GRACE_SECS = 20
_run_seq = itertools.count(1)


def run_unit(name: str, sha: str, job: str) -> str:
    """A scope name of this run's own: the commit and job to read, the pid and a count so that no
    two runs share one."""
    return f"ci-local-{name}-{sha[:12]}-{job}-{os.getpid()}-{next(_run_seq)}.scope"


def stop_scope(unit: str) -> bool:
    """Stops one run's scope: every process in it, and nothing outside it. False if it couldn't be."""
    try:
        return subprocess.run(["systemctl", "--user", "stop", unit], capture_output=True,
                              timeout=STOP_GRACE_SECS + 30).returncode == 0
    except (OSError, subprocess.TimeoutExpired):
        return False


def wait_or_stop(proc: subprocess.Popen, unit: str, drop: "Drop | None", every: float = 1.0) -> int:
    """Waits for a run to end, and returns its exit code. If its head is dropped meanwhile (its pull
    request moved on, or closed), the run's scope is stopped and `Stopped` raised (RAL-288). A run
    that passed before the stop reached it keeps its result, and one that can't be stopped is waited
    for, as before. A drop that spares what's running (main's, RAL-361) stops nothing here."""
    if drop is not None and drop.spares_running:
        drop = None
    asked = False
    while True:
        try:
            rc = proc.wait(timeout=every)
        except subprocess.TimeoutExpired:
            if not asked and drop is not None and drop.is_set():
                asked = True
                if not stop_scope(unit):
                    log(f"{unit}: couldn't be stopped, so it runs to its end")
                    drop = None
            continue
        if asked and drop is not None and rc != 0:
            raise Stopped(drop.reason)
        return rc


def _pct(q: str) -> int:
    return int(q.rstrip("%"))


# What a job inherits from the runner: nothing else. Jobs run as the operator's account and can read ~ anyway
# (docs/ci-local.md, "Trust"), but no token, agent socket or password rides in on the environment.
ENV_ALLOW = {"PATH", "HOME", "USER", "LOGNAME", "SHELL", "LANG", "LANGUAGE", "TZ", "TERM",
             # systemd-run --user and flatpak reach the user's manager and bus through these
             "XDG_RUNTIME_DIR", "DBUS_SESSION_BUS_ADDRESS",
             "CARGO_HOME", "RUSTUP_HOME", "RUSTUP_TOOLCHAIN"}
ENV_SECRET = re.compile(r"TOKEN|SECRET|PASSWORD|PASSWD|CREDENTIAL|_KEY$|^SSH_|^GH_|^GITHUB_", re.I)


def job_env(name: str, job: Job, tmp: Path, base: dict[str, str] | None = None,
            sha: str = "", lane: int = 1) -> dict[str, str]:
    base = dict(os.environ) if base is None else base
    env = {k: v for k, v in base.items()
           if (k in ENV_ALLOW or k.startswith("LC_")) and not ENV_SECRET.search(k)}
    env.update({
        "CI": "true",
        "CI_LOCAL": "1",
        "CARGO_TERM_COLOR": "never",
        "CARGO_TARGET_DIR": str(ROOT / "target" / name / lane_dir(job.name, lane)),
        "TMPDIR": str(tmp),
    })
    if sha:
        # The commit under test, so a job can prove what it built is that commit's (RAL-144).
        env["CI_LOCAL_SHA"] = sha
    for k, v in job.env.items():
        if ENV_SECRET.search(k):
            raise ValueError(f"job {job.name}: env {k} looks like a secret; jobs get none")
        env[k] = v
    return env


PG_START = r"""
ci_pg_dir="$TMPDIR/pg"
initdb -D "$ci_pg_dir" -U postgres --auth=trust -E UTF8 >/dev/null
ci_pg_port=$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1])')
pg_ctl -D "$ci_pg_dir" -o "-p $ci_pg_port -k $ci_pg_dir -c listen_addresses=127.0.0.1 -c fsync=off" -l "$ci_pg_dir.log" -w start >/dev/null
trap 'pg_ctl -D "$ci_pg_dir" -m fast -w stop >/dev/null 2>&1 || true' EXIT
export CI_POSTGRES_PORT=$ci_pg_port
export CI_POSTGRES_URL="postgres://postgres@127.0.0.1:$ci_pg_port/postgres"
export CI_PG_BIN="$(dirname "$(command -v pg_ctl)")"
"""


def short_tmp(name: str, sha: str, job: str) -> Path:
    """The job's TMPDIR: short, because tests put Unix sockets in it and a socket's path must fit
    in 108 bytes (hosted runners' /tmp is 4). ~/.cache/ci/t/<10 hex> is about 32."""
    import hashlib
    return ROOT / "t" / hashlib.sha256(f"{name}@{sha}:{job}".encode()).hexdigest()[:10]


class RunLock:
    """One run at a time of a repository's job at a commit, which share a checkout, a TMPDIR (with
    the job's scratch Postgres in it) and a log. Taken before anything is cleaned, and handed to
    the job's scope (`fd`, passed to it) so it's held until the job really ends, even when
    ci-local itself stops: a restart reruns commits whose results it never recorded, while their
    first runs go on in their scopes. Without it, the rerun deleted the first run's Postgres
    directory, and the first run's exit stopped the rerun's Postgres (2026-11-11, rally#229's
    false red: 47 store tests "can't reach test Postgres")."""

    def __init__(self, name: str, sha: str, job: str, stop: threading.Event | None = None):
        locks = ROOT / "locks"
        locks.mkdir(parents=True, exist_ok=True)
        self.path = locks / f"run-{name}-{sha[:12]}-{job}.lock"
        self.stop = stop or threading.Event()
        self.fd: int | None = None

    def __enter__(self):
        announced = False
        while True:
            fd = os.open(self.path, os.O_CREAT | os.O_RDWR, 0o600)
            try:
                fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError:
                os.close(fd)
            else:
                self.fd = fd
                return self
            if self.stop.is_set():
                raise InterruptedError("stopping")
            if not announced:
                log(f"waiting: {self.waiting_for()}")
                announced = True
            self.stop.wait(5)

    def waiting_for(self) -> str:
        return f"an earlier run of {self.path.stem[4:]} is still going"

    def __exit__(self, *exc):
        # Closed, never unlocked: unlocking would free it for the job's processes too, which hold
        # the same open file; closing leaves it held until the last of them ends.
        if self.fd is not None:
            os.close(self.fd)


class TargetLock(RunLock):
    """One run at a time of a repository's job, at ANY commit: its runs share one cargo target
    directory (`job_env`), kept across commits so a run rebuilds only what changed. Held from
    before the build until the job really ends, as RunLock is. Without it, two commits' runs
    built into the same directory at once, and a test that started the built binary got whichever
    commit's was there at that moment (2026-11-13: rally 1a9eab6's three service tests ran
    another commit's `rally`, and a green of an overlapping run proved less than it said)."""

    def __init__(self, name: str, job: str, stop: threading.Event | None = None):
        super().__init__(name, "", job, stop)
        self.path = self.path.with_name(f"target-{name}-{job}.lock")

    def waiting_for(self) -> str:
        return f"another commit's run of {self.path.stem[7:]} has the target directory"


@contextlib.contextmanager
def slot_then_target(name: str, job: str, stop: threading.Event, ref: str = "main",
                     drop: Drop | None = None):
    """A slot, then the target directory's file lock (RAL-260), for a job that already has its
    directory's turn ([`TargetQueue`]). The file lock is taken after the slot, so a job waiting for
    a slot holds no target lock and the artifact prune can work in it meanwhile; the turn already
    keeps this process's runs of a directory one at a time. If something outside the queue holds
    the lock (a run by hand, or a process a run left behind), the slot is given back while it waits,
    and it queues for a slot again once the lock is free. Yields (slot, the lock's fd); the fd is
    closed, never unlocked, as `RunLock` does, so the job's processes keep it until they end.

    A head dropped while its job waited for a slot (`drop`, RAL-247) gives the slot and the turn back
    with `Superseded` and never starts: the drop is looked at while it waits and once more after the
    slot and lock are won (12-21, 11:10: #187's old head, dropped at 10:54:32, ran its check ahead of
    main's when slots opened, because a job with its turn never looked at its drop again)."""
    while True:
        slot = Slot(stop, ref, drop).__enter__()
        fd = target_free(ROOT, name, job)
        if fd is not None:
            break
        slot.__exit__(None, None, None)
        with TargetLock(name, job, stop):       # waits, saying why, until it's free
            pass
    if drop is not None and drop.is_set():
        os.close(fd)
        slot.__exit__(None, None, None)
        raise Superseded(drop.reason)
    try:
        yield slot, fd
    finally:
        os.close(fd)
        slot.__exit__(None, None, None)


def mark_target_used(name: str, job: str) -> None:
    """Records that a job took its target directory now (RAL-248), for the prune's last-used order.
    """
    target = ROOT / "target" / name / job
    try:
        target.mkdir(parents=True, exist_ok=True)
        (target / USED_STAMP).touch()
    except OSError as e:
        log(f"targets: couldn't mark {name}/{job} used: {e}")


def target_cap_gb() -> float:
    try:
        cap = float(TARGET_CAP_FILE.read_text().strip())
        if cap > 0:
            return cap
    except (OSError, ValueError):
        pass
    return float(DEFAULT_TARGET_CAP_GB)


def dir_size(path: Path) -> int:
    """Bytes under `path`, as allocated on disk, not following links."""
    total = 0
    for root, dirs, files in os.walk(path, followlinks=False):
        for f in files:
            try:
                total += os.lstat(os.path.join(root, f)).st_blocks * 512
            except OSError:
                pass
    return total


def stamped_at(path: Path) -> float | None:
    """When a job last took this target directory, by its stamp (RAL-248); None when it has none,
    a target from before the stamp, whose age is unknown (RAL-254)."""
    try:
        return (path / USED_STAMP).stat().st_mtime
    except OSError:
        return None


def newest_mtime(path: Path, depth: int = 2) -> float:
    """The newest mtime of `path` and its entries `depth` levels down, not following links
    (RAL-254). A cargo target's top folder keeps its creation time while builds write under it
    (on 12-18 marshal/conformance's said 11-11, its debug/ files 17:19 that day), so the top
    folder alone dates a target in daily use as long unused; two levels reach debug/deps,
    .fingerprint and the like, which each build touches."""
    newest = 0.0
    level = [path]
    for _ in range(depth + 1):
        below = []
        for entry in level:
            try:
                st = entry.lstat()
            except OSError:
                continue
            newest = max(newest, st.st_mtime)
            if entry.is_dir() and not entry.is_symlink():
                try:
                    below += list(entry.iterdir())
                except OSError:
                    pass
        level = below
    return newest


def last_used(path: Path) -> float:
    """A target's age for ordering: its stamp, else the newest mtime under it (RAL-254)."""
    at = stamped_at(path)
    return at if at is not None else newest_mtime(path)


def target_free(root: Path, name: str, job: str):
    """The target lock of `root`'s `name`/`job`, taken without waiting, as an open fd to close when
    done; None if a run holds it. Held, a run that starts meanwhile waits."""
    locks = root / "locks"
    locks.mkdir(parents=True, exist_ok=True)
    fd = os.open(locks / f"target-{name}-{job}.lock", os.O_CREAT | os.O_RDWR, 0o600)
    try:
        fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        os.close(fd)
        return None
    return fd


def remove_target(root: Path, name: str, job: str, size: int, why: str, remove: bool) -> bool:
    """Removes one target directory of `root` if no run holds it, and logs its path and size; with
    `remove` false only says it would. A run that has it is never pulled out from under. False if
    it's held."""
    fd = target_free(root, name, job)
    if fd is None:
        return False
    try:
        path = root / "target" / name / job
        if remove:
            shutil.rmtree(path, ignore_errors=True)
            log(f"targets: removed {path} ({size / 1e9:.1f} G, {why})")
        else:
            log(f"targets: would remove {path} ({size / 1e9:.1f} G, {why}); report only")
        return True
    finally:
        os.close(fd)


def prune_targets(root: Path, repos: dict[str, str], remove: bool = False,
                  now: float | None = None) -> dict:
    """Keeps the cargo target directories bounded (RAL-248). They're kept between runs so builds
    are incremental, and nothing removed them: on 12-18 ROOT/target held 119 G (marshal 71, rally
    29, muster 14 though muster had left repos.toml, RootyRoopsDAW 5.9) with the disk at 77%.

    In this order, each skipping a directory a run holds:
    1. a repository no longer in repos.toml: all its targets;
    2. a target no job has taken in TARGET_IDLE_DAYS, by its stamp;
    3. while the rest are over the cap (TARGET_CAP_FILE, in GB), the least recently used.

    A target without a stamp (from before RAL-248) is of unknown age (RAL-254): it's never removed
    as idle on sight. A prune that removes stamps it as used now, so its idle days count from there;
    a report only names it, under "unstamped". In the over-cap order its age is the newest mtime
    under it ([`newest_mtime`]).
    `root` is passed in, never read from a module global a caller could forget to change (RAL-248:
    a test that didn't pruned the live root). Without `remove` it only reports what it would
    remove: the runner removes only with --prune-targets. A script's delete isn't seen by Claude
    Code's safety check, so this guard is the only one.

    A removed target costs its job one build from scratch. Says what it did, and what it had to
    keep because a run held it, in one log line; nothing when there was nothing to do. Returns what
    it did, for tests."""
    if not repos:
        # With no repositories every target would read as retired: never prune on that.
        log("targets: no repositories configured; not pruning")
        return {"retired": [], "idle": [], "over_cap": [], "held": []}
    now = time.time() if now is None else now
    base = root / "target"
    targets: list[tuple[str, str, Path]] = []
    if base.is_dir():
        for repo_dir in sorted(base.iterdir()):
            if repo_dir.is_dir():
                targets += [(repo_dir.name, j.name, j) for j in sorted(repo_dir.iterdir())
                            if j.is_dir()]
    sizes = {(n, j): dir_size(p) for n, j, p in targets}
    cap = int(target_cap_gb() * 1e9)
    done: dict[str, list[str]] = {"retired": [], "idle": [], "over_cap": [], "held": [],
                                  "unstamped": []}
    unstamped = {(n, j) for n, j, p in targets if stamped_at(p) is None}

    reasons = {"retired": "not in repos.toml", "idle": f"unused {TARGET_IDLE_DAYS} days",
               "over_cap": "least recently used, over the cap"}

    def drop(n: str, j: str, why: str) -> bool:
        if remove_target(root, n, j, sizes[(n, j)], reasons[why], remove):
            done[why].append(f"{n}/{j}")
            sizes.pop((n, j), None)
            return True
        done["held"].append(f"{n}/{j}")
        return False

    for n, j, p in targets:
        if n not in repos:
            drop(n, j, "retired")
    for n, j, p in targets:
        if (n, j) not in sizes or (n, j) not in unstamped:
            continue
        done["unstamped"].append(f"{n}/{j}")
        if remove:
            # Unknown age: used now, as far as the prune can tell, so its idle days start here.
            try:
                (p / USED_STAMP).touch()
            except OSError as e:
                log(f"targets: couldn't stamp {n}/{j}: {e}")
    for n, j, p in targets:
        if ((n, j) in sizes and (n, j) not in unstamped
                and now - last_used(p) > TARGET_IDLE_DAYS * 86400):
            drop(n, j, "idle")
    for n, j, p in sorted((t for t in targets if (t[0], t[1]) in sizes),
                          key=lambda t: last_used(t[2])):
        if sum(sizes.values()) <= cap:
            break
        drop(n, j, "over_cap")
    # A retired repository's directory, once its jobs' are gone.
    for repo_dir in (base.iterdir() if remove and base.is_dir() else []):
        if repo_dir.is_dir() and repo_dir.name not in repos and not any(repo_dir.iterdir()):
            repo_dir.rmdir()
    done["removed"] = remove
    done["total_gb"] = round(sum(sizes.values()) / 1e9, 1)
    done["cap_gb"] = round(cap / 1e9, 1)
    removed = done["retired"] + done["idle"] + done["over_cap"]
    if removed or done["held"] or done["unstamped"]:
        parts = [f"{label} {', '.join(done[key])}" for key, label in
                 (("retired", "dropped retired"), ("idle", f"dropped unused {TARGET_IDLE_DAYS}d"),
                  ("over_cap", "dropped over the cap"), ("held", "kept, in use")) if done[key]]
        acted = f"{'' if remove else 'report only, would have '}{'; '.join(parts)}; " if parts \
            else ("" if remove else "report only; ")
        unknown = (f"no stamp, age unknown, so not idle: {', '.join(done['unstamped'])}"
                   f"{' (stamped now)' if remove else ''}; " if done["unstamped"] else "")
        log(f"targets: {acted}{unknown}"
            f"{'now' if remove else 'would leave'} {done['total_gb']} G of a {done['cap_gb']} G cap")
    return done


class Drop(threading.Event):
    """Set when a head isn't wanted any more (RAL-247): its pull request moved to a newer head, or
    closed. Its queued jobs never start, and its running ones are stopped (RAL-288). `reason` says which, for the statuses it closes.
    With `spares_running`, for main's heads (RAL-361), a job already running finishes: were it stopped, main
    could go a whole day of merges without one finished check."""

    def __init__(self, spares_running: bool = False):
        super().__init__()
        self.reason = ""
        self.spares_running = spares_running

    def drop(self, reason: str) -> bool:
        """Drops it, once; False if it already was."""
        if self.is_set():
            return False
        self.reason = reason
        self.set()
        return True


class Superseded(Exception):
    """A queued job whose head was dropped before it ran (RAL-247)."""


class Stopped(Superseded):
    """A running job stopped because its head was dropped (RAL-288)."""


class TargetQueue:
    """Who runs next in each (repository, job) target directory (RAL-247). Each job name has one
    target directory (`TargetLock`), or one for each lane LANES_FILE gives it (RAL-333), so a
    repository's `check` runs one at a time in each, whatever the slots; the order it was taken in used to be whichever waiter's five-second poll came first, so
    a head queued early could wait behind later ones indefinitely (pull/162's check, 12-18).

    Here the waiters for a job are served in order: the pull requests FIRST_FILE names, then main's
    heads, then the other pull requests, each class first-come by when its head was found, so nothing starves. A waiter whose head is
    dropped (its pull request moved on, or closed) leaves the queue with `Superseded`. Each change
    in how many jobs are waiting is logged once. The file lock (`TargetLock`) is still taken after
    a turn is given, for runs outside this process."""

    def __init__(self):
        self.cond = threading.Condition()
        self.waiting: dict[tuple[str, str], list[tuple[str, int, int]]] = {}     # (ref, order, seq)
        self.busy: dict[tuple[str, str], set[int]] = {}                          # the lanes taken
        self.seq = itertools.count()
        self.said = 0

    def depth(self) -> int:
        with self.cond:
            return sum(len(w) for w in self.waiting.values())

    def _lane(self, key: tuple[str, str], mem: str) -> int | None:
        """The lane a job may start in now, or None. One beside another run waits until it fits."""
        busy = self.busy.get(key, set())
        free = [n for n in range(1, lane_count(*key) + 1) if n not in busy]
        return free[0] if free and (not busy or another_fits(mem)) else None

    def _next(self, key: tuple[str, str]) -> tuple[str, int, int]:
        first = first_refs(key[0])
        return min(self.waiting[key], key=lambda w: (
            first.index(w[0]) if w[0] in first else len(first), 0 if w[0] == "main" else 1, w[1], w[2]))

    def _say(self) -> None:
        depth = sum(len(w) for w in self.waiting.values())
        if depth != self.said:
            parts = ", ".join(f"{name}/{job} {len(w)}" for (name, job), w
                              in sorted(self.waiting.items()) if w)
            log(f"queue: {depth} job(s) waiting for a target directory" +
                (f" ({parts})" if parts else ""))
            self.said = depth

    def turn(self, name: str, job: str, ref: str = "main", drop: Drop | None = None,
             stop: threading.Event | None = None, order: int | None = None, mem: str = "6G"):
        """A context manager: waits for this job's turn at a target directory, then holds it. Its `lane`
        says which; `mem` is the job's memory cap."""
        queue = self

        class _Turn:
            def __enter__(self_inner):
                key = (name, job)
                me = (ref, next(queue.seq) if order is None else order, next(queue.seq))
                self_inner.key = key
                with queue.cond:
                    lane = None if queue.waiting.get(key) else queue._lane(key, mem)
                    if lane is not None and not (drop is not None and drop.is_set()):
                        # Free, and nobody waiting: it doesn't queue, so nothing is logged.
                        queue.busy.setdefault(key, set()).add(lane)
                        self_inner.lane = lane
                        return self_inner
                    queue.waiting.setdefault(key, []).append(me)
                    queue._say()
                    try:
                        while True:
                            if drop is not None and drop.is_set():
                                raise Superseded(drop.reason)
                            if stop is not None and stop.is_set():
                                raise InterruptedError("stopping")
                            lane = queue._lane(key, mem) if queue._next(key) == me else None
                            if lane is not None:
                                break
                            # A drop, a stop, memory freed or a changed file doesn't notify: look
                            # again each second.
                            queue.cond.wait(1)
                    finally:
                        queue.waiting[key].remove(me)
                        queue._say()
                        queue.cond.notify_all()
                    queue.busy.setdefault(key, set()).add(lane)
                self_inner.lane = lane
                return self_inner

            def __exit__(self_inner, *exc):
                with queue.cond:
                    queue.busy[self_inner.key].discard(self_inner.lane)
                    queue.cond.notify_all()

        return _Turn()


TARGETS = TargetQueue()


def said_path(path: Path) -> str:
    """A path as a commit status may show it (RAL-265). A status on a public repository is read by
    anyone, so a path under the home directory is written from `~`, without the account's name."""
    try:
        return "~/" + Path(path).relative_to(Path.home()).as_posix()
    except ValueError:
        return str(path)


def said(verdict: str, secs: int, logfile: Path) -> str:
    """A finished job's one-line summary, which becomes its commit status's description."""
    return f"{verdict} in {secs // 60}m{secs % 60:02d}s on Murph; log {said_path(logfile)}"


def run_job(name: str, sha: str, job: Job, src: Path, stop: threading.Event, ref: str = "main",
            drop: Drop | None = None, order: int | None = None,
            started=None) -> tuple[bool, str]:
    """Runs one job in its own checkout. Returns (passed, one-line summary)."""
    logdir = ROOT / name / sha
    logdir.mkdir(parents=True, exist_ok=True)
    logfile = logdir / f"{job.name}.log"
    work = ROOT / "work" / name / f"{sha[:12]}-{job.name}"
    tmp = short_tmp(name, sha, job.name)
    # Its turn at the directory first, in order (RAL-247), so a run waiting for the directory holds
    # no slot meanwhile; then a slot in order, then the directory's file lock (RAL-260).
    with RunLock(name, sha, job.name, stop) as run_lock, \
            TARGETS.turn(name, job.name, ref, drop, stop, order, job.mem) as turn, \
            slot_then_target(name, lane_dir(job.name, turn.lane), stop, ref, drop) as (slot, target_fd):
        if started is not None:     # its turn and a slot: it's running now, not queued
            started()
        mark_target_used(name, lane_dir(job.name, turn.lane))
        play = playing()
        for d in (work, tmp):
            if d.exists():
                shutil.rmtree(d, ignore_errors=True)
        tmp.mkdir(parents=True)
        with repo_lock(name):
            git("worktree", "prune", cwd=src)
            git("worktree", "add", "--detach", "--force", str(work), sha, cwd=src)
        script = (PG_START if job.postgres else "") + job.run
        run_spec = Job(**{**job.__dict__, "run": script})
        unit = run_unit(name, sha, job.name)
        cmd = job_command(run_spec, play, unit)
        started = time.time()
        with open(logfile, "w") as out:
            out.write(f"# ci-local {name}@{sha} job {job.name}, slot {slot.number}, lane {turn.lane}"
                      f"{', throttled (play window open)' if play else ''}\n"
                      f"# MemoryMax={job.mem} CPUQuota={job.cpu} timeout={job.timeout_min}m\n"
                      f"# {shlex.join(cmd[:cmd.index('--')])}\n\n")
            out.flush()
            proc = subprocess.Popen(cmd, cwd=work, env=job_env(name, job, tmp, sha=sha, lane=turn.lane), stdout=out,
                                    stderr=subprocess.STDOUT, pass_fds=(run_lock.fd, target_fd))
            try:
                rc = wait_or_stop(proc, unit, drop)
                out.write(f"\n# exit {rc} after {int(time.time() - started)}s\n")
            except Stopped as e:
                out.write(f"\n# stopped after {int(time.time() - started)}s: {e}\n")
                raise
            finally:
                secs = int(time.time() - started)
                shutil.rmtree(tmp, ignore_errors=True)
                shutil.rmtree(work, ignore_errors=True)
                with repo_lock(name):
                    git("worktree", "prune", cwd=src)
    timed_out = rc == 124
    verdict = "passed" if rc == 0 else ("timed out" if timed_out else f"failed (exit {rc})")
    return rc == 0, said(verdict, secs, logfile)


def read_config_at(src: Path, sha: str) -> RepoConfig:
    text = git("show", f"{sha}:{CONFIG_PATH}", cwd=src, check=False)
    if not text:
        raise ValueError(f"no {CONFIG_PATH} at this commit")
    return parse_config(text)


def drift_at(src: Path, sha: str, public: bool | None = None) -> list[str]:
    """The drift check against a commit, in a throwaway checkout of just the files it reads."""
    tmp = ROOT / "tmp" / f"config-{sha[:12]}"
    shutil.rmtree(tmp, ignore_errors=True)
    tmp.mkdir(parents=True)
    try:
        paths = [CONFIG_PATH, ".github/workflows"]
        archive = subprocess.run(["git", "archive", sha, "--", *paths], cwd=src,
                                 capture_output=True)
        if archive.returncode != 0:      # one of the paths is missing; try them one at a time
            for p in paths:
                one = subprocess.run(["git", "archive", sha, "--", p], cwd=src, capture_output=True)
                if one.returncode == 0:
                    subprocess.run(["tar", "-x", "-C", str(tmp)], input=one.stdout, check=True)
        else:
            subprocess.run(["tar", "-x", "-C", str(tmp)], input=archive.stdout, check=True)
        return check_config(tmp, public)
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


def _has_config(src: Path, rev: str) -> bool:
    try:
        git("cat-file", "-e", f"{rev}:{CONFIG_PATH}", cwd=src)
        return True
    except subprocess.CalledProcessError:
        return False


def predates_local_ci(src: Path, sha: str) -> bool:
    """Whether a commit is on a branch from before local CI: neither it nor the commit where it
    left main has the config, so there's nothing to check and a red `local/ci-config` would be
    noise. A branch that removed the file from a base that had it doesn't count, and neither does
    one with no history in common with main: those are still checked, and fail."""
    if _has_config(src, sha):
        return False
    base = git("merge-base", sha, "refs/heads/main", cwd=src, check=False).strip()
    return bool(base) and not _has_config(src, base)


def run_commit(name: str, full: str, sha: str, gh: GitHub | None,
               stop: threading.Event | None = None, only: list[str] | None = None,
               ref: str = "main", drop: Drop | None = None,
               order: int | None = None, track=None) -> bool | None:
    """Runs every job for one commit, posting statuses when `gh` is given. True when all passed;
    None when the commit predates local CI, and nothing was run or posted. `track(job, event)` is
    told each job's "queued", "started" (with its time limit, in seconds) and "ended" (RAL-259: the watchdog's queue is per job, since
    a head's short job can start while its check starves)."""
    stop = stop or threading.Event()

    def post(context: str, state: str, desc: str) -> None:
        if gh is None:
            return
        try:
            gh.post_status(full, sha, context, state, desc)
        except urllib.error.URLError as e:
            log(f"{name}@{sha[:12]}: couldn't post {context} {state}: {e}")

    with repo_lock(name):
        src = mirror(name, full)
        fetch(src, sha)
    if predates_local_ci(src, sha):
        log(f"{name}@{sha[:12]}: no {CONFIG_PATH} here or where it left main, so it predates "
            f"local CI; nothing run or posted (it runs once the branch has main's config)")
        return None
    # Only a commit that declares hosted_runs needs GitHub's word that the repository is public:
    # asked with the runner's token when posting, otherwise as anyone, which a public repo answers.
    try:
        declared = bool(read_config_at(src, sha).hosted_runs)
    except Exception:      # no config, or one that won't parse: the drift check says which
        declared = False
    public = (gh or GitHub(None)).is_public(full) if declared else None
    problems = drift_at(src, sha, public)
    if problems:
        log(f"{name}@{sha[:12]}: config: " + "; ".join(problems))
        post("local/ci-config", "failure", problems[0])
        if any(p.startswith(f"no {CONFIG_PATH}") or p.startswith(f"{CONFIG_PATH}:") for p in problems):
            return False
    else:
        post("local/ci-config", "success", "jobs and workflows in step; no workflow spends minutes")
    cfg = read_config_at(src, sha)
    jobs = [j for j in cfg.runnable() if only is None or j.name in only]
    aggregates = [a for a in cfg.aggregates() if only is None or a.name in only]
    for a in aggregates:      # an aggregate asked for by name brings its jobs with it
        jobs += [cfg.jobs[n] for n in a.needs if cfg.jobs[n] not in jobs]
    for j in jobs + aggregates:
        post(f"local/{j.name}", "pending", "queued on Murph")
    for j in jobs:      # an aggregate never runs itself: it's settled when its jobs end
        if track is not None:
            track(j.name, "queued")
    results: dict[str, bool] = {}
    dropped: set[str] = set()

    def started(job: Job) -> None:
        post(f"local/{job.name}", "pending", "running on Murph")
        if track is not None:
            track(job.name, "started", int(job.timeout_min * 60))

    def one(job: Job) -> None:
        try:
            one_job(job)
        finally:
            if track is not None:
                track(job.name, "ended")

    def one_job(job: Job) -> None:
        try:
            ok, summary = run_job(name, sha, job, src, stop, ref, drop, order,
                                  started=lambda: started(job))
        except Superseded as e:
            # Never left pending: a job that won't run says so (RAL-247).
            verb = "stopped" if isinstance(e, Stopped) else "not run"
            post(f"local/{job.name}", "error", f"{verb}: {e}")
            if isinstance(e, Stopped):
                log(f"{name}@{sha[:12]} {job.name}: stopped, {e}")
            results[job.name] = False
            dropped.add(job.name)
            return
        except InterruptedError:
            post(f"local/{job.name}", "error", "ci-local stopped before it ran; it reruns on start")
            results[job.name] = False
            return
        except Exception as e:  # a runner fault, not the job's: say so rather than "failed"
            log(f"{name}@{sha[:12]} {job.name}: runner error: {e!r}")
            post(f"local/{job.name}", "error", f"ci-local error: {e}"[:140])
            results[job.name] = False
            return
        results[job.name] = ok
        log(f"{name}@{sha[:12]} {job.name}: {summary}")
        post(f"local/{job.name}", "success" if ok else "failure", summary)

    with concurrent.futures.ThreadPoolExecutor(max_workers=max(1, len(jobs))) as pool:
        list(pool.map(one, jobs))
    for a in aggregates:
        failed = [n for n in a.needs if not results.get(n)]
        results[a.name] = not failed
        if any(n in dropped for n in a.needs):
            post(f"local/{a.name}", "error", f"not run: {drop.reason if drop else 'dropped'}")
        elif failed:
            post(f"local/{a.name}", "failure", f"needs {', '.join(a.needs)}; failed: {', '.join(failed)}")
        else:
            post(f"local/{a.name}", "success", f"{', '.join(a.needs)} all passed")
        log(f"{name}@{sha[:12]} {a.name}: {'passed' if not failed else 'failed: ' + ', '.join(failed)}")
    return all(results.get(j.name) for j in jobs + aggregates) and not problems


# --- The watcher -----------------------------------------------------------------------------


class State:
    """Which commits have been run, so a restart doesn't run them again."""

    def __init__(self, path: Path = ROOT / "state.json"):
        self.path = path
        self.lock = threading.Lock()
        try:
            self.data = json.loads(path.read_text())
        except (OSError, ValueError):
            self.data = {"done": {}}

    def done(self, key: str) -> bool:
        with self.lock:
            return key in self.data["done"]

    def mark(self, key: str, result: str) -> None:
        with self.lock:
            self.data["done"][key] = {"result": result, "at": int(time.time())}
            self.path.parent.mkdir(parents=True, exist_ok=True)
            tmp = self.path.with_suffix(".tmp")
            tmp.write_text(json.dumps(self.data, indent=1, sort_keys=True))
            tmp.replace(self.path)


QUEUED_HEAD = "*"   # a head found whose jobs aren't listed yet (it's being fetched)


def stalled_line(queued: dict[tuple[str, str], tuple[str, float]],
                 working: dict[tuple[str, str], tuple[str, float, int]],
                 progress: dict[tuple[str, str], float]) -> dict | None:
    """The line that has gone longest without moving (RAL-300), or None when every line moves. A line
    is one repository's one job, since those take turns. It isn't moving when jobs wait in it
    and none is running; it last moved when a job in it started or ended, or when the oldest one
    waiting was found, whichever is later. A long line that moves isn't here, however long one job has
    waited; one that starves while other lines run is. A head whose jobs aren't listed yet waits in no
    line, so it's one of its own."""
    lines: dict[tuple[str, str], list[tuple[float, str, str]]] = {}
    for (key, job), (ref, since) in queued.items():
        line = (key, job) if job == QUEUED_HEAD else (key.split("@", 1)[0], job)
        lines.setdefault(line, []).append((since, key, ref))
    busy = {(key.split("@", 1)[0], job) for key, job in working}
    still = []
    for line, waiting in lines.items():
        if line in busy:
            continue
        since, key, ref = min(waiting)
        still.append((max(since, progress.get(line, 0.0)), key, line[1], ref, len(waiting)))
    if not still:
        return None
    since, key, job, ref, waiting = min(still)
    return {"head": key, "job": None if job == QUEUED_HEAD else job, "ref": ref,
            "since": int(since), "waiting": waiting}


def write_heartbeat(path: Path, at: float, next_poll_at: float,
                    queued: dict[tuple[str, str], tuple[str, float]], running: int,
                    working: dict[tuple[str, str], tuple[str, float, int]] | None = None,
                    progress: dict[tuple[str, str], float] | None = None) -> None:
    """RAL-259: what the watchdog reads to tell a stuck runner from a quiet one. `queued` is each job
    that hasn't started, as (head key, job) -> (ref, when its head was found), the job QUEUED_HEAD
    standing for a head whose jobs aren't listed yet; `running` counts the heads being worked on,
    queued ones included. `working` is each job that's running, as (head key, job) -> (ref, when it
    started, its time limit in seconds), and `progress` when each (repository, job) line last had one
    start or end (RAL-300). Written by rename, so it's never read half-written."""
    working, progress = working or {}, progress or {}
    oldest = min(queued.items(), key=lambda kv: kv[1][1], default=None)
    beat = {
        "at": int(at),
        "next_poll_at": int(next_poll_at),
        "pid": os.getpid(),
        "heads": running,
        "queued": len(queued),
        "oldest_queued": None if oldest is None else
            {"head": oldest[0][0], "job": None if oldest[0][1] == QUEUED_HEAD else oldest[0][1],
             "ref": oldest[1][0], "since": int(oldest[1][1])},
        "stalled": stalled_line(queued, working, progress),
        "running": [{"head": key, "job": job, "ref": ref, "since": int(since), "limit": limit}
                    for (key, job), (ref, since, limit) in working.items()],
    }
    try:
        path.parent.mkdir(parents=True, exist_ok=True)
        tmp = path.with_suffix(".tmp")
        tmp.write_text(json.dumps(beat, indent=1) + "\n")
        tmp.replace(path)
    except OSError as e:
        log(f"heartbeat: couldn't write {path}: {e}")


# An artifact cargo names for its unit: `<name>-<16 hex>`, with an extension in deps/ (`.d`,
# `.rlib`, `.rmeta`, `.so`, or none for a binary), a directory in .fingerprint/ and build/.
# incremental/ is left alone: its names are `<crate>-<base36>`, not a unit's hash, and it's small
# (4K in marshal/check on 12-21).
_UNIT = re.compile(r"^(.+)-([0-9a-f]{16})(\.[A-Za-z0-9.]+)?$")
_LIB_EXTS = (".rlib", ".rmeta", ".so", ".dylib", ".a", ".dll", ".lib")


def _unit_of(sub: str, entry_name: str) -> tuple[str, str] | None:
    """A cargo artifact's (crate, hash), or None for a name cargo didn't make for a unit. A
    library's file in deps/ carries a `lib` prefix its fingerprint doesn't (`libadler2-<h>.rlib`,
    `.fingerprint/adler2-<h>`), so it's taken off for those. deps/ names a unit by its crate
    (`marshal_shim-<h>`) and .fingerprint/ and build/ by its package (`marshal-shim-<h>`), so the
    name is taken with `-` as `_`: one unit, judged and removed whole."""
    m = _UNIT.match(entry_name)
    if not m:
        return None
    name, digest, ext = m.group(1), m.group(2), m.group(3) or ""
    if sub == "deps" and ext in _LIB_EXTS and name.startswith("lib"):
        name = name[3:]
    return name.replace("-", "_"), digest


def _profiles(target: Path) -> list[Path]:
    """The profile directories of a target that hold cargo's artifacts: debug/, release/,
    <triple>/debug/ and the like, each with a deps/ directory."""
    found = []
    for p in (target, *target.glob("*"), *target.glob("*/*")):
        if p.is_dir() and not p.is_symlink() and (p / "deps").is_dir():
            found.append(p)
    return found


def _entry_size(path: Path) -> int:
    try:
        if path.is_dir() and not path.is_symlink():
            return dir_size(path)
        return path.lstat().st_blocks * 512
    except OSError:
        return 0


# A registry crate's source as its dep-info names it: `.../registry/src/<index>/<package>-<version>/`.
_REGISTRY_SRC = re.compile(r"/registry/src/[^/]+/[^/]+?-(\d+\.\d+\.\d+[^/\s]*)/")


def _unit_version(paths: list[Path]) -> str | None:
    """Which build of a crate a unit is (RAL-261), from its dep-info (`deps/<crate>-<h>.d`, or the
    `.d` in its build/ folder): a registry crate's version (`1.0.109`); "" for one of the
    repository's own crates, whose sources are named relative to the workspace and whose hash
    changes with each checkout; None when it can't be read (no dep-info, as for a build script's
    run, or a git dependency), and then the unit is left alone."""
    files = []
    for p in paths:
        if p.suffix == ".d" and p.parent.name == "deps":
            files.append(p)
        elif p.parent.name == "build" and p.is_dir() and not p.is_symlink():
            files += sorted(p.glob("*.d"))
    for f in files:
        try:
            first = f.read_text(errors="replace").split("\n", 1)[0]
        except OSError:
            continue
        sources = first.split(": ", 1)[1].split() if ": " in first else []
        if not sources:
            continue
        m = _REGISTRY_SRC.search(sources[0])
        if m:
            return m.group(1)
        if not sources[0].startswith("/"):
            return ""
    return None


def superseded_artifacts(target: Path, now: float, days: float,
                         unread: list[str] | None = None) -> list[tuple[str, list[Path], int]]:
    """The artifacts in `target` that a newer build of the same crate has superseded (RAL-256):
    each unit (`<crate>-<hash>`, its files in deps/ and its directories in .fingerprint/ and
    build/) that nothing has written in `days`, of a crate that has a unit
    written within `days`. As (unit, its paths, bytes).

    "The same crate" is its name and version (RAL-261): a lock can hold syn 1.0.109, 2.0.119 and
    3.0.2 at once (Marshal's main on 12-21), and a fresh 3.x supersedes no 2.x. The version is
    read from the unit's dep-info ([`_unit_version`]); a unit whose version can't be read is left
    alone, and named in `unread` if it's unwritten in `days`. The repository's own crates are
    judged by name alone, as before.

    Each commit of a repository builds its own crates again under new hashes, and cargo never
    removes the old ones: on 12-18 marshal/check held 21 to 33 hashes of each of its crates,
    68 G in debug/deps. Modified time stands for use, since the disk is mounted noatime: a
    unit that is fresh in every run but never rebuilt (a dependency that hasn't changed) keeps
    an old time, so a crate with nothing written lately is left whole, as possibly in use.
    Removing a unit that was still in use costs its rebuild, never a wrong result: cargo
    rebuilds whatever its fingerprint or output is missing."""
    out = []
    horizon = days * 86400
    for profile in _profiles(target):
        units: dict[tuple[str, str], list[Path]] = {}
        for sub in ("deps", ".fingerprint", "build"):
            d = profile / sub
            if not d.is_dir():
                continue
            for e in d.iterdir():
                key = _unit_of(sub, e.name)
                if key:
                    units.setdefault(key, []).append(e)
        written = {k: max(newest_mtime(p, depth=1) for p in ps) for k, ps in units.items()}
        version = {k: _unit_version(ps) for k, ps in units.items()}
        latest: dict[tuple[str, str], float] = {}
        for (crate, digest), at in written.items():
            v = version[(crate, digest)]
            if v is not None:
                latest[(crate, v)] = max(latest.get((crate, v), 0.0), at)
        for (crate, digest), paths in sorted(units.items()):
            if now - written[(crate, digest)] <= horizon:
                continue
            v = version[(crate, digest)]
            if v is None:
                if unread is not None:
                    unread.append(f"{crate}-{digest}")
            elif now - latest[(crate, v)] <= horizon:
                out.append((f"{crate}-{digest}", paths, sum(_entry_size(p) for p in paths)))
    return out


def prune_artifacts(root: Path, repos: dict[str, str], remove: bool = False,
                    now: float | None = None, days: float = ARTIFACT_KEEP_DAYS) -> dict:
    """Removes superseded artifacts inside each target directory of `root` ([`superseded_artifacts`],
    RAL-256), each target only while the prune holds its target lock, so never during a run; a
    target a run holds is skipped and said. `root` is passed in, never read from the module, and
    without `remove` it only reports, as RAL-248's prune does. One log line per target it would
    remove from (or did), with the count and size, not a line per file. Only a unit whose every
    path is gone counts as removed; one that isn't is counted as failed, said on the line, and
    left for the next prune. Returns per target `{"units": n, "gb": size}`, with `"failed": n`
    when removing, and "held"."""
    now = time.time() if now is None else now
    done: dict = {"targets": {}, "held": [], "removed": remove}
    if not repos:
        log("artifacts: no repositories configured; not pruning")
        return done
    base = root / "target"
    if not base.is_dir():
        return done
    for repo_dir in sorted(base.iterdir()):
        if not repo_dir.is_dir() or repo_dir.name not in repos:
            continue        # a retired repository's targets are RAL-248's prune's to remove
        for job_dir in sorted(repo_dir.iterdir()):
            if not job_dir.is_dir():
                continue
            label = f"{repo_dir.name}/{job_dir.name}"
            fd = target_free(root, repo_dir.name, job_dir.name)
            if fd is None:
                done["held"].append(label)
                continue
            try:
                unread: list[str] = []
                found = superseded_artifacts(job_dir, now, days, unread)
                left = f"; {len(unread)} left alone, version unread" if unread else ""
                if not found:
                    if unread:
                        done["targets"][label] = {"units": 0, "gb": 0.0, "unread": len(unread)}
                        log(f"artifacts: {label}: nothing superseded{left}")
                    continue
                if not remove:
                    size = sum(n for _, _, n in found)
                    done["targets"][label] = {"units": len(found), "gb": round(size / 1e9, 1),
                                              "unread": len(unread)}
                    log(f"artifacts: {label}: would remove {len(found)} superseded unit(s), "
                        f"{size / 1e9:.1f} G, unwritten {days:g} days, of crates rebuilt since"
                        f"{left}; report only")
                    continue
                units, size, failed = 0, 0, 0
                for _, paths, n in found:
                    for p in paths:
                        if p.is_dir() and not p.is_symlink():
                            shutil.rmtree(p, ignore_errors=True)
                        else:
                            try:
                                os.unlink(p)
                            except OSError:
                                pass
                    if any(os.path.lexists(p) for p in paths):
                        failed += 1         # counted only once it's gone
                    else:
                        units, size = units + 1, size + n
                done["targets"][label] = {"units": units, "gb": round(size / 1e9, 1),
                                          "failed": failed, "unread": len(unread)}
                log(f"artifacts: {label}: removed {units} superseded unit(s), {size / 1e9:.1f} G, "
                    f"unwritten {days:g} days, of crates rebuilt since"
                    f"{f'; {failed} failed, left for the next prune' if failed else ''}{left}")
            finally:
                os.close(fd)
    if done["held"]:
        log(f"artifacts: kept, in use: {', '.join(done['held'])}")
    return done


def serve(repos: dict[str, str], gh: GitHub, state: State, once: bool = False,
          prune_root: Path | None = None, prune_remove: bool = False,
          prune_artifacts_remove: bool = False,
          alarm: TokenAlarm | None = None, sleep=time.sleep, polls: int | None = None,
          heartbeat: Path | None = None, clock=time.time, release=None) -> None:
    """Polls until stopped. `once` is one pass that then waits for its jobs; `polls` (for tests)
    stops after that many passes. Each pass ends by writing `heartbeat` (RAL-259). `release` says
    whether a main head is a release (RAL-376): [`is_release`] unless a test gives its own."""
    release = release or is_release
    kept: set[str] = set()          # main heads kept though main moved, said once
    heartbeat = heartbeat or HEARTBEAT
    alarm = alarm or TokenAlarm()
    forbidden: set[str] = set()     # repositories last answered with a plain 403, said once
    limited = False                 # a 403 rate limit said and not yet lifted
    stop = threading.Event()
    # Each head being worked on: its ref and its Drop (RAL-247). A head mostly waits its turn in
    # TARGETS, which decides the order, so the pool is wide enough never to hold one back itself.
    running: dict[str, tuple[str, str, Drop]] = {}
    found = itertools.count()       # the order heads were found in: first-come within a class
    # Each job not started yet (RAL-259): (key, job) -> (ref, when its head was found).
    queued: dict[tuple[str, str], tuple[str, float]] = {}
    # Each job running now, and when each (repository, job) line last moved (RAL-300).
    working: dict[tuple[str, str], tuple[str, float, int]] = {}
    progress: dict[tuple[str, str], float] = {}
    pool = concurrent.futures.ThreadPoolExecutor(max_workers=64)
    log(f"ci-local watching {', '.join(repos.values())} every {POLL_SECONDS}s; "
        f"slots from {SLOTS_FILE} (default {DEFAULT_SLOTS}); logs under {ROOT}")

    pruned_at = 0.0

    def prune() -> None:
        if prune_root is None:
            return
        try:
            prune_targets(prune_root, repos, remove=prune_remove)
        except Exception as e:
            log(f"targets: prune failed: {e!r}")
        try:
            prune_artifacts(prune_root, repos, remove=prune_artifacts_remove)
        except Exception as e:
            log(f"artifacts: prune failed: {e!r}")

    def tracker(key: str, ref: str, found_at: float):
        def track(job: str, event: str, limit: int = 0) -> None:
            if event == "queued":
                queued.pop((key, QUEUED_HEAD), None)
                queued[(key, job)] = (ref, found_at)
                return
            line = (key.split("@", 1)[0], job)
            if event == "started":
                working[(key, job)] = (ref, clock(), limit)
                progress[line] = clock()
            elif working.pop((key, job), None) is not None:
                progress[line] = clock()        # one dropped while it waited moves nothing
            queued.pop((key, job), None)
        return track

    def work(name: str, full: str, sha: str, key: str, ref: str, drop: Drop, order: int,
             found_at: float) -> None:
        try:
            ok = run_commit(name, full, sha, gh, stop, ref=ref, drop=drop, order=order,
                            track=tracker(key, ref, found_at))
            if drop.is_set() and not ok:
                state.mark(key, f"dropped: {drop.reason}")
            else:
                state.mark(key, "predates-local-ci" if ok is None else "passed" if ok else "failed")
        except InterruptedError:
            pass
        except Exception as e:
            log(f"{key}: {e!r}")
            state.mark(key, f"error: {e}")
        finally:
            for k in [k for k in list(queued) if k[0] == key]:
                queued.pop(k, None)
            running.pop(key, None)

    try:
        while True:
            wait = gh.backoff_seconds()
            if wait:
                log(f"rate limit: {gh.remaining} requests left; backing off {int(wait)}s "
                    f"until GitHub's reset")
                write_heartbeat(heartbeat, clock(), clock() + wait, dict(queued), len(running),
                                dict(working), dict(progress))
                sleep(wait)
                log("rate limit: resuming")
            if time.time() - pruned_at >= PRUNE_EVERY:
                # RAL-248: at start and hourly; on the pool, so a slow walk never holds a poll.
                pruned_at = time.time()
                pool.submit(prune)
            pause = float(POLL_SECONDS)
            barred: list[str] = []      # repositories this pass answered with a plain 403
            for name, full in repos.items():
                try:
                    heads = gh.heads(full)
                except urllib.error.HTTPError as e:
                    kind, wait = github_error(e)
                    if kind == "refused":
                        # One token for every repository: the rest would be refused too.
                        pause = alarm.refused(full, e)
                        break
                    if kind == "limited":
                        # The account's limit, not the token: wait it out, no alarm, said once.
                        if not limited:
                            log(f"rate limit: GitHub answered 403 for {full} ({e}); waiting "
                                f"{int(wait)}s before the next poll; said once until it lifts")
                        limited = True
                        pause = max(wait, pause)
                        break
                    if kind == "forbidden":
                        # That repository's problem (a token that doesn't cover it): skip it.
                        barred.append(full)
                        if full not in forbidden:
                            log(f"{full}: GitHub forbids it to this token ({e}); skipping it, "
                                f"the others carry on; said once until it changes")
                            forbidden.add(full)
                        continue
                    log(f"{full}: couldn't list heads: {e}")
                    continue
                except (urllib.error.URLError, KeyError, ValueError) as e:
                    log(f"{full}: couldn't list heads: {e}")
                    continue
                if full in forbidden:
                    log(f"{full}: GitHub answers for it again")
                    forbidden.discard(full)
                if limited:
                    log("rate limit: lifted")
                    limited = False
                alarm.answered()
                # RAL-247: a pull request that moved to a newer head, or closed, drops its older
                # head's jobs: queued ones never start, running ones are stopped (RAL-288). When main
                # moves, its older heads' queued jobs go too, and a running one finishes (RAL-361),
                # except a release's, which are kept (RAL-376). A
                # commit that's still some head here (main's too, or another pull request's) is kept.
                now_at = {h["ref"]: h["sha"] for h in heads}
                current = set(now_at.values())
                for key, (rname, ref, drop) in list(running.items()):
                    sha = key.split("@", 1)[1]
                    if rname != name or sha in current:
                        continue
                    # RAL-376: a release's commit keeps its check, however fast main moves on.
                    if ref == "main" and not drop.is_set() and release(name, full, sha):
                        if key not in kept:
                            kept.add(key)
                            log(f"{key} (main): kept though main moved on: a release")
                        continue
                    newer = now_at.get(ref)
                    reason = (f"superseded by {newer[:12]}" if newer
                              else f"{ref} is no longer open")
                    if drop.drop(reason):
                        spared = drop.spares_running and any(k[0] == key for k in list(working))
                        log(f"{key} ({ref}): dropped, {reason}"
                            + ("; what's running finishes" if spared else ""))
                for h in heads:
                    key = f"{name}@{h['sha']}"
                    if key in running or state.done(key):
                        continue
                    if h["fork"]:
                        try:
                            gh.post_status(full, h["sha"], "local/skipped-fork", "failure",
                                           "a fork's branch isn't run on Murph; a maintainer "
                                           "pushes it to this repository to test it")
                        except urllib.error.URLError as e:
                            log(f"{key}: couldn't post skipped-fork: {e}")
                            continue
                        state.mark(key, "skipped-fork")
                        log(f"{key} ({h['ref']}): a fork's, skipped")
                        continue
                    log(f"{key} ({h['ref']}): queued")
                    drop = Drop(spares_running=h["ref"] == "main")
                    running[key] = (name, h["ref"], drop)
                    found_at = clock()
                    queued[(key, QUEUED_HEAD)] = (h["ref"], found_at)
                    pool.submit(work, name, full, h["sha"], key, h["ref"], drop, next(found),
                                found_at)
            if repos and len(barred) == len(repos):
                # Every repository forbidden: that's the token, whatever the code says.
                pause = alarm.refused("every repository",
                                      RuntimeError("HTTP 403 on every repository"))
            write_heartbeat(heartbeat, clock(), clock() + pause, dict(queued), len(running),
                            dict(working), dict(progress))
            if once:
                break
            if polls is not None:
                polls -= 1
                if polls <= 0:
                    break
            sleep(pause)
    except KeyboardInterrupt:
        pass
    finally:
        stop.set()
        pool.shutdown(wait=True)


# --- Command line ----------------------------------------------------------------------------


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(prog="ci-local", description=__doc__.split("\n\n")[0])
    sub = ap.add_subparsers(dest="cmd", required=True)
    s = sub.add_parser("serve", help="watch the repositories and run what's new")
    s.add_argument("--once", action="store_true", help="one pass, then wait for its jobs and exit")
    s.add_argument("--prune-targets", action="store_true",
                   help="remove target directories past the bound (RAL-248); without it, the "
                        "hourly prune only reports what it would remove")
    s.add_argument("--prune-artifacts", action="store_true",
                   help="remove superseded artifacts inside target directories (RAL-256); "
                        "without it, the hourly prune only reports what it would remove")
    t = sub.add_parser("targets", help="report what the target prune would remove, now")
    t.add_argument("--remove", action="store_true", help="and remove it")
    a = sub.add_parser("artifacts",
                       help="report what the superseded-artifact prune would remove, now")
    a.add_argument("--remove", action="store_true", help="and remove it")
    a.add_argument("--days", type=float, default=ARTIFACT_KEEP_DAYS,
                   help=f"unwritten this long, of a crate rebuilt since (default "
                        f"{ARTIFACT_KEEP_DAYS})")
    r = sub.add_parser("run", help="run one commit's jobs by hand")
    r.add_argument("repo")
    r.add_argument("sha")
    r.add_argument("--post", action="store_true", help="also post the statuses to GitHub")
    r.add_argument("--job", action="append", help="only this job (repeatable)")
    c = sub.add_parser("check-config", help="the drift check for a checkout")
    c.add_argument("checkout", type=Path)
    c.add_argument("--repo", help="owner/repo, asked on GitHub whether it's public (for hosted_runs)")
    args = ap.parse_args(argv)

    if args.cmd == "check-config":
        public = GitHub(token(posting=False)).is_public(args.repo) if args.repo else None
        problems = check_config(args.checkout, public)
        for p in problems:
            print(f"ci-local: {p}", file=sys.stderr)
        if not problems:
            print("ci-local: config in step with the workflows")
        return 1 if problems else 0
    repos = load_repos()
    if args.cmd == "targets":
        done = prune_targets(ROOT, repos, remove=args.remove)
        print(json.dumps(done, indent=2))
        return 0
    if args.cmd == "artifacts":
        done = prune_artifacts(ROOT, repos, remove=args.remove, days=args.days)
        print(json.dumps(done, indent=2))
        return 0
    if args.cmd == "run":
        if args.repo not in repos:
            ap.error(f"unknown repo {args.repo}; known: {', '.join(repos)}")
        if not re.fullmatch(r"[0-9a-f]{40}", args.sha):
            ap.error("give the full 40-character commit")
        gh = GitHub(token(posting=True)) if args.post else None
        ok = run_commit(args.repo, repos[args.repo], args.sha, gh, only=args.job)
        if ok is None:
            print(f"ci-local: {args.repo}@{args.sha}: predates local CI ({CONFIG_PATH} isn't here "
                  f"or where it left main); nothing run")
            return 0
        print(f"ci-local: {args.repo}@{args.sha}: {'passed' if ok else 'FAILED'}; "
              f"logs in {ROOT / args.repo / args.sha}")
        return 0 if ok else 1
    serve(repos, GitHub(token(posting=True)), State(), once=args.once, prune_root=ROOT,
          prune_remove=args.prune_targets, prune_artifacts_remove=args.prune_artifacts)
    return 0


if __name__ == "__main__":
    sys.exit(main())
