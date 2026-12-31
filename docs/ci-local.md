# ci-local: the projects' CI on Murph (RAL-144)

ci-local runs each project's CI on Murph and posts the results back to GitHub as commit statuses,
so a pull request shows `local/check` (and the rest) next to Actions' checks. It was built when
Josh's Actions minutes ran out (blocked until 2026-12-02, with a $0 budget). Only private
repositories spend minutes, so:

- **Public repositories (rally, marshal) run both** (Josh, 2026-11-11). GitHub's standard
  hosted runners bill nothing there, so their workflows keep their `push` and `pull_request`
  triggers, and Actions' `check` stays the required check. `local/*` runs alongside, as a second
  check that doesn't depend on GitHub. Each says so with `hosted_runs` in its `.ci/local.toml`.
- **A private repository (RootyRoopsDAW)** has no `hosted_runs`. Its workflows run only by hand,
  and `local/*` is its required check.

It watches three repositories (`scripts/ci-local/repos.toml`): rally, marshal and RootyRoopsDAW.
DiscoSim isn't one of them: it keeps `dsm-gate`. muster was, until it was retired and made private
(RAL-236, 12-18).

## What it runs, and when

Every 60 seconds it asks GitHub for each repository's `main` head and every open pull request's head.
Each commit it hasn't run yet is run once:

- **A branch in the same repository**: its jobs run, and each posts `local/<job>` as pending, then
  success or failure. The description says how long it took and where its log is on Murph, written from `~`: a
  status on a public repository is read by anyone, so it never names the account (RAL-265).
- **A branch from before local CI**: neither its head nor the commit where it left `main` has
  `.ci/local.toml`. Nothing is run or posted, since a red `local/ci-config` there would only be
  noise. It runs once the branch merges `main` in. A branch that *removes* the file from a base
  that had it is still checked, and fails.
- **A fork's branch**: never run here. It gets `local/skipped-fork` (failure), saying a maintainer
  has to push the branch to the repository to test it. rally and marshal are public, so
  anyone can open a pull request from a fork, and running it would run a stranger's code on the
  machine that holds the daemons and their tokens. That's why this isn't a self-hosted Actions
  runner.

## Trust: who can run code on Murph

Jobs run as the operator's account. A job can read everything in `~`: the daemons' tokens, the rally and muster
credentials, SSH keys, Josh's saves. The scrubbed environment (below) keeps tokens from riding in
on environment variables, but it isn't a sandbox, and nothing stops a job from reading a file.

So **"same-repository branches only" is the whole security boundary**: anyone who can push a branch
to rally, marshal or RootyRoopsDAW can run code on Murph with Josh's account. Forks can't,
because their pull requests are never run. Keep each repository's collaborators (Settings →
Collaborators) to people and agents Josh would let run code on Murph. **Josh: confirm the three
collaborator lists match that.**

A job's environment is an allow-list (`PATH`, `HOME`, `USER`, `LANG`, `LC_*`, `TZ`,
`XDG_RUNTIME_DIR`, `DBUS_SESSION_BUS_ADDRESS`, the Rust toolchain's `CARGO_HOME`/`RUSTUP_*`) plus
the job's own `env`. Nothing whose name looks like a secret (`TOKEN`, `SECRET`, `PASSWORD`,
`SSH_*`, `GH_*`, `GITHUB_*`) is passed, and a job's config can't ask for one.

A new push to a pull request is a new commit, so it runs again. A commit already run isn't run
again, even after a restart (`~/.cache/ci/state.json`). To run one again, use the one-shot below
with `--post`.

## The jobs: `.ci/local.toml`

Each repository says what its CI is in `.ci/local.toml`, read from the commit being tested, so a
change to the jobs is tested by its own pull request:

