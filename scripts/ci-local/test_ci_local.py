"""Tests for ci-local (RAL-144). Run: python3 -m unittest discover -s scripts/ci-local"""

import atexit
import io
import json
import os
import shutil
import subprocess
import sys
import tempfile
import textwrap
import threading
import time
import unittest
from unittest import mock
import urllib.error
from email.message import Message
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
# Never the live runner's: its root (target directories, locks, state), its slots and its target
# cap are set to a scratch directory before ci_local reads them at import, so no test here can
# reach them, whichever function it calls (RAL-248: a serve() test without its own ROOT pruned
# the live ~/.cache/ci/target on 12-18).
# Under ~/.cache, as the runner's own root is: nothing builds in /tmp. Short, for socket paths.
# A fresh machine, such as GitHub's runner (RAL-255), may have no ~/.cache yet.
(Path.home() / ".cache").mkdir(exist_ok=True)
_SCRATCH = tempfile.mkdtemp(prefix="clt-", dir=Path.home() / ".cache")
atexit.register(shutil.rmtree, _SCRATCH, True)
os.environ["CI_LOCAL_ROOT"] = os.path.join(_SCRATCH, "ci")
os.environ["CI_LOCAL_SLOTS_FILE"] = os.path.join(_SCRATCH, "slots")
os.environ["CI_LOCAL_TARGET_CAP_FILE"] = os.path.join(_SCRATCH, "target-cap")
os.environ["CI_LOCAL_LANES_FILE"] = os.path.join(_SCRATCH, "lanes")
os.environ["CI_LOCAL_FIRST_FILE"] = os.path.join(_SCRATCH, "first")
os.environ.pop("CI_LOCAL_HEARTBEAT", None)      # RAL-259: under the scratch ROOT, never the live one
import ci_local  # noqa: E402

assert not str(ci_local.ROOT).startswith(str(Path.home() / ".cache" / "ci")), ci_local.ROOT
assert ci_local.HEARTBEAT.parent == ci_local.ROOT, ci_local.HEARTBEAT


# RAL-248: every directory any test here removes, through shutil.rmtree or os.rmdir, must be inside
# the scratch dir or the system temp dir. Anything else is recorded, and tearDownModule fails the
# run, whichever test did it.
_ALLOWED = (os.path.realpath(_SCRATCH), os.path.realpath(tempfile.gettempdir()))
_OUTSIDE: list[str] = []
_real_rmtree, _real_rmdir = shutil.rmtree, os.rmdir
_real_unlink, _real_remove = os.unlink, os.remove


def _check(path) -> None:
    if isinstance(path, (str, os.PathLike)) and os.path.isabs(os.fspath(path)):
        real = os.path.realpath(os.fspath(path))
        if not any(real == a or real.startswith(a + os.sep) for a in _ALLOWED):
            _OUTSIDE.append(real)


def _guarded_rmtree(path, *args, **kwargs):
    _check(path)
    if _OUTSIDE and _OUTSIDE[-1] == os.path.realpath(os.fspath(path)):
        return None     # recorded, and never done
    return _real_rmtree(path, *args, **kwargs)


def _guarded_rmdir(path, *args, **kwargs):
    if kwargs.get("dir_fd") is None:
        _check(path)
        if _OUTSIDE and _OUTSIDE[-1] == os.path.realpath(os.fspath(path)):
            return None
    return _real_rmdir(path, *args, **kwargs)


def _guarded(real):
    """RAL-256: a file's removal too, since the artifact prune unlinks files."""
    def unlink(path, *args, **kwargs):
        if kwargs.get("dir_fd") is None:
            _check(path)
            if _OUTSIDE and _OUTSIDE[-1] == os.path.realpath(os.fspath(path)):
                return None
        return real(path, *args, **kwargs)
    return unlink


shutil.rmtree = _guarded_rmtree
os.rmdir = _guarded_rmdir
os.unlink, os.remove = _guarded(_real_unlink), _guarded(_real_remove)


def tearDownModule():
    shutil.rmtree, os.rmdir = _real_rmtree, _real_rmdir
    os.unlink, os.remove = _real_unlink, _real_remove
    if _OUTSIDE:
        raise AssertionError(f"tests removed directories outside their temp dirs: {_OUTSIDE}")


class DeleteGuardTests(unittest.TestCase):
    """The guard above works: a removal outside the temp dirs is recorded, and not done."""

    def test_a_removal_outside_is_caught_and_not_done(self):
        outside = Path.home() / ".cache" / "ci-local-guard-probe-not-made"
        before = list(_OUTSIDE)
        shutil.rmtree(outside, ignore_errors=True)
        self.assertEqual(_OUTSIDE[len(before):], [os.path.realpath(outside)])
        del _OUTSIDE[len(before):]
        inside = Path(_SCRATCH) / "probe"
        inside.mkdir()
        shutil.rmtree(inside)
        self.assertFalse(inside.exists())
        self.assertEqual(_OUTSIDE, before)

    def test_a_file_removed_outside_is_caught_and_not_done(self):
        """RAL-256: the artifact prune unlinks files, so unlink is guarded too."""
        outside = Path.home() / ".cache" / "ci-local-guard-probe-file-not-made"
        before = list(_OUTSIDE)
        try:
            os.unlink(outside)
        except FileNotFoundError:
            pass
        self.assertEqual(_OUTSIDE[len(before):], [os.path.realpath(outside)])
        del _OUTSIDE[len(before):]
        inside = Path(_SCRATCH) / "probe-file"
        inside.write_text("x")
        os.unlink(inside)
        self.assertFalse(inside.exists())
        self.assertEqual(_OUTSIDE, before)


class LiveRootFenceTests(unittest.TestCase):
    """RAL-248: the tests run against a scratch root, never the live runner's."""

    def test_the_root_and_the_files_are_scratch(self):
        for path in (ci_local.ROOT, ci_local.SLOTS_FILE, ci_local.TARGET_CAP_FILE,
                     ci_local.LANES_FILE, ci_local.FIRST_FILE):
            self.assertTrue(str(path).startswith(_SCRATCH), path)


def write(root: Path, rel: str, text: str) -> None:
    p = root / rel
    p.parent.mkdir(parents=True, exist_ok=True)
    p.write_text(textwrap.dedent(text))


CONFIG = """
workflows = ["ci.yml"]

[jobs.check]
run = "cargo test"

[jobs.macos]
manual = "needs macOS"
"""

WORKFLOW = """
name: CI
on:
  workflow_dispatch:
jobs:
  check:
    runs-on: ubuntu-latest
  macos:
    runs-on: macos-15
"""


class ConfigTests(unittest.TestCase):
    def test_parses_jobs_and_manual(self):
        cfg = ci_local.parse_config(CONFIG)
        self.assertEqual(cfg.workflows, ["ci.yml"])
        self.assertEqual([j.name for j in cfg.runnable()], ["check"])
        self.assertEqual(cfg.jobs["macos"].manual, "needs macOS")

    def test_a_job_needs_run_or_manual_not_both(self):
        with self.assertRaisesRegex(ValueError, "exactly one"):
            ci_local.parse_config('[jobs.a]\nrun = "x"\nmanual = "y"\n')
        with self.assertRaisesRegex(ValueError, "exactly one"):
            ci_local.parse_config('[jobs.a]\nmem = "1G"\n')

    def test_an_aggregate_needs_jobs_run_here(self):
        cfg = ci_local.parse_config(CONFIG + '[jobs.all]\nneeds = ["check"]\n')
        self.assertEqual([a.name for a in cfg.aggregates()], ["all"])
        self.assertEqual([j.name for j in cfg.runnable()], ["check"])
        with self.assertRaisesRegex(ValueError, "isn't a job run here"):
            ci_local.parse_config(CONFIG + '[jobs.all]\nneeds = ["macos"]\n')
        with self.assertRaisesRegex(ValueError, "isn't a job run here"):
            ci_local.parse_config(CONFIG + '[jobs.all]\nneeds = ["nope"]\n')
        with self.assertRaisesRegex(ValueError, "exactly one"):
            ci_local.parse_config(CONFIG + '[jobs.all]\nneeds = ["check"]\nrun = "x"\n')

    def test_unknown_keys_are_refused(self):
        with self.assertRaisesRegex(ValueError, "unknown keys"):
            ci_local.parse_config('[jobs.a]\nrun = "x"\nruns_on = "y"\n')
        with self.assertRaisesRegex(ValueError, "unknown keys"):
            ci_local.parse_config('jobz = 1\n[jobs.a]\nrun = "x"\n')

    def test_no_jobs_is_refused(self):
        with self.assertRaisesRegex(ValueError, "no jobs"):
            ci_local.parse_config('workflows = []\n')

    def test_job_names_are_safe_for_paths_and_contexts(self):
        with self.assertRaisesRegex(ValueError, "names are"):
            ci_local.parse_config('[jobs."a/../b"]\nrun = "x"\n')

    def test_the_repos_file_lists_the_four_projects(self):
        repos = ci_local.load_repos()
        self.assertEqual(set(repos), {"rally", "marshal", "RootyRoopsDAW"})
        self.assertTrue(all(v.startswith("Castor-o7/") for v in repos.values()))


class DriftTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.root = Path(self.tmp.name)

    def tearDown(self):
        self.tmp.cleanup()

    def test_in_step(self):
        write(self.root, ".ci/local.toml", CONFIG)
        write(self.root, ".github/workflows/ci.yml", WORKFLOW)
        self.assertEqual(ci_local.check_config(self.root), [])

    def test_a_workflow_job_missing_from_the_config_is_drift(self):
        write(self.root, ".ci/local.toml", CONFIG)
        write(self.root, ".github/workflows/ci.yml", WORKFLOW + "  audit:\n    runs-on: ubuntu-latest\n")
        problems = ci_local.check_config(self.root)
        self.assertEqual(len(problems), 1)
        self.assertIn("`audit`", problems[0])

    def test_a_push_or_pull_request_trigger_is_refused_in_any_workflow(self):
        write(self.root, ".ci/local.toml", CONFIG)
        write(self.root, ".github/workflows/ci.yml", WORKFLOW.replace(
            "  workflow_dispatch:", "  push:\n    branches: [main]\n  pull_request:"))
        write(self.root, ".github/workflows/other.yml", "on: push\njobs: {}\n")
        problems = ci_local.check_config(self.root)
        self.assertTrue(any("ci.yml" in p and "pull_request" in p and "push" in p for p in problems))
        self.assertTrue(any("other.yml" in p for p in problems))

    def test_an_exempt_workflow_may_keep_triggers_only_if_every_job_is_gated_elsewhere(self):
        write(self.root, ".ci/local.toml", CONFIG + '[exempt]\n"release.yml" = "upstream only"\n')
        write(self.root, ".github/workflows/ci.yml", WORKFLOW)
        write(self.root, ".github/workflows/release.yml", """
            on:
              push:
                branches: [main]
            jobs:
              release:
                if: github.repository == 'ignition-is-go/marshal'
              publish:
                if: github.repository == 'ignition-is-go/marshal' && needs.release.outputs.skip == 'false'
              notify:
                needs: [release, publish]
                if: needs.release.result == 'success'
        """)
        self.assertEqual(ci_local.check_config(self.root), [])
        write(self.root, ".github/workflows/release.yml", """
            on: push
            jobs:
              release:
                if: github.repository == 'ignition-is-go/marshal'
              notify:
                if: needs.release.result == 'success'
              report:
                needs: release
                if: always()
        """)
        problems = ci_local.check_config(self.root)
        self.assertEqual(len(problems), 2)
        self.assertIn("`notify`", problems[0])      # no needs and no gate
        self.assertIn("`report`", problems[1])      # always() runs it even when release is skipped

    def test_a_public_repository_keeps_its_hosted_triggers_but_not_larger_runners(self):
        public = 'hosted_runs = "public repository: standard runners bill nothing"\n' + CONFIG
        write(self.root, ".ci/local.toml", public)
        write(self.root, ".github/workflows/ci.yml", WORKFLOW.replace(
            "  workflow_dispatch:", "  push:\n    branches: [main]\n  pull_request:"))
        write(self.root, ".github/workflows/other.yml", "on: push\njobs: {}\n")
        self.assertEqual(ci_local.check_config(self.root, public=True), [])
        # Declared by the checkout, so honoured only on GitHub's word: a private repository's
        # branch can't turn on billed runs by saying so, nor can one GitHub didn't answer for.
        private = ci_local.check_config(self.root, public=False)
        self.assertIn("hosted_runs set on a private repository", private[0])
        self.assertTrue(any("ci.yml" in p and "pull_request" in p for p in private[1:]))
        unknown = ci_local.check_config(self.root)
        self.assertIn("couldn't confirm", unknown[0])
        self.assertTrue(any("other.yml" in p for p in unknown[1:]))
        write(self.root, ".github/workflows/big.yml", """
            on: push
            jobs:
              fast:
                runs-on: ubuntu-latest-8-cores
              wide:
                runs-on: {group: x, labels: [windows-2022-xlarge]}
              arm:
                runs-on: ubuntu-24.04-arm
        """)
        problems = ci_local.check_config(self.root, public=True)
        self.assertEqual(len(problems), 2, problems)
        self.assertIn("`fast`", problems[0])
        self.assertIn("`wide`", problems[1])
        with self.assertRaisesRegex(ValueError, "say why"):
            ci_local.parse_config('hosted_runs = " "\n' + CONFIG)

    def test_an_exemption_needs_a_reason_and_a_workflow(self):
        with self.assertRaisesRegex(ValueError, "say why"):
            ci_local.parse_config(CONFIG + '[exempt]\n"release.yml" = ""\n')
        write(self.root, ".ci/local.toml", CONFIG + '[exempt]\n"gone.yml" = "x"\n')
        write(self.root, ".github/workflows/ci.yml", WORKFLOW)
        self.assertIn("gone.yml", ci_local.check_config(self.root)[0])

    def test_on_as_a_list(self):
        write(self.root, ".ci/local.toml", CONFIG)
        write(self.root, ".github/workflows/ci.yml",
              WORKFLOW.replace("on:\n  workflow_dispatch:", "on: [workflow_dispatch, schedule]"))
        problems = ci_local.check_config(self.root)
        self.assertTrue(any("schedule" in p for p in problems))

    def test_a_named_workflow_that_is_gone(self):
        write(self.root, ".ci/local.toml", CONFIG)
        self.assertIn("isn't there", ci_local.check_config(self.root)[0])

    def test_no_config(self):
        self.assertEqual(ci_local.check_config(self.root), [f"no {ci_local.CONFIG_PATH}"])


