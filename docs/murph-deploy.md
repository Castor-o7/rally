# Deploying Rally's service on Murph (RAL-218)

The service runs `/usr/local/bin/rally` as the system unit `rally.service`, root-owned for
`--secure`. Before RAL-218 each swap was a hand-typed `pkexec` line from a user-writable path,
with no hash check and no backup first (0xF audit, H3). `scripts/murph/rally-deploy.sh` makes it
one rehearsed procedure in which Josh runs exactly one root line.

## The steps

```sh
scripts/murph/rally-deploy.sh prepare <full commit>   # the lamplighter
<the printed pkexec line>                              # Josh, once
scripts/murph/rally-deploy.sh finish <full commit>    # the lamplighter
```

**prepare** (no root):
1. Refuses a commit that isn't on `origin/main`; builds it `--locked` in a throwaway worktree;
   checks `--version` names the commit; stages it in `~/.local/state/rally-deploy/<commit>/` with
   its sha256.
2. Runs `db-backup.sh` (RAL-217): fresh dumps of `rally` and `marshal_060`, and Rally's
   chain-checked backup.
3. Runs `<new> replay-check --from <backup> --expect SEQ:HASH` when the binary has it (RAL-213):
   exit 2 means the binary is older than the ledger (a swap would brick it); exit 3 means a record
   is refused under its rules. Earlier binaries skip this step and rely on step 4.
4. Restores the fresh dump into a scratch Postgres (its own socket, never the live cluster) and has
   the new binary serve it on loopback with a copy of the state dir. It must answer `rallies` at
   the dump's record count and pass `check`. Where the dump and the chain-checked backup reach the
   same seq, their hashes must agree.
5. Prints the root line and the rollback line, and saves both beside the binary.

**The root line** copies the staged binary to a root-owned `rally.new`, checks *that copy's*
sha256 (so the user-writable staging can't be swapped between check and install), keeps the
running binary as `rally.prev`, moves `rally.new` into place, and restarts `rally.service`. On
any failure it removes `rally.new` and leaves the service as it was.

**finish** (no root) checks that the live binary has the prepared sha256, the unit is active,
`--version` names the commit, `rallies` answers and `check` passes. Then it installs the same
binary as the client in `~/.local/bin/rally`.

**Rollback** is the saved line: `rally.prev` back into place, and a restart.

Raise the root line for Josh in Rally's inbox as well as in chat (the cockpit's banner reads only
the inbox): `rally inbox add --team <you> --action --story <ID> --note "deploy <commit>" --ask "<root line>"`.

## Tried on Murph (2026-12-16)

`prepare` for efb0556 (the running service) built in 46 s. The rebuilt binary's sha256 was
identical to the build installed at 19:43, so the build reproduces. The dump's head and the
chain-checked backup agreed at 6173. `finish` passed against the live service. A short commit,
an unknown commit and an unprepared commit are all refused.