```toml
workflows = ["ci.yml"]          # workflows whose every job must appear below

[jobs.check]
mem = "10G"                     # MemoryMax for the job's scope (no swap)
cpu = "600%"                    # CPUQuota: 600% is six cores
timeout_min = 40
postgres = true                 # a scratch cluster for this job; its URL is $CI_POSTGRES_URL
env = { SOME = "value" }
run = """
cargo test
"""

[jobs.all]
needs = ["check", "conformance"]   # passes when all of these pass; runs nothing itself

[jobs.macos]
manual = "needs macOS: run the workflow by hand"
```

A job has exactly one of `run` (a bash script, run with `-eo pipefail`), `needs` (an aggregate, as
muster's `check` is in its workflow) or `manual` (not run here, and why). Murph is Linux, so macOS and Windows jobs are `manual`. They're still in their
workflow, which runs on GitHub as before on a public repository and by hand on RootyRoopsDAW (below).

**The drift check** runs before any job and posts `local/ci-config`. It fails when:

- a job in one of the named `workflows` isn't in `.ci/local.toml`, as `run` or `manual`, so the
  two can't drift apart, or
- `hosted_runs` is set but GitHub doesn't confirm the repository is public. The checkout declares
  it, so a private repository's branch could otherwise turn on billed runs just by saying so. The
  runner asks `GET /repos/{owner}/{repo}` (with its token) for each commit that declares it. If
  GitHub refuses the token, it asks again without one, which a public repository answers (RAL-236),
  so a dead token doesn't fail `local/ci-config`. A private answer, or no answer, is a problem, and the workflows are then held to the
  dispatch-only rule below, or
- with `hosted_runs` set (a public repository), a job's `runs-on` names a larger runner (such as
  `ubuntu-latest-8-cores` or `windows-2022-xlarge`), which bills even on a public repository, or