class RunLockTests(unittest.TestCase):
    """A rerun of a job waits for its first run, even one whose ci-local has gone."""

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.old_root = ci_local.ROOT
        ci_local.ROOT = Path(self.tmp.name)

    def tearDown(self):
        ci_local.ROOT = self.old_root
        self.tmp.cleanup()

    def test_a_job_process_holds_the_lock_after_the_runner_lets_go(self):
        with ci_local.RunLock("rally", "a" * 40, "check") as first:
            job = subprocess.Popen(["sleep", "30"], pass_fds=(first.fd,))
        # The runner's copy is closed (as when ci-local stops); the job still holds it.
        try:
            stop = threading.Event()
            stop.set()      # don't wait: report at once that it's held
            with self.assertRaises(InterruptedError):
                with ci_local.RunLock("rally", "a" * 40, "check", stop):
                    pass
            # Another job, or another commit, isn't held up.
            with ci_local.RunLock("rally", "a" * 40, "dependency-audit", stop):
                pass
            with ci_local.RunLock("rally", "b" * 40, "check", stop):
                pass
        finally:
            job.kill()
            job.wait()
        # Once the job has ended, the rerun goes ahead.
        with ci_local.RunLock("rally", "a" * 40, "check"):
            pass


class TargetLockTests(unittest.TestCase):
    """Two commits' runs of one job never share its target directory at once (RAL-144)."""

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.old_root = ci_local.ROOT
        ci_local.ROOT = Path(self.tmp.name)

    def tearDown(self):
        ci_local.ROOT = self.old_root
        self.tmp.cleanup()

    def test_another_commit_s_run_of_the_job_waits_for_the_target_directory(self):
        stop = threading.Event()
        stop.set()      # don't wait: report at once that it's held
        with ci_local.RunLock("rally", "a" * 40, "check"), \
                ci_local.TargetLock("rally", "check") as first:
            job = subprocess.Popen(["sleep", "30"], pass_fds=(first.fd,))
        # The runner's copy is closed; the first commit's job still holds the directory.
        try:
            # Another commit has its own run lock, but not the directory.
            with ci_local.RunLock("rally", "b" * 40, "check", stop):
                with self.assertRaises(InterruptedError):
                    with ci_local.TargetLock("rally", "check", stop):
                        pass
            # Another job, or another repository, builds somewhere else and isn't held up.
            with ci_local.TargetLock("rally", "dependency-audit", stop):
                pass
            with ci_local.TargetLock("muster", "check", stop):
                pass
        finally:
            job.kill()
            job.wait()
        with ci_local.TargetLock("rally", "check", stop):
            pass

    def test_the_lock_is_the_one_the_shared_directory_needs(self):
        # One lock per directory `job_env` hands out, whatever the commit.
        job = ci_local.Job(name="check", run="x")
        dirs = {ci_local.job_env("rally", job, Path("/t"), base={}, sha=sha)["CARGO_TARGET_DIR"]
                for sha in ("a" * 40, "b" * 40)}
        self.assertEqual(len(dirs), 1)
        self.assertEqual(ci_local.TargetLock("rally", "check").path.name, "target-rally-check.lock")

    def test_a_job_is_told_the_commit_under_test(self):
        job = ci_local.Job(name="check", run="x")
        env = ci_local.job_env("rally", job, Path("/t"), base={}, sha="c" * 40)
        self.assertEqual(env["CI_LOCAL_SHA"], "c" * 40)
        self.assertNotIn("CI_LOCAL_SHA", ci_local.job_env("rally", job, Path("/t"), base={}))


class PredatesTests(unittest.TestCase):
    """A branch from before local CI gets nothing; one that drops the config is still checked."""

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.repo = Path(self.tmp.name)
        self.git("init", "-q", "-b", "main")
        self.git("config", "user.email", "t@example.invalid")
        self.git("config", "user.name", "t")
        self.commit("README", "one")

    def tearDown(self):
        self.tmp.cleanup()

    def git(self, *args):
        return subprocess.run(["git", *args], cwd=self.repo, check=True, capture_output=True,
                              text=True).stdout.strip()

    def commit(self, path, text):
        write(self.repo, path, text)
        self.git("add", "-A")
        self.git("commit", "-q", "-m", path)
        return self.git("rev-parse", "HEAD")

    def test_old_branches_predate_and_new_or_dropping_ones_dont(self):
        self.git("checkout", "-q", "-b", "old")
        old = self.commit("a.txt", "old work")
        self.git("checkout", "-q", "main")
        self.assertTrue(ci_local.predates_local_ci(self.repo, old))
        self.commit(".ci/local.toml", CONFIG)
        # Still from before: main has the config now, but not where the branch left it.
        self.assertTrue(ci_local.predates_local_ci(self.repo, old))
        main = self.git("rev-parse", "HEAD")
        self.assertFalse(ci_local.predates_local_ci(self.repo, main))
        self.git("checkout", "-q", "-b", "drop")
        self.git("rm", "-q", ".ci/local.toml")
        self.git("commit", "-q", "-m", "drop it")
        dropped = self.git("rev-parse", "HEAD")
        self.assertFalse(ci_local.predates_local_ci(self.repo, dropped))
        # No history in common with main: not known to predate, so it's checked.
        self.git("checkout", "-q", "--orphan", "stray")
        self.git("rm", "-rq", "--cached", ".")
        stray = self.commit("b.txt", "stray")
        self.assertFalse(ci_local.predates_local_ci(self.repo, stray))


class FakeResponse(io.BytesIO):
    def __init__(self, body, headers):
        super().__init__(json.dumps(body).encode())
        self.headers = Message()
        for k, v in headers.items():
            self.headers[k] = v

    def __enter__(self):
        return self

    def __exit__(self, *a):
        self.close()


class FakeGitHub:
    """Answers like GitHub: ETags, 304 for an unchanged conditional request, rate headers."""

    def __init__(self):
        self.calls = []
        self.remaining = 4999
        self.pulls = [
            {"number": 7, "head": {"sha": "b" * 40, "repo": {"full_name": "Castor-o7/rally"}}},
            {"number": 8, "head": {"sha": "c" * 40, "repo": {"full_name": "someone/rally"}}},
            {"number": 9, "head": {"sha": "d" * 40, "repo": None}},  # the fork was deleted
        ]

    def __call__(self, req, data=None, timeout=None):
        self.calls.append((req.get_method(), req.full_url, req.headers.get("If-none-match"),
                           json.loads(data) if data else None))
        headers = {"X-RateLimit-Remaining": str(self.remaining), "X-RateLimit-Reset": "2000000000"}
        if req.get_method() == "POST":
            return FakeResponse({"state": "ok"}, headers)
        body = ({"commit": {"sha": "a" * 40}} if "/branches/" in req.full_url else self.pulls)
        etag = f'"{hash(json.dumps(body))}"'
        if req.headers.get("If-none-match") == etag:
            raise urllib.error.HTTPError(req.full_url, 304, "Not Modified", _headers(headers), None)
        return FakeResponse(body, {**headers, "ETag": etag})


def _headers(d):
    m = Message()
    for k, v in d.items():
        m[k] = v
    return m


class GitHubTests(unittest.TestCase):
    def test_heads_mark_forks_and_deleted_forks(self):
        gh = ci_local.GitHub("t", opener=FakeGitHub())
        heads = gh.heads("Castor-o7/rally")
        self.assertEqual([(h["ref"], h["fork"]) for h in heads],
                         [("main", False), ("pull/7", False), ("pull/8", True), ("pull/9", True)])

    def test_is_public_reads_githubs_answer_and_never_guesses(self):
        def answering(status, body):
            def opener(req, data=None, timeout=None):
                self.assertEqual(req.full_url, ci_local.API + "/repos/Castor-o7/x")
                if status != 200:
                    raise urllib.error.HTTPError(req.full_url, status, "no", _headers({}), None)
                return FakeResponse(body, {})
            return opener
        ask = lambda status, body=None: ci_local.GitHub("t", opener=answering(status, body)).is_public("Castor-o7/x")
        self.assertIs(ask(200, {"private": False, "visibility": "public"}), True)
        self.assertIs(ask(200, {"private": True, "visibility": "private"}), False)
        self.assertIs(ask(200, {"private": False, "visibility": "internal"}), False)
        self.assertIsNone(ask(404))                      # private, asked without access
        self.assertIsNone(ask(500))
        self.assertIsNone(ask(200, {"name": "x"}))       # no answer either way

        def down(req, data=None, timeout=None):
            raise urllib.error.URLError("no network")
        self.assertIsNone(ci_local.GitHub(None, opener=down).is_public("Castor-o7/x"))

    def test_without_a_token_no_authorization_is_sent(self):
        seen = []

        def opener(req, data=None, timeout=None):
            seen.append(req.get_header("Authorization"))
            return FakeResponse({"private": False}, {})
        ci_local.GitHub(None, opener=opener).is_public("Castor-o7/x")
        ci_local.GitHub("t", opener=opener).is_public("Castor-o7/x")
        self.assertEqual(seen, [None, "Bearer t"])

    def test_a_second_poll_is_conditional_and_reuses_the_answer_on_304(self):
        fake = FakeGitHub()
        gh = ci_local.GitHub("t", opener=fake)
        first = gh.heads("Castor-o7/rally")
        second = gh.heads("Castor-o7/rally")
        self.assertEqual(first, second)
        self.assertIsNone(fake.calls[0][2])
        self.assertIsNotNone(fake.calls[2][2])      # If-None-Match sent the second time

    def test_backs_off_below_the_floor_until_reset(self):
        fake = FakeGitHub()
        gh = ci_local.GitHub("t", opener=fake)
        gh.heads("Castor-o7/rally")
        self.assertEqual(gh.backoff_seconds(now=1_999_999_000), 0.0)
        fake.remaining = ci_local.RATE_FLOOR - 1
        gh.heads("Castor-o7/rally")
        self.assertEqual(gh.backoff_seconds(now=1_999_999_000), 1005.0)
        self.assertEqual(gh.backoff_seconds(now=2_000_000_100), 0.0)   # past the reset

    def test_status_body(self):
        fake = FakeGitHub()
        gh = ci_local.GitHub("t", opener=fake)
        gh.post_status("Castor-o7/rally", "a" * 40, "local/check", "success", "x" * 200)
        method, url, _, body = fake.calls[-1]
        self.assertEqual((method, url), ("POST", f"https://api.github.com/repos/Castor-o7/rally/statuses/{'a' * 40}"))
        self.assertEqual(body["context"], "local/check")
        self.assertEqual(len(body["description"]), 140)
        self.assertNotIn("target_url", body)


class RefusingGitHub(FakeGitHub):
    """GitHub with a dead token for the first `refusals` calls (401 Bad credentials, as every call
    answered from 11-24 to 12-18), then a good one."""

    def __init__(self, refusals):
        super().__init__()
        self.refusals = refusals

    def __call__(self, req, data=None, timeout=None):
        if self.refusals > 0:
            self.refusals -= 1
            self.calls.append((req.get_method(), req.full_url, None, None))
            raise urllib.error.HTTPError(req.full_url, 401, "Unauthorized",
                                         _headers({"X-RateLimit-Remaining": "59"}), None)
        return super().__call__(req, data, timeout)


class ForbiddingGitHub(FakeGitHub):
    """GitHub answering 403 for some repositories, each for its first N calls: a plain 403 (a token
    that doesn't cover it), or with `retry_after` or a `body`, a secondary rate limit."""

    def __init__(self, counts, retry_after=None, body=b'{"message": "Resource not accessible"}'):
        super().__init__()
        self.counts = dict(counts)
        self.retry_after = retry_after
        self.body = body

    def __call__(self, req, data=None, timeout=None):
        for repo, left in self.counts.items():
            if f"/repos/{repo}/" in req.full_url and left > 0:
                self.counts[repo] = left - 1
                self.calls.append((req.get_method(), req.full_url, None, None))
                headers = {"X-RateLimit-Remaining": "4000"}
                if self.retry_after:
                    headers["Retry-After"] = self.retry_after
                raise urllib.error.HTTPError(req.full_url, 403, "Forbidden", _headers(headers),
                                             io.BytesIO(self.body))
        return super().__call__(req, data, timeout)


