# What Rally can hold teams to on one account (RAL-216)

On a machine where every session runs as the same Unix account, Rally's rules about *who* may do something
catch mistakes. They don't stop a session that sets out to break them. This page says which rules those are, why,
and what a separate account would change. It comes from the 0xF audit (jade-blenny J2, decision 4 of the triage,
approved by the operator on 2026-12-16): the trust stays advisory, and is written down here.

## What Rally checks, and with what

- **The credential.** Each request to the service carries a pairing's token, and the service records which
  credential wrote each record. The token is the only thing the service proves. A credential is a pairing file
  (`~/.config/rally/<name>.json`, mode 600), so it belongs to whoever can read that file, not to a session.
- **The declared name.** `--as` or `RALLY_NAME` says who the writer is. It's never proven: the service records
  it as declared.
- **Signatures.** A watchman's designation carries the operator's SSH signature (RAL-51), which the service checks
  against the operator's key each time it reports one. It holds as far as that key is out of the sessions' reach.

## On Murph

Every team session, the watchman's session and the operator's own tools run as one account. The pairing files
sit side by side in `~/.config/rally/`: the teams' shared `client.json` (credential `murph`), and
`watchman.json` and `josh.json`, the two credentials the service lists in `--rally-openers`. Mode 600 keeps out
other accounts, but every session on this one can read all of them.

So, on Murph:

| Rule | Enforced by | What it holds against here |
|---|---|---|
| Only the operator or the watchman opens or closes a rally, changes its sessions, projects or legs, assigns or withdraws a story, or records a batch (RAL-77, RAL-110, RAL-135, RAL-212, RAL-130, RAL-214, RAL-157) | The service, by credential (`--rally-openers`) | Mistakes. Any session can pass `--config ~/.config/rally/josh.json`, and the record then reads as the operator's |
| A read is labelled `watchman` only when it's made with the watchman's bound credential (RAL-53) | The service, by credential | Mistakes, for the same reason |
| Nobody verifies their own story (RAL-6) | The ledger, by declared name | Mistakes, anywhere: names aren't proven |
| A team records its own claims, submits, shelves and state, unless it says `--on-behalf` (RAL-215) | The service, by declared name | Mistakes, anywhere |
| Records are only appended, and `rally check` finds any removed or edited (RAL-3, RAL-14) | The database's triggers and the hash chain | A session going through the service. Writes with `--db` on the host aren't checked by the service, as no `--db` write is |

When a session was about to write as another (issues log 1.5 and 1.28), what stopped it was the coding agent's
own permission check, not Rally. Read every record's name and credential as the writer's account of itself, and
take approvals from the operator directly, as `rally brief` says.

## What a separate account would change

If the watchman's session, and the operator's tools, ran as a second Unix account that team sessions can't read:

- `watchman.json` and `josh.json` would move to that account's `~/.config/rally/`, mode 600 there.
- `--rally-openers` and the `watchman` label would then hold against every team session, not only catch its
  mistakes. Threat 4a in docs/threat-model.md would be met as written.
- Teams would still share the `murph` credential, so one team's name for another would still be unproven. Holding
  teams apart takes a credential per team, each under its own account.

Until then, treat these rules as guard rails, and the ledger as an honest record of honest sessions.