- without `hosted_runs`, any workflow in `.github/workflows` still has a trigger other than
  `workflow_dispatch` or `workflow_call` (a `push`, `pull_request` or `schedule` would run on GitHub's runners on its own),
  unless `.ci/local.toml` lists it under `[exempt]` with a reason **and** none of its jobs can run in
  this repository: each job's `if` names `github.repository == ...`, or every job it needs is gated
  that way and its `if` has no `always()`, `failure()` or `cancelled()`. marshal's upstream
  `release.yml` and `public-ci-red-team.yml` are exempt this way: they're upstream's, kept as
  upstream wrote them, and on the fork a push only records skipped jobs.

Run it on a checkout: `python3 scripts/ci-local/ci_local.py check-config <checkout> --repo
owner/repo`. Without `--repo`, a checkout that sets `hosted_runs` fails, because nothing has
confirmed the repository is public.

## Caps

Murph has 32 GB, no swap, and `/tmp` in RAM, and Josh plays DiscoSim on it.

- Each job runs in its own `systemd-run --user --scope` with `MemoryMax`, `MemorySwapMax=0` and
  `CPUQuota` from its config, under `timeout` with its `timeout_min`. It's started with
  `--expand-environment=no`: otherwise systemd-run expands `${VAR}` in the script from its own
  environment before bash runs it. A job over its memory is
  killed, and the job fails. The machine doesn't.
- `CARGO_TARGET_DIR` is `~/.cache/ci/target/<repo>/<job>`, kept between runs so builds are
  incremental. `TMPDIR` is a fresh `~/.cache/ci/tmp/...`, removed afterwards. Nothing builds in
  `/tmp`.
- At most N CI jobs run at once, through lock files in `~/.cache/ci/locks`, as `dsm-heavy` does.
  N is the number in `~/.config/ci-local.slots` (default 2), re-read before each job, so it can be
  turned down while something heavy runs. These are CI's own slots, alongside `dsm-heavy`'s, not
  shared with them: taking DiscoSim's slots would make the rally's teams wait on CI.
- **The shared guard is memory**: no new CI job starts while `MemAvailable` is under 6 GB, whatever
  else is running, and each job's `MemoryMax` bounds what it can take once started.
- **While Josh's DiscoSim window is open**, jobs don't stop. They run one at a time, at `nice 19`,
  with CPU capped at 200%. Pausing would bring back the bottleneck this replaced.

## Target directories: the bound (RAL-248)

The cargo target directories (`~/.cache/ci/target/<repo>/<job>`) are kept between runs so builds are
incremental, and nothing removed them: on 12-18 they held 119 G (marshal 71, rally 29, muster 14 though
muster had left `repos.toml`, RootyRoopsDAW 5.9) with the disk at 77%. Now the runner prunes them at start
and hourly, in this order:

1. every target of a repository no longer in `repos.toml`;
2. a target no job has taken in 14 days (each job stamps `.ci-local-used` when it takes its directory);
   a target without a stamp is of unknown age and never removed as idle (below);
3. while the rest are over the cap, the least recently used. The cap is the number of GB in
   `~/.config/ci-local.target-cap` (default 120), read before each prune. The cap must hold what the
   current repositories build, or each prune evicts a target the next run rebuilds: on 12-18 marshal's
   four targets were 71 G, rally's 29 G and RootyRoopsDAW's 5.9 G, about 106 G together. A repository
   added to `repos.toml` adds its targets; raise the cap file with it.

A target a run holds is never removed: the prune takes its target lock without waiting and skips it if it
can't, so a run that starts meanwhile waits for the removal instead. A removed target costs its job one
build from scratch.

**A target without a stamp** (RAL-254) dates from before the stamp, and its age is unknown. Its top folder's
date can't stand in for it: a cargo target's top folder keeps its creation time while builds write beneath
it, so on 12-18 the report called marshal/conformance (folder dated 11-11) unused for 14 days, though it had
built at 17:19 that day. So an unstamped target is never removed as idle. A prune that removes stamps it as
used now, so its 14 days count from there. A report names it, under `unstamped` and "no stamp, age unknown,
so not idle", and writes nothing. In the over-cap order its age is the newest mtime two levels down
(`debug/deps`, `.fingerprint`), which each build touches.

**Report only until it's turned on.** Without `serve --prune-targets` the prune only says what it would
remove: `targets: would remove <path> (<size> G, <why>); report only`, and a summary line. The lamplighter
reads one such report-only pass (or `ci_local.py targets`) before adding `--prune-targets` to the unit,
checking that it would remove only what should go and that the cap leaves every current repository's
targets in place. **Run report-only until every job has stamped its target**: each job of each repository
has run once under RAL-248, and the report lists nothing under `unstamped`. Then read that report, and only
then add `--prune-targets`. With it, each removal is one journal line,
`targets: removed <path> (<size> G, <why>)`. `ci_local.py targets` prints a report now; `targets --remove`
acts on it.

**Why this has guards of its own.** A script's delete isn't seen by Claude Code's safety check, so nothing
but the code stops it removing the wrong thing. On 12-18, before this merged, a unit-test run of it pruned
the live `~/.cache/ci/target` (build cache only; a `serve()` test hadn't redirected the root). So:
`prune_targets` takes its root as an argument and never reads one from the module; `serve` prunes only a
root it's given; the tests run with `CI_LOCAL_ROOT` and the config files pointed at a scratch dir before
`ci_local` is imported; and every directory a test removes is checked to be inside a temp dir, failing the
run otherwise.

## Inside a target: superseded artifacts (RAL-256)

RAL-248 bounds the targets as wholes, but inside one cargo never removes anything. Each commit builds a
repository's crates again under new hashes (its checkout is a new path), so a target fills with old copies:
on 12-18 marshal/check held 21 to 33 hashes of each of its crates, 68 G in `debug/deps`. So the hourly prune
also looks inside each target of a repository in `repos.toml`, in every profile (`debug/`, `release/`,
`<triple>/debug/`), at each cargo **unit**, `<crate>-<16 hex>`: its files in `deps/` and its folders in
`.fingerprint/` and `build/`. `deps/` names a unit by its crate (`marshal_shim-<h>`) and the others by its
package (`marshal-shim-<h>`); they're one unit, judged and removed whole. `incremental/` is left alone: its
folders are named `<crate>-<base36>`, not by a unit's hash, and it's small (4K in marshal/check on 12-21).

A unit goes when **nothing has written it in 3 days and its crate has a unit written within them**: a newer
build of the same crate has replaced it. A crate with nothing written lately is left whole, because a
dependency that hasn't changed is never rewritten yet is used by every build (the disk is mounted
`noatime`, so the written time is all there is).

**The same crate is its name and version** (RAL-261). A lock can hold several versions of a crate at once
(Marshal's main on 12-21: syn 1.0.109, 2.0.119 and 3.0.2), and a fresh 3.x replaces no 2.x: judged by name
alone, the prune listed every old syn 2.x and 1.x that main still used, a near-cold rebuild the next run. The
version is read from the unit's dep-info (`deps/<crate>-<h>.d`, or the `.d` in its `build/` folder), from the
registry path of its sources (`.../registry/src/<index>/syn-2.0.119/...`). The repository's own crates, whose
sources are named relative to the workspace, are judged by name, as their hash changes with each checkout. A
unit whose version can't be read (a build script's run, which has no dep-info, or a git dependency) is left
alone, and the line counts them: `...; N left alone, version unread`. On 12-21 this took marshal/check's
report from 596 units, 22.0 G, to 342 units, 21.0 G, with 464 left alone (3.2 G, 2.8 G of it the git
dependency `autosocket`).

If a unit still in use is removed, the cost is a rebuild,
never a wrong result: cargo rebuilds whatever its fingerprint or output is missing. Each target is pruned
only under its target lock, as above: one a run holds is skipped, and the line says "kept, in use". A
unit counts as removed only once all of it is gone; one that couldn't be removed is said on the line as
failed, and left for the next prune.

**Report only until it's turned on**, as for targets: without `serve --prune-artifacts` the line is
`artifacts: <repo>/<job>: would remove N superseded unit(s), S G, unwritten 3 days, of crates rebuilt since;
report only`, one per target, not per file. `ci_local.py artifacts` reports now, `--remove` acts on it, and
`--days N` changes the 3. On 12-21 at 10:15 the report found 3.7 G in marshal/conformance; marshal/check was
held by a run, and the same scan without its lock found 25.0 G in 1,276 units of its 74 G `debug/deps` (the
rest was newer than 3 days, or of crates not rebuilt since). The tests' delete guard covers files as well
as folders, since this prune unlinks files.

**A known limit: a busy target is rarely free.** A job takes its target lock before it waits for a slot
(RAL-247), so while jobs queue, every target with one waiting reads as held, not only those running: at
10:52 on 12-21 all five did, with two jobs running and three waiting for a slot. And the lock passes to
each process a job starts and is never unlocked, so a process that outlives its run holds the target too:
marshal/check's e2e left a `fake-terminal` (its `sleep 300`) holding it after the run passed, and the next
run waited on it. On a day the queue is full the hourly prune may find few targets free; it removes
nothing it can't lock, so the cost is only that the space waits for a quiet hour.

## The queue

Each job name has one target directory per repository, so a repository's `check` runs one at a time
whatever the slots, unless it's given lanes (below). On 12-18, 15 heads queued in under an hour with 8 still waiting, superseded heads
weren't dropped, and the order was whichever waiter's poll came first, so an early head could wait behind
later ones (RAL-247). Now:

- **The waiters for a directory are served in order**: main's heads first, then pull requests, each
  first-come by when the head was found. Nothing starves.
- **A push to a pull request drops its older head's jobs**, as does the pull request closing. A queued job
  never starts; a running one is stopped by its own scope, `ci-local-<repo>-<commit>-<job>-….scope`, with
  20 s to end before it's killed (RAL-288). Each such job's status is closed as `error`, "not run:" or
  "stopped: superseded by <head>" (or "... is no longer open"), never left pending, and so is an aggregate
  that needed it. A commit that is still some head (main's, or another pull request's) is kept.
- **A merge drops main's older heads that are still queued** (RAL-361), with the same status. One already running finishes, so
  main isn't left without a finished check on a day of many merges. A merge commit passed over this way has no result of its
  own: the newest head's check covers its change, and `run` (below) checks one by hand if that head fails.
- **A release's commit is never passed over** (RAL-376). A main head that a tag points at, or that changes the version in
  the root `Cargo.toml` from its first parent's, keeps its queued jobs when main moves on, and the log says once
  "kept though main moved on: a release". If the runner can't tell (the mirror can't be fetched), the head is kept too.
  0.2.0's commit lost its check this way on 2026-12-31, a minute after it merged.