class TokenAlarmTests(unittest.TestCase):
    """RAL-236: a refused token backs off, raises one alarm per outage, and clears it."""

    REPOS = {"rally": "Castor-o7/rally", "marshal": "Castor-o7/marshal"}

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.dir = Path(self.tmp.name)
        self.inbox_calls = []
        self.next_item = 9001
        self.logged = []
        self.log = ci_local.log
        ci_local.log = lambda *parts: self.logged.append(" ".join(map(str, parts)))
        self.addCleanup(setattr, ci_local, "log", self.log)
        self.addCleanup(self.tmp.cleanup)

    def inbox(self, *args):
        self.inbox_calls.append(args)
        if args[0] == "add":
            self.next_item += 1
            return {"recorded": self.next_item}
        return {"recorded": 1}

    def state(self):
        state = ci_local.State(self.dir / "state.json")
        for name in self.REPOS:      # every head already run: the test is the polling, not jobs
            for sha in "abcd":
                state.mark(f"{name}@{sha * 40}", "passed")
        return state

    def serve(self, fake, polls, alarm=None):
        slept = []
        alarm = alarm or ci_local.TokenAlarm(self.dir / "alarm.json", inbox=self.inbox)
        ci_local.serve(self.REPOS, ci_local.GitHub("t", opener=fake), self.state(),
                       alarm=alarm, sleep=slept.append, polls=polls)
        return slept, alarm

    def test_refused_then_answered(self):
        fake = RefusingGitHub(refusals=5)
        slept, _ = self.serve(fake, polls=7)
        # Five refused polls back off 120, 240, 480, 960, 1800 (the cap); the next answers, and
        # polling is back to every 60 s.
        self.assertEqual(slept, [120, 240, 480, 960, 1800, 60])
        # One call per refused poll, not one per repository: the token is the same for all, so
        # marshal isn't asked while rally is refused.
        self.assertTrue(all("/Castor-o7/rally/" in c[1] for c in fake.calls[:5]), fake.calls[:6])
        self.assertIn("/Castor-o7/marshal/", fake.calls[7][1])
        adds = [c for c in self.inbox_calls if c[0] == "add"]
        dones = [c for c in self.inbox_calls if c[0] == "done"]
        self.assertEqual(len(adds), 1, self.inbox_calls)
        self.assertIn("--urgent", adds[0])
        self.assertIn("--action", adds[0])
        self.assertEqual(dones, [("done", "9002", "--note",
                                  "closed by ci-local: GitHub accepts its token again")])
        self.assertEqual(json.loads((self.dir / "alarm.json").read_text()), {"item": None})
        # A line per change of state, not one per poll.
        refusing = [line for line in self.logged if "refuses the token" in line]
        self.assertEqual(len(refusing), 1, self.logged)
        self.assertEqual(len([line for line in self.logged if "answers again" in line]), 1)
        self.assertFalse([line for line in self.logged if "couldn't list heads" in line])

    def test_a_restart_mid_outage_keeps_the_one_alarm(self):
        self.serve(RefusingGitHub(refusals=10), polls=2)
        self.assertEqual(len(self.inbox_calls), 1)
        # Restarted, still refused: the alarm is read back, not raised again; then cleared.
        again = ci_local.TokenAlarm(self.dir / "alarm.json", inbox=self.inbox)
        self.assertEqual(again.item, 9002)
        self.serve(RefusingGitHub(refusals=1), polls=2, alarm=again)
        self.assertEqual([c[0] for c in self.inbox_calls], ["add", "done"])

    def test_an_alarm_rally_cant_take_is_tried_at_the_next_refusal(self):
        failing = [True]

        def inbox(*args):
            self.inbox_calls.append(args)
            if failing[0]:
                failing[0] = False
                raise RuntimeError("the service couldn't be reached")
            return {"recorded": 77}
        alarm = ci_local.TokenAlarm(self.dir / "alarm.json", inbox=inbox)
        self.serve(RefusingGitHub(refusals=2), polls=2, alarm=alarm)
        self.assertEqual([c[0] for c in self.inbox_calls], ["add", "add"])
        self.assertEqual(alarm.item, 77)

    def test_what_each_refusal_means(self):
        err = lambda code, headers=None, body=b"": urllib.error.HTTPError(
            "u", code, "x", _headers(headers or {}), io.BytesIO(body))
        kind = lambda e: ci_local.github_error(e)
        self.assertEqual(kind(err(401)), ("refused", 0.0))
        # The secondary rate limit: 403 with the primary quota untouched.
        self.assertEqual(kind(err(403, {"Retry-After": "90", "X-RateLimit-Remaining": "4000"})),
                         ("limited", 90.0))
        self.assertEqual(kind(err(403, {"X-RateLimit-Remaining": "4000"},
                                  b'{"message": "You have exceeded a secondary rate limit."}')),
                         ("limited", 300.0))
        self.assertEqual(kind(err(403, {}, b'{"message": "abuse detection mechanism"}')),
                         ("limited", 300.0))
        self.assertEqual(kind(err(403, {"X-RateLimit-Remaining": "0"})), ("limited", 300.0))
        # Any other 403: that repository's, such as a token that doesn't cover it.
        self.assertEqual(kind(err(403, {"X-RateLimit-Remaining": "4000"},
                                  b'{"message": "Resource not accessible by personal access token"}')),
                         ("forbidden", 0.0))
        self.assertEqual(kind(err(404)), ("other", 0.0))
        self.assertEqual(kind(err(500)), ("other", 0.0))
        self.assertEqual(kind(urllib.error.URLError("no network")), ("other", 0.0))
        self.assertTrue(ci_local.refused(err(401)))
        self.assertFalse(ci_local.refused(err(403, {"Retry-After": "60"})))

    def test_a_secondary_rate_limit_waits_and_raises_nothing(self):
        fake = ForbiddingGitHub({"Castor-o7/rally": 2}, retry_after="90",
                                body=b'{"message": "You have exceeded a secondary rate limit"}')
        slept, _ = self.serve(fake, polls=4)
        self.assertEqual(slept, [90, 90, 60])
        self.assertEqual(self.inbox_calls, [])
        self.assertEqual(len([l for l in self.logged if "rate limit: GitHub answered 403" in l]), 1)
        self.assertEqual(len([l for l in self.logged if "rate limit: lifted" in l]), 1)

    def test_one_repository_forbidden_among_three_is_skipped(self):
        repos = {**self.REPOS, "RootyRoopsDAW": "Castor-o7/RootyRoopsDAW"}
        fake = ForbiddingGitHub({"Castor-o7/marshal": 99})
        slept = []
        alarm = ci_local.TokenAlarm(self.dir / "alarm.json", inbox=self.inbox)
        ci_local.serve(repos, ci_local.GitHub("t", opener=fake), self.state(), alarm=alarm,
                       sleep=slept.append, polls=3)
        self.assertEqual(slept, [60, 60])
        self.assertEqual(self.inbox_calls, [])
        # The others were still polled, every pass.
        asked = [c[1] for c in fake.calls]
        self.assertEqual(len([u for u in asked if "/Castor-o7/RootyRoopsDAW/branches/" in u]), 3)
        self.assertEqual(len([l for l in self.logged if "Castor-o7/marshal: GitHub forbids" in l]), 1)

    def test_every_repository_forbidden_raises_the_alarm(self):
        fake = ForbiddingGitHub({"Castor-o7/rally": 3, "Castor-o7/marshal": 3})
        slept, _ = self.serve(fake, polls=4)
        self.assertEqual(slept, [120, 240, 480])
        self.assertEqual([c[0] for c in self.inbox_calls], ["add", "done"])
        self.assertIn("HTTP 403 on every repository", " ".join(self.inbox_calls[0]))

    def test_the_alarm_goes_through_rally_under_the_name_ci_local(self):
        # A stand-in `rally`: says its name and arguments, as a write does ({"recorded": N}).
        fake = self.dir / "rally"
        fake.write_text("#!/bin/sh\n"
                        "printf '%s\\n' \"$RALLY_NAME\" \"$@\" > \"$(dirname \"$0\")/args\"\n"
                        "echo '{\"recorded\": 4321}'\n")
        fake.chmod(0o755)
        old = ci_local.RALLY
        ci_local.RALLY = str(fake)
        self.addCleanup(setattr, ci_local, "RALLY", old)
        self.assertEqual(ci_local.rally_inbox("done", "12", "--note", "x"), {"recorded": 4321})
        self.assertEqual((self.dir / "args").read_text().split("\n")[:5],
                         ["ci-local", "inbox", "done", "12", "--note"])
        fake.write_text("#!/bin/sh\necho 'rally: the service refused it' >&2\nexit 1\n")
        with self.assertRaisesRegex(RuntimeError, "refused it"):
            ci_local.rally_inbox("add")

    def test_a_dead_token_still_learns_a_public_repository_is_public(self):
        # Lucid-stag's note on MAR-117: with hosted_runs set, local/ci-config asks GitHub whether
        # the repository is public; a dead token mustn't make that "couldn't confirm".
        seen = []

        def opener(req, data=None, timeout=None):
            seen.append(req.get_header("Authorization"))
            if req.get_header("Authorization"):
                raise urllib.error.HTTPError(req.full_url, 401, "Unauthorized", _headers({}), None)
            return FakeResponse({"private": False, "visibility": "public"}, {})
        self.assertIs(ci_local.GitHub("dead", opener=opener).is_public("Castor-o7/rally"), True)
        self.assertEqual(seen, ["Bearer dead", None])


class MachineTests(unittest.TestCase):
    def test_mem_available(self):
        self.assertEqual(ci_local.mem_available_kb("MemTotal: 1 kB\nMemAvailable:   22156000 kB\n"), 22156000)

    def test_another_fits_only_with_its_whole_cap_and_a_fifth_left(self):
        self.assertEqual(ci_local.mem_kb("10G"), 10 * 1024 * 1024)
        self.assertEqual(ci_local.mem_kb("512M"), 512 * 1024)
        self.assertGreater(ci_local.mem_kb("80%"), 1 << 40)
        self.assertEqual(ci_local.mem_total_kb("MemTotal:   30 kB\n"), 30)
        gb = 1024 * 1024
        for available, play, fits in ((16, False, True), (15.9, False, False), (30, True, False)):
            with mock.patch.object(ci_local, "mem_available_kb", lambda: int(available * gb)), \
                    mock.patch.object(ci_local, "mem_total_kb", lambda: 30 * gb), \
                    mock.patch.object(ci_local, "playing", lambda: play):
                self.assertEqual(ci_local.another_fits("10G"), fits, (available, play))

    def test_lanes_are_bounded_and_default_to_one(self):
        with tempfile.TemporaryDirectory(dir=_SCRATCH) as d:
            with mock.patch.object(ci_local, "LANES_FILE", Path(d) / "lanes"):
                self.assertEqual(ci_local.lane_count("rally", "check"), 1)
                for text, lanes in (("rally/check 0", 1), ("rally/check 99", ci_local.MAX_LANES),
                                    ("rally/check two", 1), ("marshal/check 2", 1)):
                    (Path(d) / "lanes").write_text(text)
                    self.assertEqual(ci_local.lane_count("rally", "check"), lanes, text)

    def test_playing_sees_the_game_window_not_tests_or_the_editor(self):
        play = "/usr/bin/godot --path /home/user/Documents/GitHub/Discoteque-play "
        dev = "/usr/bin/godot --path /home/user/Documents/GitHub/Discoteque"
        self.assertTrue(ci_local.playing([play]))
        self.assertTrue(ci_local.playing([dev]))
        self.assertFalse(ci_local.playing(["godot --headless --path /home/user/Documents/GitHub/Discoteque --script t.gd"]))
        self.assertFalse(ci_local.playing(["/usr/bin/godot --path /home/user/Documents/GitHub/Discoteque --editor"]))
        self.assertFalse(ci_local.playing(["godot --path /home/user/.cache/vibrant-gull/rc/new"]))

    def test_slots_one_while_playing_else_the_dial(self):
        with tempfile.TemporaryDirectory() as d:
            f = Path(d) / "slots"
            old = ci_local.SLOTS_FILE
            ci_local.SLOTS_FILE = f
            try:
                self.assertEqual(ci_local.slot_count(False), ci_local.DEFAULT_SLOTS)
                f.write_text("3\n")
                self.assertEqual(ci_local.slot_count(False), 3)
                self.assertEqual(ci_local.slot_count(True), 1)
                f.write_text("junk")
                self.assertEqual(ci_local.slot_count(False), ci_local.DEFAULT_SLOTS)
            finally:
                ci_local.SLOTS_FILE = old


class SaidTests(unittest.TestCase):
    """RAL-265: a commit status is public, so its description names no account."""

    def test_a_log_under_the_home_directory_is_written_from_tilde(self):
        home = Path.home()
        log = home / ".cache" / "ci" / "rally" / ("a" * 40) / "check.log"
        line = ci_local.said("failed (exit 1)", 61, log)
        self.assertEqual(line, "failed (exit 1) in 1m01s on Murph; log ~/.cache/ci/rally/" + "a" * 40 + "/check.log")
        self.assertNotIn(str(home), line)
        self.assertNotIn(home.name, line)

    def test_a_log_elsewhere_keeps_its_path(self):
        self.assertEqual(ci_local.said_path(Path("/var/ci/rally/x/check.log")), "/var/ci/rally/x/check.log")

    def test_the_home_directory_is_matched_as_a_path_not_as_text(self):
        # A sibling whose name starts with the home's isn't under it.
        sibling = Path(str(Path.home()) + "-old") / "ci" / "check.log"
        self.assertEqual(ci_local.said_path(sibling), str(sibling))


