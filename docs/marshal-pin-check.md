# marshal-pin-check (RAL-241)

Marshal on Murph ran upstream 0.60.2 for a month while the fork was "deployed": the installed
files were right, the running processes weren't, and nothing compared the two. This check does,
every 15 minutes and at the end of each Marshal deploy. It reads and reports; it never restarts
or changes anything.

## What it compares with

The lamplighter's deploy record, `~/.local/state/marshal-deployed`, written by rename as the
last step of a successful deploy (so a half-finished one never looks current):

```
commit <sha the daemon was built from>
<sha256>  marshal-daemon
<sha256>  marshal-shim
shim-commit <sha the shim was built from>
```

Both sha256 lines are always there: a daemon-only deploy carries the shim's forward. The older
`marshal-<tag>.sha256` files are history and aren't read.

## What it checks

| Kind | Check | Where |
|---|---|---|
| problem | the record exists and has `commit` and both sha256s | the record |
| problem | the running daemon is the recorded one | sha256 of `/proc/<MainPID of marshal-daemon.service>/exe` |
| problem | the recorded commit is on the fork's line | `git merge-base --is-ancestor <commit> castor/main` in `~/src/marshal`, after a fetch |
| problem | the installed shim is the recorded one | sha256 of `~/.cargo/bin/marshal-shim` |
| behind | every `marshal-shim` process here is the recorded shim | sha256 of each `/proc/<pid>/exe` (MCP shims and waiters) |
| behind | every connected session, any machine, declares the recorded shim commit | `marshal-shim roster`'s `declared.shim.commit`; `unknown` (a shim from before MAR-119) is behind; hook-only rows are skipped |

A daemon restarted since the record was written, with the same binary, is fine: the exe's
sha256 is what's checked. An unreadable roster is a note, not an alarm (the daemon checks
still run).

## The alarm: at most two inbox items

- **Problems** raise one urgent notice in the operator's Rally inbox, from team
  `marshal-pin-check`, naming what's wrong.
- **Behind** is in the status file from the start, since windows legitimately run the old shim
  until they reconnect. Once the deploy is a day old (`BEHIND_ALARM_AFTER`, seconds) and some
  are still behind, it raises one separate notice, not urgent, naming the windows.

Each is raised once while its condition holds, and closed by the check (`rally inbox done N
--note "cleared: …"`) when it clears. The check closes only items it raised: their numbers are
kept in `~/.local/state/marshal-pin-check/alarm-{problems,behind}` and in the status file
(lucid-stag, 12-18). `CLOSE_OWN_ALARM=0` leaves them for the operator. A raise that fails is
said in the output and tried again on the next run.

## The status file, for the lamplighter's health report

`~/.local/state/marshal-pin-check/status.json`, written by rename each run:

```json
{
 "at_ms": 1797589633201,
 "ok": false,
 "problems": ["the running daemon (pid 4100) is 1a2b3c4d5e6f, not the deployed 9232a5f5fd6d"],
 "behind": ["6 marshal-shim processes here not the deployed one (pid 3420695, …)",
            "calm-glowworm@Murph (shim unknown unknown)"],
 "behind_overdue": false,
 "alarms": {"problems": 9000, "behind": null},
 "notes": ["couldn't fetch castor/main; judged against the last fetch"],
 "record": {"commit": "6a51…", "daemon": "9232…", "shim": "300e…", "shim_commit": "6a51…"}
}
```

`ok` is true only with no problems and nothing behind. A lamp reading it should count the file
stale past two timer intervals (30 minutes).

## Running it

- After a deploy (the lamplighter's last step): `scripts/murph/marshal-pin-check.sh` from a
  rally checkout, or `~/.local/share/rally-ops/marshal-pin-check.sh` once installed. One line
  out; exit 1 while an item is up.
- Install (Josh): see the header of `deploy/murph/marshal-pin-check.service`.
- Tests: `python3 -m unittest scripts/murph/test_marshal_pin_check.py`, on a fake `/proc`, a
  scratch repository and stand-ins for `rally` and the roster. Run in CI.

Settings are environment variables, listed in `scripts/murph/marshal_pin_check.py`.