- **Two of a repository's checks can run side by side** (RAL-333). A line `rally/check 2` in `~/.config/ci-local.lanes` gives
  that job two lanes, up to 4. Each has a target directory of its own, `check` and `check+2`, so two commits never build in
  one. A second run starts only when its whole memory cap fits with a fifth of the computer's memory left, and never while
  Josh's DiscoSim window is open. Until then the lane stays empty. Without the file, every job has one lane. A new lane's
  first run builds everything, and its folder takes as much disk as the first's.
- **The queue can be given an order** (RAL-333). Lines such as `rally 426` in `~/.config/ci-local.first` put those pull requests
  ahead of main's runs and the others, in the file's order. It changes who's next, never a run that's going, and skips none.
- Both files are read at each turn, so a change needs no restart.
- **Slots go in order too** (RAL-260): main's runs first, then pull requests, each first-come by when it
  began to wait for a slot, and a slot given back wakes the waiters at once. Before, a waiter looked every
  5 s, and the next job of the directory whose job had just ended took the freed slot in the same second:
  on 12-21 two busy directories' chains kept both slots to themselves and no marshal/check started for 13
  minutes with 20 queued.
- **A job takes its directory's turn, then a slot, then the directory's file lock**, so a job waiting for a
  slot holds no target lock, and the artifact prune can work in its directory meanwhile. If the lock is
  held outside the queue (a run by hand, or a process a run left behind), the job gives its slot back
  while it waits, and queues for one again when the lock is free. A head dropped while its job waits for
  a slot gives the slot and its turn back and never starts.