class CommandTests(unittest.TestCase):
    def test_the_job_runs_capped_in_a_scope(self):
        job = ci_local.Job(name="check", run="cargo test", mem="8G", cpu="600%", timeout_min=20)
        cmd = ci_local.job_command(job, play=False)
        self.assertEqual(cmd[:4], ["systemd-run", "--user", "--scope", "--quiet"])
        self.assertIn("--expand-environment=no", cmd)
        self.assertIn("MemoryMax=8G", cmd)
        self.assertIn("MemorySwapMax=0", cmd)
        self.assertIn("CPUQuota=600%", cmd)
        self.assertNotIn("--nice=19", cmd)
        self.assertEqual(cmd[cmd.index("--") + 1:], ["timeout", "--kill-after=30s", "20m",
                                                      "bash", "-eo", "pipefail", "-c", "cargo test"])

    def test_a_run_s_scope_has_a_name_of_its_own(self):
        job = ci_local.Job(name="check", run="x")
        one, two = (ci_local.run_unit("rally", "a" * 40, "check") for _ in range(2))
        self.assertNotEqual(one, two)
        self.assertTrue(one.startswith("ci-local-rally-aaaaaaaaaaaa-check-") and one.endswith(".scope"))
        cmd = ci_local.job_command(job, play=False, unit=one)
        self.assertLess(cmd.index(f"--unit={one}"), cmd.index("--"))

    def test_play_mode_lowers_cpu_and_priority_but_never_raises_cpu(self):
        hi = ci_local.job_command(ci_local.Job(name="a", run="x", cpu="600%"), play=True)
        self.assertIn("CPUQuota=200%", hi)
        self.assertIn("--nice=19", hi)
        lo = ci_local.job_command(ci_local.Job(name="a", run="x", cpu="100%"), play=True)
        self.assertIn("CPUQuota=100%", lo)

    def test_a_job_inherits_no_secrets_and_only_the_allow_list(self):
        base = {"PATH": "/usr/bin", "HOME": "/home/x", "LANG": "C.UTF-8", "LC_ALL": "C",
                "XDG_RUNTIME_DIR": "/run/user/1000", "GH_TOKEN": "t", "GITHUB_TOKEN": "t",
                "CI_LOCAL_TOKEN": "t", "CI_LOCAL_TOKEN_FILE": "/f", "SSH_AUTH_SOCK": "/s",
                "RALLY_DB_PASSWORD_FILE": "/p", "MY_SECRET": "s", "AWS_ACCESS_KEY": "k",
                "PGPASSWORD": "p", "EDITOR": "vim", "LC_TOKEN": "sneaky"}
        env = ci_local.job_env("rally", ci_local.Job(name="check", run="x"), Path("/t"), base=base)
        for k in ("PATH", "HOME", "LANG", "LC_ALL", "XDG_RUNTIME_DIR"):
            self.assertIn(k, env)
        for k in ("GH_TOKEN", "GITHUB_TOKEN", "CI_LOCAL_TOKEN", "CI_LOCAL_TOKEN_FILE", "SSH_AUTH_SOCK",
                  "RALLY_DB_PASSWORD_FILE", "MY_SECRET", "AWS_ACCESS_KEY", "PGPASSWORD", "EDITOR",
                  "LC_TOKEN"):
            self.assertNotIn(k, env)

    def test_a_job_cant_ask_for_a_secret_by_name(self):
        with self.assertRaisesRegex(ValueError, "looks like a secret"):
            ci_local.job_env("rally", ci_local.Job(name="c", run="x", env={"GH_TOKEN": "x"}), Path("/t"), base={})

    def test_env_keeps_builds_out_of_tmp(self):
        job = ci_local.Job(name="check", run="x", env={"FOO": "1"})
        env = ci_local.job_env("rally", job, Path("/home/x/.cache/ci/tmp/t"))
        self.assertEqual(env["TMPDIR"], "/home/x/.cache/ci/tmp/t")
        self.assertTrue(env["CARGO_TARGET_DIR"].endswith("/target/rally/check"))
        self.assertFalse(env["CARGO_TARGET_DIR"].startswith("/tmp"))
        self.assertEqual((env["CI"], env["FOO"]), ("true", "1"))


class TokenTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.file = Path(self.tmp.name) / "token"
        self.old = os.environ.get("CI_LOCAL_TOKEN_FILE")
        os.environ["CI_LOCAL_TOKEN_FILE"] = str(self.file)

    def tearDown(self):
        if self.old is None:
            os.environ.pop("CI_LOCAL_TOKEN_FILE", None)
        else:
            os.environ["CI_LOCAL_TOKEN_FILE"] = self.old
        self.tmp.cleanup()

    def test_posting_fails_closed_without_the_token_file(self):
        with self.assertRaises(SystemExit) as e:
            ci_local.token(posting=True)
        self.assertIn("won't fall back", str(e.exception))

    def test_a_run_that_doesnt_post_needs_no_token(self):
        self.assertIsNone(ci_local.token(posting=False))

    def test_the_file_must_be_private(self):
        self.file.write_text("tok\n")
        self.file.chmod(0o644)
        with self.assertRaisesRegex(SystemExit, "chmod 600"):
            ci_local.token(posting=True)
        self.file.chmod(0o600)
        self.assertEqual(ci_local.token(posting=True), "tok")

    def test_no_gh_fallback_anywhere(self):
        src = (Path(__file__).parent / "ci_local.py").read_text()
        self.assertNotIn('"gh", "auth", "token"', src)


class TmpTests(unittest.TestCase):
    def test_tmpdir_leaves_room_for_unix_sockets(self):
        t = ci_local.short_tmp("RootyRoopsDAW", "f" * 40, "windows-cross-check")
        # marshal's codex_bridge test binds a socket some 60 bytes deep in TMPDIR; 108 is the limit.
        # Measured for the live root's length (~/.cache/ci), not this run's scratch root, which is
        # longer (RAL-255: on GitHub's /home/runner it came to exactly 108). Only lengths are added:
        # ROOT is never pointed at the live root, even for a moment (RAL-248's incident).
        self.assertEqual(t.parent.parent, ci_local.ROOT)
        below_root = len(str(t)) - len(str(ci_local.ROOT))
        live_root = Path.home() / ".cache" / "ci"
        self.assertLess(len(str(live_root)) + below_root + 60, 108)
        self.assertNotEqual(t, ci_local.short_tmp("RootyRoopsDAW", "f" * 40, "rust"))
        self.assertFalse(str(t).startswith("/tmp"))


class StateTests(unittest.TestCase):
    def test_survives_a_restart(self):
        with tempfile.TemporaryDirectory() as d:
            s = ci_local.State(Path(d) / "state.json")
            s.mark("rally@" + "a" * 40, "passed")
            again = ci_local.State(Path(d) / "state.json")
            self.assertTrue(again.done("rally@" + "a" * 40))
            self.assertFalse(again.done("rally@" + "b" * 40))


class PruneTargetsTests(unittest.TestCase):
    """RAL-248: the cargo target directories stay bounded, by ci-local itself. Every call names its
    own temp root: prune_targets never reads one from the module."""

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory(dir=_SCRATCH)
        self.root = Path(self.tmp.name) / "ci"
        self.old = (ci_local.TARGET_CAP_FILE, ci_local.log)
        ci_local.TARGET_CAP_FILE = Path(self.tmp.name) / "cap"
        self.logged = []
        ci_local.log = lambda *parts: self.logged.append(" ".join(map(str, parts)))
        self.now = time.time()

    def tearDown(self):
        ci_local.TARGET_CAP_FILE, ci_local.log = self.old
        self.tmp.cleanup()

    def target(self, name, job, kb, days_ago):
        d = self.root / "target" / name / job
        (d / "debug").mkdir(parents=True)
        (d / "debug" / "blob").write_bytes(os.urandom(kb * 1024))
        stamp = d / ci_local.USED_STAMP
        stamp.touch()
        at = self.now - days_ago * 86400
        os.utime(stamp, (at, at))
        return d

    def five(self):
        return {
            "muster": self.target("muster", "check", 8, 1),              # left repos.toml
            "idle": self.target("rally", "dependency-audit", 8, 20),     # unused 20 days
            "old": self.target("marshal", "conformance", 40, 3),         # least recently used
            "mid": self.target("marshal", "check", 40, 2),
            "new": self.target("rally", "check", 40, 0),
        }

    REPOS = {"marshal": "x/marshal", "rally": "x/rally"}

    def test_report_only_removes_nothing_and_says_what_it_would(self):
        t = self.five()
        ci_local.TARGET_CAP_FILE.write_text("0.0001\n")              # 100 KB
        done = ci_local.prune_targets(self.root, self.REPOS, now=self.now)
        self.assertFalse(done["removed"])
        self.assertEqual(done["retired"], ["muster/check"])
        self.assertTrue(all(p.exists() for p in t.values()))
        would = [l for l in self.logged if "would remove" in l]
        self.assertEqual(len(would), 3)
        self.assertIn(f"would remove {t['muster']} (0.0 G, not in repos.toml); report only", would[0])
        self.assertIn("report only, would have dropped retired muster/check", self.logged[-1])

    def unstamped(self, name, job, kb, top_days_ago, inside_days_ago):
        """A target from before RAL-248's stamp: its top folder old, a file two levels down newer,
        as marshal/conformance was on 12-18 (folder 11-11, debug/deps 17:19)."""
        d = self.root / "target" / name / job
        (d / "debug" / "deps").mkdir(parents=True)
        blob = d / "debug" / "deps" / "blob"
        blob.write_bytes(os.urandom(kb * 1024))
        inside = self.now - inside_days_ago * 86400
        for p in (blob, d / "debug" / "deps", d / "debug"):
            os.utime(p, (inside, inside))
        top = self.now - top_days_ago * 86400
        os.utime(d, (top, top))
        return d

    def test_an_unstamped_target_is_never_idle_on_sight_and_is_named(self):
        """RAL-254: no stamp is unknown age, even with a top folder 37 days old and nothing newer:
        a report names it and stamps nothing; a removing prune stamps it, so its days count from
        then, and removes nothing as idle."""
        conformance = self.unstamped("marshal", "conformance", 8, 37, 0)
        stale = self.unstamped("rally", "check", 8, 40, 30)
        done = ci_local.prune_targets(self.root, self.REPOS, now=self.now)
        self.assertEqual(done["idle"], [])
        self.assertEqual(done["unstamped"], ["marshal/conformance", "rally/check"])
        self.assertFalse((conformance / ci_local.USED_STAMP).exists(), "a report writes nothing")
        self.assertIn("targets: report only; no stamp, age unknown, so not idle: "
                      "marshal/conformance, rally/check; would leave", self.logged[-1])
        self.assertNotIn("stamped now", self.logged[-1])
        done = ci_local.prune_targets(self.root, self.REPOS, remove=True, now=self.now)
        self.assertEqual(done["idle"], [])
        self.assertTrue(conformance.exists() and stale.exists())
        self.assertTrue((conformance / ci_local.USED_STAMP).exists())
        self.assertIn("(stamped now)", self.logged[-1])
        # Stamped now, so 15 days on it is idle by its stamp.
        later = self.now + 15 * 86400
        done = ci_local.prune_targets(self.root, self.REPOS, remove=True, now=later)
        self.assertEqual(done["idle"], ["marshal/conformance", "rally/check"])
        self.assertEqual(done["unstamped"], [])

    def test_over_the_cap_an_unstamped_target_is_aged_by_its_newest_file(self):
        """RAL-254: in the over-cap order an unstamped target's age is the newest mtime two levels
        down, not its top folder's: here the one built today outlives one stamped 2 days ago."""
        built_today = self.unstamped("marshal", "conformance", 40, 37, 0)
        stamped = self.target("marshal", "check", 40, 2)
        ci_local.TARGET_CAP_FILE.write_text("0.00006\n")              # 60 KB: one must go
        done = ci_local.prune_targets(self.root, self.REPOS, remove=True, now=self.now)
        self.assertEqual(done["over_cap"], ["marshal/check"])
        self.assertTrue(built_today.exists())
        self.assertFalse(stamped.exists())

    def test_newest_mtime_reaches_two_levels_and_no_further(self):
        d = self.unstamped("rally", "check", 1, 30, 1)
        deep = d / "debug" / "deps" / "x"
        deep.mkdir()
        os.utime(deep, (self.now, self.now))                         # three levels: not read
        day = self.now - 86400
        os.utime(d / "debug" / "deps", (day, day))                    # the mkdir moved it
        self.assertAlmostEqual(ci_local.newest_mtime(d), self.now - 86400, delta=1)

    def test_retired_idle_and_over_the_cap_go_in_that_order(self):
        t = self.five()
        ci_local.TARGET_CAP_FILE.write_text("0.0001\n")              # 100 KB
        done = ci_local.prune_targets(self.root, self.REPOS, remove=True, now=self.now)
        self.assertEqual(done["retired"], ["muster/check"])
        self.assertEqual(done["idle"], ["rally/dependency-audit"])
        self.assertEqual(done["over_cap"], ["marshal/conformance"])
        self.assertFalse(t["muster"].exists() or t["idle"].exists() or t["old"].exists())
        self.assertFalse((self.root / "target" / "muster").exists())
        self.assertTrue(t["mid"].exists() and t["new"].exists())
        self.assertLessEqual(done["total_gb"], done["cap_gb"])
        # One line per removal, with its path and size, and one summing up.
        removed = [l for l in self.logged if l.startswith("targets: removed ")]
        self.assertEqual(len(removed), 3)
        self.assertIn(f"targets: removed {t['old']} (0.0 G, least recently used, over the cap)",
                      removed)
        line = self.logged[-1]
        for said in ("dropped retired muster/check", "dropped unused 14d rally/dependency-audit",
                     "dropped over the cap marshal/conformance", "G cap"):
            self.assertIn(said, line)
        # Within the bound: nothing done, nothing said.
        self.logged.clear()
        done = ci_local.prune_targets(self.root, self.REPOS, remove=True, now=self.now)
        self.assertEqual(done["retired"] + done["idle"] + done["over_cap"], [])
        self.assertEqual(self.logged, [])

    def test_a_target_a_run_holds_is_kept(self):
        held = self.target("muster", "check", 8, 1)
        fd = ci_local.target_free(self.root, "muster", "check")
        job = subprocess.Popen(["sleep", "30"], pass_fds=(fd,))
        os.close(fd)
        try:
            done = ci_local.prune_targets(self.root, {"rally": "x/rally"}, remove=True,
                                          now=self.now)
            self.assertEqual(done["held"], ["muster/check"])
            self.assertTrue(held.exists())
            self.assertIn("kept, in use muster/check", self.logged[-1])
        finally:
            job.kill()
            job.wait()
        done = ci_local.prune_targets(self.root, {"rally": "x/rally"}, remove=True, now=self.now)
        self.assertEqual(done["retired"], ["muster/check"])
        self.assertFalse(held.exists())

    def test_no_repositories_prunes_nothing(self):
        kept = self.target("rally", "check", 8, 0)
        done = ci_local.prune_targets(self.root, {}, remove=True, now=self.now)
        self.assertEqual(done["retired"], [])
        self.assertTrue(kept.exists())

    def test_serve_prunes_only_a_root_it_is_given(self):
        calls = []
        old = ci_local.prune_targets
        ci_local.prune_targets = lambda *a, **k: calls.append((a, k)) or {}
        try:
            class Gh:
                def backoff_seconds(self):
                    return 0.0

                def heads(self, full):
                    return []
            alarm = ci_local.TokenAlarm(Path(self.tmp.name) / "alarm.json",
                                        inbox=lambda *a: {"recorded": 1})
            state = ci_local.State(Path(self.tmp.name) / "s.json")
            ci_local.serve({"rally": "x/rally"}, Gh(), state, alarm=alarm,
                           sleep=lambda _: None, polls=1)
            self.assertEqual(calls, [])
            ci_local.serve({"rally": "x/rally"}, Gh(), state, alarm=alarm,
                           sleep=lambda _: None, polls=1, prune_root=self.root)
            self.assertEqual(calls, [((self.root, {"rally": "x/rally"}), {"remove": False})])
        finally:
            ci_local.prune_targets = old

    def test_the_cap_file_and_the_default(self):
        self.assertEqual(ci_local.target_cap_gb(), ci_local.DEFAULT_TARGET_CAP_GB)
        ci_local.TARGET_CAP_FILE.write_text("80\n")
        self.assertEqual(ci_local.target_cap_gb(), 80.0)
        for bad in ("0", "-5", "lots"):
            ci_local.TARGET_CAP_FILE.write_text(bad)
            self.assertEqual(ci_local.target_cap_gb(), ci_local.DEFAULT_TARGET_CAP_GB)

    def test_a_job_marks_its_target_used(self):
        ci_local.mark_target_used("rally", "check")
        stamp = ci_local.ROOT / "target" / "rally" / "check" / ci_local.USED_STAMP
        self.assertTrue(str(stamp).startswith(_SCRATCH))
        self.assertTrue(stamp.exists())
        self.assertAlmostEqual(ci_local.last_used(stamp.parent), time.time(), delta=5)


