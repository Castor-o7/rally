# Waiting for a pull request's checks (RAL-185)

```sh
rally wait-green <PR> --repo <owner/repo>            # a pull request: its head is pinned at the start
rally wait-green <full sha> --repo <owner/repo>      # a commit
    [--head <full sha>] [--base main] [--check <name>]... [--timeout 3h] [--every 30s]
```

It waits until every check on the head has finished, then prints what each ended as and exits:

| exit | verdict      | meaning                                                                          |
|------|--------------|----------------------------------------------------------------------------------|
| 0    | `green`      | every expected check is there and passed (success, neutral or skipped)           |
| 1    | `red`        | a check finished and didn't pass; named, with its address                        |
| 3    | `moved`      | the pull request's head is no longer the pinned commit (or `--head`): wait again |
| 4    | `timed_out`  | still not finished: what was pending and what hadn't appeared yet                |
| 5    | `not_open`   | the pull request is merged or closed, at the start or mid-wait (RAL-238, 240)     |
| 2    |              | a usage error, such as a repository that isn't `owner/repo`                      |

**Which checks.** Unless `--check` names them, it reads every check that ran on the base branch's tip and
its first parent: GitHub's check runs and the commit statuses, such as ci-local's `local/check`. A hosted
check there that isn't expected still counts: a red is red.

**Which checks gate** (RAL-351). All of them: the hosted checks and ci-local's `local/*` statuses, those the base had
and any on the head, so one still pending on the head is never passed over. Since 2026-12-21 the `local/*` statuses gate
merges, by the operator's ruling, and GitHub still requires the hosted `check` on Rally. A wait can so last as long as
the local queue. `--check` names what gates instead: a `local/*` it doesn't name is reported, not waited for. Those are
listed in `reported_only`, and one that finished red also in `local_red`, with a line on standard error. From 12-18 to
12-31 only the hosted checks gated (RAL-246), as the ruling of 12-17 had it, and on 12-31 a wait said green for Rally's
pull request 442 while `local/check` was still running.

A check that was `skipped` or `neutral` on the tip (and on its parent, if it's there too) isn't expected
(RAL-238). A workflow that runs only on a push to the base, such as Marshal's release jobs, leaves a skipped
check on every tip that a pull request's head never gets; waiting for it held every green wait on Marshal
to its timeout, and left watchers polling for an hour (issue 1.39, 12-17). If such a check does appear on
the head, it's still waited for.

**Says when it gives up.** At the start it writes on standard error what it waits for and when it will
give up ("gives up at HH:MM UTC, in N min"), so a watcher left running says how long it will hold. That's 3 hours
unless `--timeout` says otherwise (RAL-357): it was one, and on 2026-12-31 a wait on Rally's pull request 445 ran out behind
six others in the local queue.

**Observed, recording nothing.** It reads GitHub through `gh` and writes nothing to the ledger. A read that
fails is tried again until the timeout, and the last failure is said as `last_read_failed`.

**Why it exists.** On 2026-11-14 a team waited on its pull requests with a home-made `jq` loop that never
exited: `[...]|length,(.statuses|length)` applies `.statuses` to the array, so its test could never
pass. For a whole night green pull requests sat unsubmitted while the merge queue waited on them. Use this
instead, in the background, and submit when it says green:

```sh
rally wait-green 270 --repo Castor-o7/rally && rally submit RAL-183 --team <team> --evidence "Castor-o7/rally@<head>"
```