- A job's status says "queued on Murph" while it waits and "running on Murph" once it has its turn and a
  slot.
- **The journal says each change in how many jobs are waiting**, with how many per directory
  (`queue: 3 job(s) waiting for a target directory (marshal/check 2, rally/check 1)`), one line per
  change; a job that starts at once isn't counted.

## Running one commit by hand

```bash
python3 scripts/ci-local/ci_local.py run <repo> <full sha>          # logs only
python3 scripts/ci-local/ci_local.py run <repo> <full sha> --post   # and post the statuses
python3 scripts/ci-local/ci_local.py run <repo> <full sha> --job check
```

Logs go to `~/.cache/ci/<repo>/<sha>/<job>.log`, the same place the watcher writes them. The
first lines say the slot, the caps and whether it ran throttled.

## GitHub's rate limit

The watcher makes two requests a repository a minute, about 360 an hour for three repositories,
against GitHub's 5,000. Both are conditional (`If-None-Match` with the last ETag), and GitHub
doesn't count a `304 Not Modified`, so a quiet hour costs almost nothing. It reads
`X-RateLimit-Remaining` from every answer. Below 300 it stops polling until GitHub's reset time,
and logs when it backs off and when it resumes.

## When GitHub refuses the token

From 11-24 to 12-18 the token was dead, and every poll was refused (`401 Bad credentials`): about
4,960 log lines a day, and nobody was told (RAL-236). Now what GitHub's answer means decides what
the poller does, said once, not once a poll:

- **A 401 is the token refused**: dead, revoked or expired, on every call alike. It stops asking the
  other repositories (the token is the same for all), raises the alarm below, and tries again after
  2 minutes, then twice the last wait each time, up to 30 minutes.