class SlotOrderTests(unittest.TestCase):
    """RAL-260: slots go in order, main first, not to whoever looks first; a job waiting for a slot
    holds no target lock."""

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory(dir=_SCRATCH)
        self.logged = []
        self.patches = [mock.patch.object(ci_local, "ROOT", Path(self.tmp.name)),
                        mock.patch.object(ci_local, "slot_count", lambda play: 2),
                        mock.patch.object(ci_local, "playing", lambda: False),
                        mock.patch.object(ci_local, "mem_available_kb", lambda: 1 << 40),
                        mock.patch.object(ci_local, "log",
                                          lambda *parts: self.logged.append(" ".join(map(str, parts)))),
                        mock.patch.object(ci_local, "TARGETS", ci_local.TargetQueue())]
        if hasattr(ci_local, "SlotQueue"):
            self.patches.append(mock.patch.object(ci_local, "SLOTS", ci_local.SlotQueue()))
        for m in self.patches:
            m.start()
        self.stop = threading.Event()

    def tearDown(self):
        self.stop.set()
        for m in reversed(self.patches):
            m.stop()
        self.tmp.cleanup()

    def _until(self, cond, secs=10):
        deadline = time.time() + secs
        while not cond() and time.time() < deadline:
            time.sleep(0.01)
        return cond()

    def test_two_busy_directories_dont_hand_their_slots_to_their_own_successors(self):
        """Today's starvation, 12-21: rally/check's and marshal/conformance's chains held both
        slots, each job's successor in the same directory taking the slot it gave back, while
        marshal/check waited from 10:52:59 to past 11:06. Here a third directory's job, waiting
        while the two chains hold both slots, has the third slot given out."""
        starts, lock = [], threading.Lock()

        def chain(repo, job, n):
            for _ in range(n):
                with ci_local.TARGETS.turn(repo, job, "main", None, self.stop), \
                        ci_local.Slot(self.stop):
                    with lock:
                        starts.append(f"{repo}/{job}")
                    time.sleep(0.1)
        chains = [threading.Thread(target=chain, args=("rally", "check", 6)),
                  threading.Thread(target=chain, args=("marshal", "conformance", 6))]
        for t in chains:
            t.start()
        self.assertTrue(self._until(lambda: len(starts) >= 2))
        starved = threading.Thread(target=chain, args=("marshal", "check", 1))
        starved.start()
        for t in chains + [starved]:
            t.join(20)
        self.assertLessEqual(starts.index("marshal/check"), 3, starts)

    def test_main_first_then_first_come(self):
        held = [ci_local.Slot(self.stop).__enter__() for _ in range(2)]
        got = []

        def wait(label, ref):
            with ci_local.Slot(self.stop, ref):
                got.append(label)
        threads = []
        for label, ref in (("pr-early", "pull/8"), ("pr-late", "pull/9"), ("main", "main")):
            t = threading.Thread(target=wait, args=(label, ref))
            t.start()
            threads.append(t)
            self.assertTrue(self._until(lambda: ci_local.SLOTS.depth() == len(threads)))
        held[0].__exit__(None, None, None)
        for t in threads:
            t.join(10)
        held[1].__exit__(None, None, None)
        self.assertEqual(got, ["main", "pr-early", "pr-late"])

    def test_a_job_waiting_for_a_slot_holds_no_target_lock(self):
        held = [ci_local.Slot(self.stop).__enter__() for _ in range(2)]
        ran = threading.Event()

        def job():
            with ci_local.TARGETS.turn("marshal", "check", "main", None, self.stop), \
                    ci_local.slot_then_target("marshal", "check", self.stop):
                ran.set()
        t = threading.Thread(target=job)
        t.start()
        self.assertTrue(self._until(lambda: ci_local.SLOTS.depth() == 1))
        fd = ci_local.target_free(ci_local.ROOT, "marshal", "check")
        self.assertIsNotNone(fd, "waiting for a slot, it holds the turn but not the file lock")
        os.close(fd)
        held[0].__exit__(None, None, None)
        t.join(10)
        held[1].__exit__(None, None, None)
        self.assertTrue(ran.is_set())

    def test_a_head_dropped_while_waiting_for_a_slot_never_starts(self):
        """12-21, 11:10: #187's old head, dropped at 10:54:32 while its check held its turn and
        waited for a slot, ran when slots opened. Now it leaves with Superseded, slot and turn
        given back."""
        held = [ci_local.Slot(self.stop).__enter__() for _ in range(2)]
        drop, got = ci_local.Drop(), []

        def job():
            try:
                with ci_local.TARGETS.turn("marshal", "check", "pull/187", drop, self.stop), \
                        ci_local.slot_then_target("marshal", "check", self.stop, "pull/187", drop):
                    got.append("ran")
            except ci_local.Superseded as e:
                got.append(f"dropped: {e}")
        t = threading.Thread(target=job)
        t.start()
        self.assertTrue(self._until(lambda: ci_local.SLOTS.depth() == 1))
        drop.drop("superseded by bbbbbbbbbbbb")
        t.join(10)
        self.assertEqual(got, ["dropped: superseded by bbbbbbbbbbbb"])
        self.assertEqual(ci_local.SLOTS.depth(), 0)
        for s in held:
            s.__exit__(None, None, None)
        with ci_local.TARGETS.turn("marshal", "check", "main", None, self.stop), \
                ci_local.slot_then_target("marshal", "check", self.stop) as (slot, fd):
            pass                                    # its turn and target were given back

    def test_a_head_dropped_as_it_wins_its_slot_gives_it_back(self):
        drop = ci_local.Drop()
        real = ci_local.target_free

        def free_then_drop(*a):
            drop.drop("superseded by cccccccccccc")
            return real(*a)
        with mock.patch.object(ci_local, "target_free", free_then_drop):
            with self.assertRaises(ci_local.Superseded):
                with ci_local.slot_then_target("marshal", "check", self.stop, "pull/187", drop):
                    self.fail("a dropped head started")
        both = [ci_local.Slot(self.stop).__enter__() for _ in range(2)]     # slot given back
        for s in both:
            s.__exit__(None, None, None)
        fd = ci_local.target_free(ci_local.ROOT, "marshal", "check")       # and the lock
        self.assertIsNotNone(fd)
        os.close(fd)

    def test_a_target_held_outside_the_queue_gives_the_slot_back_while_it_waits(self):
        outside = ci_local.target_free(ci_local.ROOT, "marshal", "check")    # a leaked child, say
        ran = threading.Event()

        def job():
            with ci_local.slot_then_target("marshal", "check", self.stop) as (slot, fd):
                ran.set()
        t = threading.Thread(target=job)
        t.start()
        self.assertTrue(self._until(lambda: any("has the target directory" in l for l in self.logged)))
        both = [ci_local.Slot(self.stop).__enter__() for _ in range(2)]     # both free meanwhile
        for s in both:
            s.__exit__(None, None, None)
        self.assertFalse(ran.is_set())
        os.close(outside)
        t.join(15)
        self.assertTrue(ran.is_set())


class PruneArtifactsTests(unittest.TestCase):
    """RAL-256: inside a target, the units of a crate rebuilt since, unwritten for `days`, are
    removed, and nothing else. Every call names its own temp root."""

    REPOS = {"marshal": "x/marshal", "rally": "x/rally"}

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory(dir=_SCRATCH)
        self.root = Path(self.tmp.name) / "ci"
        self.old = ci_local.log
        self.logged = []
        ci_local.log = lambda *parts: self.logged.append(" ".join(map(str, parts)))
        self.now = time.time()

    def tearDown(self):
        ci_local.log = self.old
        self.tmp.cleanup()

    def unit(self, target, crate, package, digest, days_ago, lib=False, profile="debug",
             version=None, dep_info=None):
        """One cargo unit as cargo lays it out: its deps/ file (a test binary, or a library's
        `lib<crate>-<h>.rlib` and `.rmeta`), its `.d`, its .fingerprint/ folder under the package's
        name, all written `days_ago`. The `.d` names the sources as cargo does: a registry crate's
        by absolute path with its version, the repository's own (no `version`) relative to the
        workspace; `dep_info` writes that text instead."""
        p = target / profile
        made = []
        for sub in ("deps", ".fingerprint"):
            (p / sub).mkdir(parents=True, exist_ok=True)
        names = [f"lib{crate}-{digest}.rlib", f"lib{crate}-{digest}.rmeta"] if lib else [f"{crate}-{digest}"]
        for n in names:
            f = p / "deps" / n
            f.write_bytes(os.urandom(4096))
            made.append(f)
        d = p / "deps" / f"{crate}-{digest}.d"
        src = (f"/home/u/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/{package}-{version}/src/lib.rs"
               if version else f"crates/{package}/src/lib.rs")
        d.write_text(dep_info if dep_info is not None else f"{d}: {src}\n\n{src}:\n")
        made.append(d)
        fp = p / ".fingerprint" / f"{package}-{digest}"
        fp.mkdir()
        (fp / "output").write_text("x")
        made += [fp / "output", fp]
        at = self.now - days_ago * 86400
        for m in made:
            os.utime(m, (at, at))
        return made

    def target(self, name="marshal", job="check"):
        return self.root / "target" / name / job

    def test_old_hashes_of_a_rebuilt_crate_go_and_the_rest_stays(self):
        t = self.target()
        old = self.unit(t, "marshal_shim", "marshal-shim", "1" * 16, 10)
        older = self.unit(t, "marshal_shim", "marshal-shim", "2" * 16, 20, lib=True)
        new = self.unit(t, "marshal_shim", "marshal-shim", "3" * 16, 0)
        recent = self.unit(t, "marshal_shim", "marshal-shim", "4" * 16, 2)      # within 3 days: kept
        quiet = self.unit(t, "serde", "serde", "5" * 16, 40, lib=True)        # never rebuilt: in use
        other = self.target("rally", "check")
        elsewhere = self.unit(other, "rally", "rally", "6" * 16, 10)
        self.unit(other, "rally", "rally", "7" * 16, 0)
        (t / "debug" / "marshal-shim").write_text("uplifted")                    # not a unit: kept
        inc = t / "debug" / "incremental" / "marshal_shim-1ab2cd3ef4gh5"      # left alone
        inc.mkdir(parents=True)
        os.utime(inc, (self.now - 10 * 86400,) * 2)
        done = ci_local.prune_artifacts(self.root, self.REPOS, now=self.now)
        self.assertFalse(done["removed"])
        self.assertEqual(done["targets"]["marshal/check"]["units"], 2, done)
        self.assertEqual(done["targets"]["rally/check"]["units"], 1, done)
        self.assertTrue(all(p.exists() for p in old + older + elsewhere), "a report removes nothing")
        self.assertIn("marshal/check: would remove 2 superseded unit(s)", "\n".join(self.logged))
        self.assertTrue(any(l.endswith("; report only") for l in self.logged))
        done = ci_local.prune_artifacts(self.root, self.REPOS, remove=True, now=self.now)
        self.assertTrue(done["removed"])
        self.assertFalse(any(p.exists() for p in old + older + elsewhere),
                         "each unit goes whole: its deps/ files under the crate's name and its "
                         ".fingerprint/ folder under the package's")
        self.assertTrue(all(p.exists() for p in new + recent + quiet))
        self.assertTrue((t / "debug" / "marshal-shim").exists())
        self.assertTrue(inc.exists(), "incremental/ isn't judged: its names aren't a unit's hash")
        self.assertEqual(done["targets"]["marshal/check"]["failed"], 0)
        self.assertEqual(ci_local.prune_artifacts(self.root, self.REPOS, remove=True, now=self.now)["targets"], {},
                         "nothing left to remove")

    def test_a_unit_that_isnt_removed_is_failed_not_counted(self):
        t = self.target()
        stuck = self.unit(t, "marshal_shim", "marshal-shim", "1" * 16, 10)
        gone = self.unit(t, "marshal_shim", "marshal-shim", "2" * 16, 10)
        self.unit(t, "marshal_shim", "marshal-shim", "3" * 16, 0)
        real = os.unlink

        def unlink(path, *args, **kwargs):
            if kwargs.get("dir_fd") is None and os.fspath(path) == os.fspath(stuck[0]):
                raise PermissionError(13, "Permission denied", os.fspath(path))
            return real(path, *args, **kwargs)
        with mock.patch("os.unlink", unlink):
            done = ci_local.prune_artifacts(self.root, self.REPOS, remove=True, now=self.now)
        got = done["targets"]["marshal/check"]
        self.assertEqual((got["units"], got["failed"]), (1, 1), done)
        self.assertTrue(stuck[0].exists())
        self.assertFalse(any(p.exists() for p in gone))
        self.assertIn("marshal/check: removed 1 superseded unit(s)", self.logged[-1])
        self.assertIn("; 1 failed, left for the next prune", self.logged[-1])

    def test_a_crate_is_judged_by_name_and_version(self):
        """RAL-261, Marshal main's lock on 12-21: syn 1.0.109, 2.0.119 and 3.0.2, getrandom 0.3.4 and
        0.4.3. A fresh 3.x supersedes old 3.x units and never a 2.x or 1.x that main still uses."""
        t = self.target()
        syn1 = self.unit(t, "syn", "syn", "1" * 16, 40, lib=True, version="1.0.109")
        syn2 = self.unit(t, "syn", "syn", "2" * 16, 40, lib=True, version="2.0.119")
        syn3_old = self.unit(t, "syn", "syn", "3" * 16, 40, lib=True, version="3.0.2")
        syn3 = self.unit(t, "syn", "syn", "4" * 16, 0, lib=True, version="3.0.2")
        gr3 = self.unit(t, "getrandom", "getrandom", "5" * 16, 40, lib=True, version="0.3.4")
        gr4_old = self.unit(t, "getrandom", "getrandom", "6" * 16, 40, lib=True, version="0.4.3")
        gr4 = self.unit(t, "getrandom", "getrandom", "7" * 16, 1, lib=True, version="0.4.3")
        done = ci_local.prune_artifacts(self.root, self.REPOS, remove=True, now=self.now)
        self.assertEqual(done["targets"]["marshal/check"]["units"], 2, done)
        self.assertFalse(any(p.exists() for p in syn3_old + gr4_old))
        self.assertTrue(all(p.exists() for p in syn1 + syn2 + syn3 + gr3 + gr4),
                        "an old 2.x or 1.x is another crate's build, not superseded by a 3.x")

    def test_a_unit_whose_version_cant_be_read_is_left_alone_and_said(self):
        t = self.target()
        new = self.unit(t, "syn", "syn", "1" * 16, 0, lib=True, version="2.0.119")
        garbled = self.unit(t, "syn", "syn", "2" * 16, 40, lib=True, dep_info="\x00\x01 not dep-info")
        gitdep = self.unit(t, "autosocket", "autosocket", "3" * 16, 40, dep_info=(
            "x: /home/u/.cargo/git/checkouts/autosocket-0a1b2c3d/4e5f6a7/src/lib.rs\n"))
        self.unit(t, "autosocket", "autosocket", "4" * 16, 0, dep_info=(
            "x: /home/u/.cargo/git/checkouts/autosocket-0a1b2c3d/9e9e9e9/src/lib.rs\n"))
        run = t / "debug" / "build" / "syn-5555555555555555"        # a build script's run: no .d
        run.mkdir(parents=True)
        (run / "output").write_text("cargo:rustc-cfg=x\n")
        os.utime(run / "output", (self.now - 40 * 86400,) * 2)
        os.utime(run, (self.now - 40 * 86400,) * 2)
        done = ci_local.prune_artifacts(self.root, self.REPOS, remove=True, now=self.now)
        self.assertEqual(done["targets"]["marshal/check"], {"units": 0, "gb": 0.0, "unread": 3}, done)
        self.assertTrue(all(p.exists() for p in new + garbled + gitdep) and run.exists())
        self.assertIn("artifacts: marshal/check: nothing superseded; 3 left alone, version unread", self.logged)

    def test_a_target_a_run_holds_is_skipped_and_said(self):
        t = self.target()
        old = self.unit(t, "marshal_shim", "marshal-shim", "1" * 16, 10)
        self.unit(t, "marshal_shim", "marshal-shim", "3" * 16, 0)
        fd = ci_local.target_free(self.root, "marshal", "check")
        try:
            done = ci_local.prune_artifacts(self.root, self.REPOS, remove=True, now=self.now)
        finally:
            os.close(fd)
        self.assertEqual((done["held"], done["targets"]), (["marshal/check"], {}))
        self.assertTrue(all(p.exists() for p in old))
        self.assertIn("artifacts: kept, in use: marshal/check", self.logged[-1])

    def test_a_retired_repository_and_other_profiles(self):
        """A repository not in repos.toml is RAL-248's prune's to remove whole; a release/ or
        <triple>/debug/ profile is pruned like debug/."""
        gone = self.unit(self.target("muster", "check"), "muster", "muster", "1" * 16, 10)
        self.unit(self.target("muster", "check"), "muster", "muster", "2" * 16, 0)
        t = self.target()
        rel = self.unit(t, "marshal_daemon", "marshal-daemon", "1" * 16, 9, profile="release")
        self.unit(t, "marshal_daemon", "marshal-daemon", "2" * 16, 0, profile="release")
        wasm = self.unit(t, "marshal_ui", "marshal-ui", "1" * 16, 9, lib=True,
                         profile="wasm32-unknown-unknown/debug")
        self.unit(t, "marshal_ui", "marshal-ui", "2" * 16, 0, lib=True, profile="wasm32-unknown-unknown/debug")
        ci_local.prune_artifacts(self.root, self.REPOS, remove=True, now=self.now)
        self.assertTrue(all(p.exists() for p in gone))
        self.assertFalse(any(p.exists() for p in rel + wasm))

    def test_no_repositories_prunes_nothing(self):
        t = self.target()
        old = self.unit(t, "marshal_shim", "marshal-shim", "1" * 16, 10)
        self.unit(t, "marshal_shim", "marshal-shim", "3" * 16, 0)
        done = ci_local.prune_artifacts(self.root, {}, remove=True, now=self.now)
        self.assertEqual(done["targets"], {})
        self.assertTrue(all(p.exists() for p in old))
        self.assertIn("no repositories configured", self.logged[-1])

    def test_the_names_cargo_gives_a_unit(self):
        u = ci_local._unit_of
        self.assertEqual(u("deps", "libadler2-0123456789abcdef.rlib"), ("adler2", "0123456789abcdef"))
        self.assertEqual(u("deps", "marshal_shim-0123456789abcdef"), ("marshal_shim", "0123456789abcdef"))
        self.assertEqual(u(".fingerprint", "marshal-shim-0123456789abcdef"), ("marshal_shim", "0123456789abcdef"))
        self.assertEqual(u("deps", "libc-0123456789abcdef.d"), ("libc", "0123456789abcdef"),
                         "a .d keeps its name: only a library's own files carry the lib prefix")
        self.assertEqual(u("deps", "liblibc-0123456789abcdef.rlib"), ("libc", "0123456789abcdef"))
        self.assertIsNone(u("deps", "marshal-shim"))
        self.assertIsNone(u("incremental", "marshal_shim-1ab2cd3ef4gh5"))


class QueueTests(unittest.TestCase):
    """RAL-247: the target directories' queue: main first, first-come, a dropped head leaves."""

    def setUp(self):
        self.logged = []
        self.old = (ci_local.log, ci_local.TARGETS)
        ci_local.log = lambda *parts: self.logged.append(" ".join(map(str, parts)))
        ci_local.TARGETS = ci_local.TargetQueue()

    def tearDown(self):
        ci_local.log, ci_local.TARGETS = self.old

    def _waiters(self, specs, holder):
        """Starts a waiter for each (label, ref, order, drop) while `holder` holds the directory;
        gives the order they got their turn in."""
        got, threads = [], []

        def wait(label, ref, order, drop):
            try:
                with ci_local.TARGETS.turn("marshal", "check", ref, drop, None, order):
                    got.append(label)
            except ci_local.Superseded:
                got.append(f"{label} dropped")
        for spec in specs:
            t = threading.Thread(target=wait, args=spec)
            t.start()
            threads.append(t)
        deadline = time.time() + 5
        while ci_local.TARGETS.depth() < len(specs) and time.time() < deadline:
            time.sleep(0.01)
        return got, threads

    def test_main_first_then_first_come(self):
        holder = ci_local.TARGETS.turn("marshal", "check")
        holder.__enter__()
        got, threads = self._waiters([("pr-late", "pull/9", 3, None),
                                      ("pr-early", "pull/8", 1, None),
                                      ("main", "main", 5, None)], holder)
        holder.__exit__(None, None, None)
        for t in threads:
            t.join(10)
        self.assertEqual(got, ["main", "pr-early", "pr-late"])
        # Another job, or another repository, has its own directory and isn't held up.
        with ci_local.TARGETS.turn("marshal", "conformance"), ci_local.TARGETS.turn("rally", "check"):
            pass

    def _files(self, lanes="", first=""):
        """The two files an operator sets, as scratch ones, and memory and play as `self.fits` says."""
        tmp = tempfile.TemporaryDirectory(dir=_SCRATCH)
        self.addCleanup(tmp.cleanup)
        self.lanes, self.first, self.fits = Path(tmp.name) / "lanes", Path(tmp.name) / "first", True
        self.lanes.write_text(lanes)
        self.first.write_text(first)
        for name, value in (("LANES_FILE", self.lanes), ("FIRST_FILE", self.first),
                            ("another_fits", lambda mem: self.fits)):
            patch = mock.patch.object(ci_local, name, value)
            patch.start()
            self.addCleanup(patch.stop)

    def test_the_order_file_goes_before_main_and_can_change_while_they_wait(self):
        self._files(first="rally 8\nmarshal 9 # wanted\nnonsense\nmarshal 7\n")
        holder = ci_local.TARGETS.turn("marshal", "check")
        holder.__enter__()
        got, threads = self._waiters([("pr-8", "pull/8", 1, None), ("pr-7", "pull/7", 2, None),
                                      ("pr-9", "pull/9", 3, None), ("pr-6", "pull/6", 4, None),
                                      ("main", "main", 5, None)], holder)
        self.first.write_text("marshal 9\nmarshal 6\n")
        holder.__exit__(None, None, None)
        for t in threads:
            t.join(10)
        self.assertEqual(got, ["pr-9", "pr-6", "main", "pr-8", "pr-7"])

    def test_a_job_with_two_lanes_has_two_runs_at_once_in_two_directories(self):
        self._files(lanes="# side by side\nmarshal/check 2\n")
        turn = lambda job="check": ci_local.TARGETS.turn("marshal", job)
        one, two = turn(), turn()
        one.__enter__(), two.__enter__()
        self.assertEqual((one.lane, two.lane), (1, 2))
        env = lambda lane: ci_local.job_env("marshal", ci_local.Job("check", run="x"), Path("/t"), {},
                                            lane=lane)["CARGO_TARGET_DIR"]
        self.assertEqual([env(1), env(2)],
                         [str(ci_local.ROOT / "target/marshal" / d) for d in ("check", "check+2")])
        got, threads = self._waiters([("third", "pull/3", 1, None)], one)
        time.sleep(0.05)
        self.assertEqual(got, [], "two lanes, not three")
        one.__exit__(None, None, None)
        threads[0].join(10)
        self.assertEqual(got, ["third"])
        two.__exit__(None, None, None)
        with turn("conformance") as a:
            self.assertEqual(a.lane, 1)
            self.assertEqual(ci_local.lane_count("marshal", "conformance"), 1, "only the job named")

    def test_a_second_run_waits_until_it_fits_and_the_first_never_does(self):
        self._files(lanes="marshal/check 2\n")
        self.fits = False
        one = ci_local.TARGETS.turn("marshal", "check")
        one.__enter__()     # alone, it's the slot's own memory floor that decides
        got, threads = self._waiters([("second", "pull/3", 1, None)], one)
        time.sleep(1.2)
        self.assertEqual(got, [])
        self.fits = True
        threads[0].join(10)
        self.assertEqual(got, ["second"], "while the first still runs")
        one.__exit__(None, None, None)

    def test_a_dropped_head_leaves_the_queue_and_depth_is_said_per_change(self):
        holder = ci_local.TARGETS.turn("marshal", "check")
        holder.__enter__()
        drop = ci_local.Drop()
        got, threads = self._waiters([("old", "pull/7", 1, drop), ("new", "pull/7", 2, None)], holder)
        self.assertTrue(drop.drop("superseded by bbbbbbbbbbbb"))
        self.assertFalse(drop.drop("again"))           # once
        threads[0].join(5)
        self.assertEqual(got, ["old dropped"])
        holder.__exit__(None, None, None)
        threads[1].join(5)
        self.assertEqual(got, ["old dropped", "new"])
        depths = [line for line in self.logged if line.startswith("queue:")]
        self.assertEqual([d.split(" job")[0] for d in depths],
                         ["queue: 1", "queue: 2", "queue: 1", "queue: 0"])