- **A 403 that's a rate limit** isn't the token: GitHub's secondary limit answers 403 with the main
  quota untouched, often with `Retry-After`, and every agent shares one account, so a burst from any
  of them can cause it. A 403 with `Retry-After`, a body naming a rate or abuse limit, or no
  requests left, waits `Retry-After` (or five minutes, the crew's rule for a 403), raises nothing,
  and is logged once until it lifts.
- **Any other 403 is that repository's**, such as a token that doesn't cover it: it's skipped,
  logged once until it changes, and the others carry on. Only when every repository answers so is
  it the token, and the alarm is raised as for a 401.
- **It raises one alarm.** An urgent action in the operator's Rally inbox, raised with `rally inbox add`
  under the name `ci-local`, asks for a new token. It's raised once per outage: its record number is
  kept in `token-alarm.json` under the runner's root, so a restart mid-outage doesn't raise another.
  If Rally can't be reached, it's tried again at the next refusal.
- **It clears it.** At the first poll GitHub answers, it says so, closes the item itself
  (`rally inbox done`, noted "closed by ci-local"), and polls every 60 seconds again.
- **It logs changes, not polls**: refused, the alarm raised or closed, answered again.

The `rally` it runs is the one on the unit's `PATH`, or `CI_LOCAL_RALLY`.

## When the runner stops (RAL-259)

Since 12-21 the `local/*` statuses gate merges on rally and marshal, so a runner that has stopped, or
is running but stuck, holds every merge. A watchdog checks it every 5 minutes, from its own timer,
and reads only: it never restarts the runner.

- **The heartbeat.** At the end of every poll, and before a rate-limit backoff, the runner writes
  `heartbeat.json` under its root (`~/.cache/ci`, or `CI_LOCAL_HEARTBEAT`) by rename: when it
  polled, when the next poll is due, how many heads it's working on, and the job that has waited
  longest without starting: its head, its name, and when its head was found. It's per job, not per
  head: on 12-21 marshal main's one-second `dependency-audit` ran at once while its `check` waited
  from 10:53 to past 11:16, and a per-head queue would have called that head started. It also says what's
  running, since when and with what time limit, and which line has stood still longest (RAL-300).
- **What's a problem**: `ci-local.service` isn't active; the heartbeat is missing, or its next poll
  is more than `STALE_AFTER` (5 minutes) overdue; a line has stood still for `STALL_LIMIT` (45 minutes):
  jobs wait in it, none in it is running, and none has started or ended; or a job runs more than
  `OVER_LIMIT` (10 minutes) past its own time limit. A line is one repository's one job. A long line that
  moves isn't a problem, however long one job has waited (RAL-300: on 12-30 a check 47 minutes in line
  raised an urgent item). A long backoff isn't a stall: the heartbeat says when the next poll is due.
- **One item, raised once.** While there's a problem it keeps one urgent action in the operator's
  Rally inbox, under the team `ci-local-watchdog`, and tells the watchman through Marshal
  (`marshal-shim tell`), once as it goes up and once as it clears. It closes its own item when the
  problem clears, and only its own: the number is kept in
  `~/.local/state/ci-local-watchdog/alarm.json`. It never touches the runner's token alarm. A
  raise, close or message that fails is tried again on the next run.
- **Who the watchman is** is read at each run, never written into the unit, since nicknames change
  at every restart: as `rally digest` does, the designated name (`rally designation`) is followed
  through the open rally's `--succeeds` session records to a nickname on Marshal's roster (`rally
  roster`). The inbox item never depends on it: when none resolves, or the message fails, the item's
  note says so, and the message is tried again on the next run. `WATCHMAN` overrides it.
- **Status**: `~/.local/state/ci-local-watchdog/status.json`, in marshal-pin-check's shape
  (`at_ms`, `ok`, `problems`, `alarms`), for the lamplighter's health report.