class DroppedHeadTests(unittest.TestCase):
    """RAL-247: a head dropped before its turn runs nothing and leaves no status pending."""

    def test_a_dropped_head_closes_every_status_it_opened(self):
        with tempfile.TemporaryDirectory() as d:
            d = Path(d)
            repo = d / "src"
            repo.mkdir()
            write(repo, ".ci/local.toml", """
                workflows = ["ci.yml"]
                [jobs.check]
                run = "touch ran"
                mem = "256M"
                [jobs.all]
                needs = ["check"]
            """)
            write(repo, ".github/workflows/ci.yml", """
                on: workflow_dispatch
                jobs:
                  check: {}
                  all: {}
            """)
            g = ["git", "-C", str(repo), "-c", "user.name=t", "-c", "user.email=t@t"]
            subprocess.run(g[:3] + ["init", "-q", "-b", "main"], check=True)
            subprocess.run(g + ["add", "."], check=True)
            subprocess.run(g + ["commit", "-qm", "x"], check=True)
            sha = subprocess.run(g + ["rev-parse", "HEAD"], capture_output=True, text=True).stdout.strip()
            old = (ci_local.ROOT, ci_local.mirror, ci_local.fetch, ci_local.TARGETS, ci_local.log)
            ci_local.ROOT = d / "ci"
            ci_local.mirror = lambda name, full: repo
            ci_local.fetch = lambda path, sha: None
            ci_local.TARGETS = ci_local.TargetQueue()
            ci_local.log = lambda *parts: None
            posted = []

            class Recorder:
                def post_status(self, full, sha, context, state, description):
                    posted.append((context, state, description))
            # Another run holds the directory, and the head is dropped while it waits.
            holder = ci_local.TARGETS.turn("demo", "check")
            holder.__enter__()
            drop = ci_local.Drop()
            drop.drop("superseded by ffffffffffff")
            try:
                ok = ci_local.run_commit("demo", "x/demo", sha, Recorder(), threading.Event(),
                                         ref="pull/7", drop=drop)
            finally:
                holder.__exit__(None, None, None)
                (ci_local.ROOT, ci_local.mirror, ci_local.fetch, ci_local.TARGETS,
                 ci_local.log) = old
            self.assertFalse(ok)
            final = {c: (st, desc) for c, st, desc in posted}
            self.assertEqual(final["local/check"], ("error", "not run: superseded by ffffffffffff"))
            self.assertEqual(final["local/all"], ("error", "not run: superseded by ffffffffffff"))
            self.assertNotIn("pending", [st for st, _ in final.values()])
            self.assertFalse(list((d / "ci").rglob("ran")))


class StopRunningTests(unittest.TestCase):
    """RAL-288: a running job is stopped when its head is dropped, and only then."""

    def setUp(self):
        self.stopped, self.logged = [], []
        for attr, value in (("log", lambda *p: self.logged.append(" ".join(map(str, p)))),):
            self.addCleanup(setattr, ci_local, attr, getattr(ci_local, attr))
            setattr(ci_local, attr, value)
        self.addCleanup(setattr, ci_local, "stop_scope", ci_local.stop_scope)

    def run_it(self, script, drop, stops=True):
        proc = subprocess.Popen(["sh", "-c", script])
        self.addCleanup(lambda: (proc.poll() is None and proc.kill(), proc.wait()))

        def stop_scope(unit):
            self.stopped.append(unit)
            if stops:
                proc.terminate()
            return stops
        ci_local.stop_scope = stop_scope
        return ci_local.wait_or_stop(proc, "u.scope", drop, every=0.05)

    def test_a_run_nobody_drops_keeps_its_exit_code(self):
        self.assertEqual(self.run_it("sleep 0.2; exit 3", ci_local.Drop()), 3)
        self.assertEqual(self.run_it("exit 0", None), 0)
        self.assertEqual(self.stopped, [])

    def test_a_dropped_head_s_run_is_stopped_once_and_says_why(self):
        drop = ci_local.Drop()
        threading.Timer(0.2, drop.drop, ["superseded by ffffffffffff"]).start()
        with self.assertRaises(ci_local.Stopped) as e:
            self.run_it("exec sleep 30", drop)
        self.assertEqual(str(e.exception), "superseded by ffffffffffff")
        self.assertEqual(self.stopped, ["u.scope"])

    def test_one_that_cant_be_stopped_is_waited_for(self):
        drop = ci_local.Drop()
        drop.drop("superseded by ffffffffffff")
        self.assertEqual(self.run_it("sleep 0.4; exit 0", drop, stops=False), 0)
        self.assertEqual(len(self.stopped), 1)
        self.assertIn("couldn't be stopped", self.logged[0])

    def test_a_run_that_passed_as_it_was_stopped_keeps_its_pass(self):
        drop = ci_local.Drop()
        drop.drop("superseded by ffffffffffff")
        self.assertEqual(self.run_it("trap 'exit 0' TERM; while :; do sleep 0.05; done", drop), 0)


    def test_a_drop_that_spares_what_runs_lets_it_finish(self):
        drop = ci_local.Drop(spares_running=True)
        drop.drop("superseded by ffffffffffff")
        self.assertEqual(self.run_it("sleep 0.3; exit 3", drop), 3)
        self.assertEqual(self.stopped, [])


class ReleaseHeadTests(unittest.TestCase):
    """RAL-376: which commits on main count as a release."""

    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.repo = Path(tmp.name)
        for attr in ("mirror", "fetch", "_releases"):
            self.addCleanup(setattr, ci_local, attr, getattr(ci_local, attr))
        ci_local.mirror = lambda name, full: self.repo
        ci_local.fetch = lambda path, sha: None
        ci_local._releases = {}
        self.git("init", "--quiet", "--initial-branch=main")
        self.first = self.commit('[package]\nname = "x"\nversion = "0.2.0"\n')

    def git(self, *args):
        return subprocess.run(["git", "-c", "user.name=t", "-c", "user.email=t@example.invalid", *args],
                              cwd=self.repo, check=True, capture_output=True, text=True).stdout.strip()

    def commit(self, cargo_toml=None):
        if cargo_toml is not None:
            (self.repo / "Cargo.toml").write_text(cargo_toml)
            self.git("add", "Cargo.toml")
        self.git("commit", "--quiet", "--allow-empty", "-m", "c")
        return self.git("rev-parse", "HEAD")

    def test_a_commit_that_changes_nothing_of_the_version_is_no_release(self):
        self.assertFalse(ci_local.is_release("x", "o/x", self.commit()))

    def test_a_version_change_is_a_release(self):
        bump = self.commit('[package]\nname = "x"\nversion = "0.2.1"\n')
        self.assertTrue(ci_local.is_release("x", "o/x", bump))
        self.assertFalse(ci_local.is_release("x", "o/x", self.commit()))     # the commit after it isn't

    def test_a_dependency_s_version_is_not_the_package_s(self):
        dep = self.commit('[package]\nname = "x"\nversion = "0.2.0"\n[dependencies]\ny = { version = "2" }\n')
        self.assertFalse(ci_local.is_release("x", "o/x", dep))

    def test_a_tagged_commit_is_a_release(self):
        sha = self.commit()
        self.git("tag", "v9")
        self.assertTrue(ci_local.is_release("x", "o/x", sha))

    def test_a_doubt_counts_as_a_release_and_is_asked_again(self):
        sha = self.commit()

        def fails(path, sha):
            raise subprocess.CalledProcessError(128, "git fetch")
        ci_local.fetch = fails
        self.assertTrue(ci_local.is_release("x", "o/x", sha))
        ci_local.fetch = lambda path, sha: None
        self.assertFalse(ci_local.is_release("x", "o/x", sha))