- **Install (Josh)**, from a merged main, after the runner itself is updated and restarted: the check
  reads what the runner's heartbeat says, and calls an older runner's a problem:
  ```bash
  install -D -m 644 -t ~/.local/share/ci-local scripts/ci-local/ci_local_watchdog.py && install -D -m 644 -t ~/.config/systemd/user deploy/murph/ci-local-watchdog.{service,timer} && systemctl --user daemon-reload && systemctl --user enable --now ci-local-watchdog.timer
  ```

Settings are environment variables, listed in `scripts/ci-local/ci_local_watchdog.py`.

## Releases, and the macOS and Windows jobs

On the public repositories, the workflows run on their own as before, macOS and Windows jobs
included. On RootyRoopsDAW, each one keeps only `workflow_dispatch`. To run one by hand, use the
repository's Actions tab, "Run workflow", or:

```bash
gh workflow run <workflow>.yml -R Castor-o7/RootyRoopsDAW --ref main
```

On a public repository (rally, marshal), GitHub's hosted Linux, macOS and Windows runners
bill no minutes, so a hand-run release or macOS job costs nothing. On RootyRoopsDAW, which is
private, it does: run its `portable` job by hand only when it's worth the minutes. marshal's jobs
that name `self-hosted` runners stay dispatch-only and must not be pointed at Murph (see the fork
note above).

## Setting it up (Josh: steps an agent can't do)

1. **Packages the workflows installed with `apt`**, which Murph doesn't have yet:
   `sudo pacman -S lsof openbsd-netcat mingw-w64-gcc`. Without `lsof`, rally's socket test reads
   `/proc` only. Without `nc` and the mingw compiler, marshal's jobs that need them
   fail and say so.
2. **A token**: a fine-grained personal access token for Castor-o7, limited to the three
   repositories (rally, marshal, RootyRoopsDAW), with *Commit statuses: read and write*, *Contents: read* and *Pull requests: read*,
   in `~/.config/ci-local/token` (mode 600). It's what the runner posts with and fetches the private
   repository with. Without it, `serve` and `run --post` refuse to start: they never fall back to
   `gh`'s token, which can do far more. A `run` without `--post` needs no token.
3. **Install the runner and its unit**:
   ```bash
   install -D -m 644 -t ~/.local/share/ci-local scripts/ci-local/ci_local.py scripts/ci-local/repos.toml
   install -D -m 644 deploy/murph/ci-local.service ~/.config/systemd/user/ci-local.service
   systemctl --user daemon-reload && systemctl --user enable --now ci-local
   journalctl --user -u ci-local -f
   ```
4. **Point RootyRoopsDAW's required check at the local status.** Its ruleset requires `rust` from
   GitHub Actions (integration 15368), which a status from Murph can't satisfy. In its Settings →
   Rules → "Protect main" → Require status checks, replace it with `local/rust`, with no source app
   selected. The public repositories keep Actions' `check` as the required check. Adding
   `local/check` beside it is optional.
5. **Optional, RootyRoopsDAW only**: in its Settings → Actions → General, allow only the workflows
   that are run by hand, so nothing can spend minutes even by mistake.

## Updating the runner

The unit runs the copy in `~/.local/share/ci-local`, not a checkout, so an unmerged branch can't
change what runs. After a change to `scripts/ci-local` merges, install it again from `main` (step
3's first line) and run `systemctl --user restart ci-local`. A job already running keeps its own
scope and finishes. The runner skips nothing on restart: a commit whose result wasn't recorded
runs again. That rerun waits for the first run's scope to end, through a lock per repository,
commit and job (`~/.cache/ci/locks/run-*.lock`) that the job's scope holds. The two share a
checkout, a `TMPDIR` and the job's scratch Postgres, and on 2026-11-11, running them together
made rally#229's `local/check` a false red.

## What it doesn't do

- Run a fork's pull request, run Windows or macOS jobs, or run releases (all above).
- Reach a process that left the job's scope, such as a tmux server a test started: stopping a run stops
  only what is in its scope.
- Link a status to its log on the web: the description gives the log's path on Murph.