class FivePushesTests(unittest.TestCase):
    """RAL-247's done-when: five rapid pushes to one pull request run one check, main's first; and
    RAL-361's: merges in a row leave main's running check and its newest head's, none between."""

    def test_merges_in_a_row_check_the_running_head_and_the_newest(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        for attr in ("log", "TARGETS", "run_commit"):
            self.addCleanup(setattr, ci_local, attr, getattr(ci_local, attr))
        logged = []
        ci_local.log = lambda *parts: logged.append(" ".join(map(str, parts)))
        ci_local.TARGETS = ci_local.TargetQueue()
        ran, dropped = [], []
        first_runs, first_ends = threading.Event(), threading.Event()
        heads = ["a" * 40, "b" * 40, "c" * 40, "d" * 40]

        def run_commit(name, full, sha, gh, stop=None, only=None, ref="main", drop=None, order=None,
                       track=None):
            try:
                with ci_local.TARGETS.turn(name, "check", ref, drop, stop, order):
                    if sha == heads[0]:
                        first_runs.set()
                        first_ends.wait(10)
                    # What the real one does while a job runs: a drop stops it unless it's spared.
                    if drop.is_set() and not drop.spares_running:
                        raise ci_local.Stopped(drop.reason)
                    ran.append(sha)
            except ci_local.Superseded:
                dropped.append(sha)
                return False
            return True
        ci_local.run_commit = run_commit

        class Gh:
            polls = 0

            def backoff_seconds(self):
                return 0.0

            def heads(self, full):
                at = [{"sha": heads[min(Gh.polls, len(heads) - 1)], "ref": "main", "fork": False}]
                # A pull request waits as well, found once main's first check is running.
                return at + [{"sha": "e" * 40, "ref": "pull/7", "fork": False}] * (Gh.polls > 0)

        def sleep(_):
            first_runs.wait(10)         # the first merge's check is running before the next lands
            Gh.polls += 1
            if Gh.polls == len(heads):
                first_ends.set()
                deadline = time.time() + 10
                while len(ran) + len(dropped) < len(heads) + 1 and time.time() < deadline:
                    time.sleep(0.05)
        state = ci_local.State(Path(tmp.name) / "s.json")
        alarm = ci_local.TokenAlarm(Path(tmp.name) / "alarm.json", inbox=lambda *a: {"recorded": 1})
        releases = getattr(self, "releases", set())
        ci_local.serve({"marshal": "Castor-o7/marshal"}, Gh(), state, alarm=alarm, sleep=sleep,
                       polls=len(heads) + 1, release=lambda name, full, sha: sha in releases)
        results = {k.split("@")[1]: v["result"] for k, v in state.data["done"].items()}
        if releases:
            return ran, dropped, results, logged
        # The one running finishes, those between never start, and the pull request's isn't touched.
        self.assertEqual(ran, [heads[0], heads[3], "e" * 40], logged)
        self.assertEqual(sorted(dropped), heads[1:3])
        self.assertEqual(results[heads[0]], "passed")
        self.assertEqual(results[heads[1]], f"dropped: superseded by {heads[2][:12]}")

    def test_a_release_between_merges_keeps_its_check(self):
        """RAL-376: 0.2.0's commit was passed over a minute after it merged. A release's head waits
        its turn and runs, though main has moved on twice; the plain merge beside it is still dropped."""
        self.releases = {"b" * 40}
        ran, dropped, results, logged = self.test_merges_in_a_row_check_the_running_head_and_the_newest()
        self.assertEqual(ran, ["a" * 40, "b" * 40, "d" * 40, "e" * 40], logged)
        self.assertEqual(dropped, ["c" * 40])
        self.assertEqual(results["b" * 40], "passed")
        said = [line for line in logged if "kept though main moved on: a release" in line]
        self.assertEqual(len(said), 1, logged)

    def test_five_rapid_pushes_run_one_check(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        old = (ci_local.log, ci_local.TARGETS, ci_local.run_commit)
        self.addCleanup(lambda: setattr(ci_local, "log", old[0]))
        self.addCleanup(lambda: setattr(ci_local, "TARGETS", old[1]))
        self.addCleanup(lambda: setattr(ci_local, "run_commit", old[2]))
        logged = []
        ci_local.log = lambda *parts: logged.append(" ".join(map(str, parts)))
        ci_local.TARGETS = ci_local.TargetQueue()
        ran, dropped = [], []

        def run_commit(name, full, sha, gh, stop=None, only=None, ref="main", drop=None, order=None,
                       track=None):
            # The real run_commit's queueing: one job, `check`, waiting its turn.
            try:
                with ci_local.TARGETS.turn(name, "check", ref, drop, stop, order):
                    ran.append(sha)
            except ci_local.Superseded:
                dropped.append(sha)
                return False
            return True
        ci_local.run_commit = run_commit

        heads = ["b" * 40, "c" * 40, "d" * 40, "e" * 40, "f" * 40]

        class Gh:
            polls = 0

            def backoff_seconds(self):
                return 0.0

            def heads(self, full):
                at = heads[min(Gh.polls, len(heads) - 1)]
                return [{"sha": "a" * 40, "ref": "main", "fork": False},
                        {"sha": at, "ref": "pull/7", "fork": False}]

        # An earlier run holds marshal's check directory through all five pushes.
        holder = ci_local.TARGETS.turn("marshal", "check")
        holder.__enter__()

        def sleep(_):
            Gh.polls += 1
            if Gh.polls == len(heads):
                # The earlier run ends; let the queue run before the test's last poll stops serve.
                holder.__exit__(None, None, None)
                deadline = time.time() + 10
                while len(ran) + len(dropped) < len(heads) + 1 and time.time() < deadline:
                    time.sleep(0.05)
        alarm = ci_local.TokenAlarm(Path(tmp.name) / "alarm.json", inbox=lambda *a: {"recorded": 1})
        ci_local.serve({"marshal": "Castor-o7/marshal"}, Gh(), ci_local.State(Path(tmp.name) / "s.json"),
                       alarm=alarm, sleep=sleep, polls=len(heads) + 1)
        self.assertEqual(ran, ["a" * 40, "f" * 40], logged)    # main first, then the newest head
        self.assertEqual(sorted(dropped), heads[:4])
        self.assertEqual(len([l for l in logged if "dropped, superseded by" in l]), 4)


@unittest.skipUnless(os.environ.get("CI_LOCAL_SYSTEMD_TEST") == "1",
                     "set CI_LOCAL_SYSTEMD_TEST=1 to run a real job in a user scope")
class EndToEndTests(unittest.TestCase):
    """A real repository, a real scope: a passing job, a failing one and a timed-out one."""

    def test_run_commit_against_a_local_repository(self):
        with tempfile.TemporaryDirectory(dir=_SCRATCH) as d:
            d = Path(d)
            repo = d / "src"
            repo.mkdir()
            write(repo, ".ci/local.toml", """
                workflows = ["ci.yml"]
                [jobs.good]
                run = "X=fine; test -f README && echo ${X}"
                mem = "256M"
                cpu = "50%"
                [jobs.bad]
                run = "echo broken >&2; exit 3"
                mem = "256M"
                [jobs.slow]
                run = "sleep 600"
                mem = "256M"
                timeout_min = 0.05
                [jobs.mac]
                manual = "needs macOS"
                [jobs.all-good]
                needs = ["good"]
                [jobs.all]
                needs = ["good", "bad"]
            """)
            write(repo, ".github/workflows/ci.yml", """
                on: workflow_dispatch
                jobs:
                  good: {}
                  bad: {}
                  slow: {}
                  mac: {}
                  all-good: {}
                  all: {}
            """)
            write(repo, "README", "x")
            g = ["git", "-C", str(repo)]
            subprocess.run(g + ["init", "-q", "-b", "main"], check=True)
            subprocess.run(g + ["-c", "user.name=t", "-c", "user.email=t@t", "add", "."], check=True)
            subprocess.run(g + ["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "x"], check=True)
            sha = subprocess.run(g + ["rev-parse", "HEAD"], capture_output=True, text=True).stdout.strip()

            old_root, old_mirror, old_fetch = ci_local.ROOT, ci_local.mirror, ci_local.fetch
            ci_local.ROOT = d / "ci"
            ci_local.mirror = lambda name, full: repo
            ci_local.fetch = lambda path, sha: None
            posted = []

            class Recorder:
                def post_status(self, full, sha, context, state, description):
                    posted.append((context, state))
            try:
                ok = ci_local.run_commit("demo", "x/demo", sha, Recorder(), threading.Event())
            finally:
                ci_local.ROOT, ci_local.mirror, ci_local.fetch = old_root, old_mirror, old_fetch
            self.assertFalse(ok)
            final = {c: s for c, s in posted}
            self.assertEqual(final["local/ci-config"], "success")
            self.assertEqual(final["local/good"], "success")
            self.assertEqual(final["local/bad"], "failure")
            self.assertEqual(final["local/slow"], "failure")
            self.assertNotIn("local/mac", final)
            self.assertEqual(final["local/all-good"], "success")
            self.assertEqual(final["local/all"], "failure")
            # every status was pending before its final answer
            self.assertEqual(posted.index(("local/all", "pending")) < posted.index(("local/all", "failure")), True)
            logs = d / "ci" / "demo" / sha
            self.assertIn("fine", (logs / "good.log").read_text())
            self.assertIn("broken", (logs / "bad.log").read_text())
            self.assertIn("# exit 124", (logs / "slow.log").read_text())

    def test_a_dropped_run_s_scope_is_stopped_whole_and_a_neighbour_s_isnt(self):
        """RAL-288, with real scopes: the job's child goes too, though it ignores the signal, and
        another run's scope lives on."""
        with tempfile.TemporaryDirectory(dir=_SCRATCH) as d:
            d = Path(d)
            old = ci_local.STOP_GRACE_SECS
            ci_local.STOP_GRACE_SECS = 1
            self.addCleanup(setattr, ci_local, "STOP_GRACE_SECS", old)

            def start(tag):
                unit = ci_local.run_unit("demo", "a" * 40, tag)
                script = f"(trap '' TERM; echo $BASHPID > {d}/{tag}; while :; do sleep 0.1; done) & wait"
                job = ci_local.Job(name=tag, run=script, mem="256M")
                proc = subprocess.Popen(ci_local.job_command(job, False, unit))
                self.addCleanup(lambda: (ci_local.stop_scope(unit), proc.wait()))
                deadline = time.time() + 10
                while not ((d / tag).exists() and (d / tag).read_text().strip()) and time.time() < deadline:
                    time.sleep(0.05)
                return unit, proc, int((d / tag).read_text())
            unit, proc, child = start("dropped")
            _, neighbour, other = start("kept")
            drop = ci_local.Drop()
            drop.drop("superseded by ffffffffffff")
            with self.assertRaises(ci_local.Stopped):
                ci_local.wait_or_stop(proc, unit, drop, every=0.05)
            self.assertFalse(Path(f"/proc/{child}").exists())
            self.assertTrue(Path(f"/proc/{other}").exists())
            self.assertIsNone(neighbour.poll())


class HeartbeatTests(unittest.TestCase):
    """RAL-259: each poll ends with a heartbeat saying when the next is due and what's queued."""

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.beat = Path(self.tmp.name) / "heartbeat.json"
        old = ci_local.run_commit
        self.addCleanup(setattr, ci_local, "run_commit", old)
        old_log = ci_local.log
        ci_local.log = lambda *parts: None
        self.addCleanup(setattr, ci_local, "log", old_log)

    def test_a_starving_check_is_named_though_its_head_s_short_job_ran(self):
        # 12-21: marshal main's one-second dependency-audit ran at once while its check waited from
        # 10:53 to past 11:16. The queue is per job, so the heartbeat names the check.
        key = "rally@" + "b" * 40
        go, listed, done = threading.Event(), threading.Event(), threading.Event()

        def run_commit(name, full, sha, gh, stop=None, only=None, ref="main", drop=None,
                       order=None, track=None):
            go.wait(10)          # fetched: its jobs are listed and queued
            track("dependency-audit", "queued")
            track("check", "queued")
            track("dependency-audit", "started")
            track("dependency-audit", "ended")
            listed.set()
            done.wait(10)        # check still waits its turn
            track("check", "started")
            track("check", "ended")
            return True
        ci_local.run_commit = run_commit
        beats = []
        now = [1000.0]

        class Gh:
            def backoff_seconds(self):
                return 0.0

            def heads(self, full):
                return [{"sha": "b" * 40, "ref": "pull/7", "fork": False}]

        def sleep(pause):
            beats.append(json.loads(self.beat.read_text()))
            if len(beats) == 1:
                go.set()
                listed.wait(10)
            now[0] += pause
        state = ci_local.State(Path(self.tmp.name) / "s.json")
        alarm = ci_local.TokenAlarm(Path(self.tmp.name) / "alarm.json", inbox=lambda *a: {})
        t = threading.Thread(target=ci_local.serve, args=({"rally": "x/rally"}, Gh(), state),
                             kwargs=dict(alarm=alarm, sleep=sleep, polls=3, heartbeat=self.beat,
                                         clock=lambda: now[0]))
        t.start()
        # serve waits for its jobs on the way out: let the run finish once the polls are done.
        while t.is_alive() and len(beats) < 2:
            time.sleep(0.01)
        done.set()
        t.join(10)
        self.assertFalse(t.is_alive())
        first, second = beats[0], beats[1]
        self.assertEqual(first["at"], 1000)
        self.assertEqual(first["next_poll_at"], 1060)
        self.assertEqual(first["heads"], 1)
        # Found, its jobs not listed yet: the head itself is what's queued.
        self.assertEqual(first["queued"], 1)
        self.assertEqual(first["oldest_queued"],
                         {"head": key, "job": None, "ref": "pull/7", "since": 1000})
        # Its short job ran and ended; its check hasn't started, and is named, since the head was
        # found.
        self.assertEqual(second["queued"], 1)
        self.assertEqual(second["heads"], 1)
        self.assertEqual(second["oldest_queued"],
                         {"head": key, "job": "check", "ref": "pull/7", "since": 1000})
        self.assertEqual(second["next_poll_at"], second["at"] + 60)
        # Its short job's start and end move its own line only.
        self.assertEqual(second["running"], [])
        self.assertEqual(second["stalled"], {"head": key, "job": "check", "ref": "pull/7",
                                             "since": 1000, "waiting": 1})

    def test_a_line_stands_still_only_when_nothing_in_it_runs_or_ends(self):
        # RAL-300. Lines are (repository, job); times are seconds.
        old, new, m = ("rally@" + "a" * 40, "check"), ("rally@" + "b" * 40, "check"), "marshal@" + "c" * 40
        queued = {new: ("pull/8", 500.0), old: ("pull/7", 100.0)}
        run = {("rally@" + "d" * 40, "check"): ("pull/6", 900.0, 2400)}
        self.assertIsNone(ci_local.stalled_line({}, {}, {}))
        self.assertIsNone(ci_local.stalled_line(queued, run, {}))              # it moves
        self.assertEqual(ci_local.stalled_line(queued, {}, {("rally", "check"): 1200.0}),
                         {"head": old[0], "job": "check", "ref": "pull/7", "since": 1200, "waiting": 2})
        # A line idle for long, then given a job, is still only since that job was found.
        self.assertEqual(ci_local.stalled_line(queued, {}, {("rally", "check"): 5.0})["since"], 100)
        # Another line running, of the same repository or another, doesn't hide it (12-21).
        other = {(old[0], "dependency-audit"): ("pull/7", 900.0, 600), (m, "check"): ("main", 900.0, 2400)}
        self.assertEqual(ci_local.stalled_line(queued, other, {("marshal", "check"): 900.0})["since"], 100)
        self.assertEqual(ci_local.stalled_line({(m, ci_local.QUEUED_HEAD): ("main", 50.0)}, run, {}),
                         {"head": m, "job": None, "ref": "main", "since": 50, "waiting": 1})

    def test_run_commit_tracks_each_job_queued_started_and_ended(self):
        cfg = ci_local.RepoConfig(workflows=[], jobs={
            "dependency-audit": ci_local.Job("dependency-audit", run="true"),
            "check": ci_local.Job("check", run="true"),
            "all": ci_local.Job("all", needs=["dependency-audit", "check"]),
        })
        saved = {n: getattr(ci_local, n) for n in
                 ("mirror", "fetch", "predates_local_ci", "read_config_at", "drift_at", "run_job")}
        self.addCleanup(lambda: [setattr(ci_local, n, f) for n, f in saved.items()])
        ci_local.mirror = lambda name, full: Path(self.tmp.name)
        ci_local.fetch = lambda path, sha: None
        ci_local.predates_local_ci = lambda src, sha: False
        ci_local.read_config_at = lambda src, sha: cfg
        ci_local.drift_at = lambda src, sha, public=None: []

        def run_job(name, sha, job, src, stop, ref="main", drop=None, order=None, started=None):
            if job.name == "check":
                raise ci_local.Superseded("superseded by " + "c" * 12)   # never started
            started()
            return True, "passed"
        ci_local.run_job = run_job
        tracked = []
        ci_local.run_commit("rally", "x/rally", "b" * 40, None, threading.Event(),
                            track=lambda job, event, *_: tracked.append((job, event)))
        by_job = {}
        for job, event in tracked:
            by_job.setdefault(job, []).append(event)
        self.assertEqual(by_job, {"dependency-audit": ["queued", "started", "ended"],
                                  "check": ["queued", "ended"]})

    def test_the_heartbeat_says_what_runs_and_when_its_line_last_moved(self):
        a, b = "a" * 40, "b" * 40
        step, now, beats = [threading.Event() for _ in range(3)], [1000.0], []
        ready = [threading.Event() for _ in range(3)]

        def run_commit(name, full, sha, gh, stop=None, only=None, ref="main", drop=None,
                       order=None, track=None):
            track("check", "queued")
            if sha == b:
                ready[0].set()
                step[2].wait(10)
                track("check", "ended")         # dropped while it waited: moves nothing
                return False
            ready[0].wait(10)
            track("check", "started", 2400)
            ready[1].set()
            step[1].wait(10)
            track("check", "ended")
            ready[2].set()
            return True
        ci_local.run_commit = run_commit

        class Gh:
            def backoff_seconds(self):
                return 0.0

            def heads(self, full):
                return [{"sha": a, "ref": "main", "fork": False}, {"sha": b, "ref": "pull/7", "fork": False}]

        def sleep(pause):
            beats.append(json.loads(self.beat.read_text()))
            if len(beats) == 1:
                ready[1].wait(10)
            if len(beats) == 2:
                step[1].set()
                ready[2].wait(10)
            if len(beats) == 3:
                step[2].set()
            now[0] += pause
        state = ci_local.State(Path(self.tmp.name) / "s.json")
        alarm = ci_local.TokenAlarm(Path(self.tmp.name) / "alarm.json", inbox=lambda *x: {})
        ci_local.serve({"rally": "x/rally"}, Gh(), state, alarm=alarm, sleep=sleep, polls=4,
                       heartbeat=self.beat, clock=lambda: now[0])
        running, ended = beats[1], beats[2]
        self.assertEqual(running["running"], [{"head": "rally@" + a, "job": "check", "ref": "main",
                                               "since": 1000, "limit": 2400}])
        self.assertIsNone(running["stalled"])            # one waits, but its line moves
        self.assertEqual(ended["running"], [])
        self.assertEqual(ended["stalled"], {"head": "rally@" + b, "job": "check", "ref": "pull/7",
                                            "since": 1060, "waiting": 1})

    def test_a_backoff_says_when_the_next_poll_is_due(self):
        class Gh:
            remaining = 12

            def backoff_seconds(self):
                return 1800.0

            def heads(self, full):
                return []
        beats = []
        state = ci_local.State(Path(self.tmp.name) / "s.json")
        alarm = ci_local.TokenAlarm(Path(self.tmp.name) / "alarm.json", inbox=lambda *a: {})
        ci_local.serve({"rally": "x/rally"}, Gh(), state, alarm=alarm, polls=1,
                       sleep=lambda _: beats.append(json.loads(self.beat.read_text())),
                       heartbeat=self.beat, clock=lambda: 5000.0)
        # Written before the long sleep, so the watchdog doesn't count the backoff as a stall.
        self.assertEqual(beats[0]["next_poll_at"], 5000 + 1800)


if __name__ == "__main__":
    unittest.main()
