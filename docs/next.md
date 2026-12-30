# Picking the next story (RAL-56)

`rally next --team <team>` gives a team its next story by a rule it can follow without a watchman. It runs in the
team's checkout, reading the roadmap there and the ledger through the paired service. It writes nothing: when a
skip or a shelve should be recorded, it says which command to run.

Which roadmap (RAL-145): `--roadmap` if given; otherwise the `path` the projects list gives for `--prefix`, or,
without `--prefix`, for the project whose `repo` is the checkout's `origin`; otherwise `docs/roadmap.md`. The
projects list is `--projects`, else `projects.json` beside the pairing, else the built-in list, which is empty, as for the
viewer. The answer's `roadmap_from` says which applied. `rally new-story` finds its roadmap the same way, by its
prefix.

With no such file, or none of the stories in it (RAL-277), the pick is made from the ledger's own stories: those of
`--prefix`, else those of the open rally's projects, else all of them, by number. `roadmap` is then null, and
`roadmap_from` says why. Assigned and sent-back work still comes first, by the rule below. A `--roadmap` that isn't
there is an error. The ledger holds no "Depends on", so only recorded blockers hold a story back.

A roadmap is read as a checklist (`- [ ] **RAL-1: Title.** …`) or, when it has no checklist stories, as tables
(RAL-145), as DiscoSim's `docs/design/99-roadmap.md` is: each row whose `ID` column holds a story ID, titled by
its `Story` column, with its `Depends on` and `Done when` columns read as a checklist item's would be. A table
has no boxes, so whether its stories are done is the ledger's to say (verified or merged). A story in two tables
keeps its first row; rows inside fenced code, and tables without an `ID` column, aren't stories. A checklist
roadmap's tables are never read as stories.

The rule comes from the operator's question of 2026-11-05, whether a rally can run without a watchman, and the
operator's caveat: "if the operator doesn't respond within a certain reasonable window of time then shelve the
item. don't just inherently skip operator interaction items please". The operator then gave the times: "maybe
like 5 minutes, and if the operator skips interaction 3 times then the operator interaction items are all shelved
for an hour and then revisted after the hour has elapsed", and said the count starts again after the hour.

## The rule

The next story is, in order:

1. one of the team's own that was **sent back**, which comes ahead of new work;
2. a story **assigned to the team** (RAL-130, `rally assign`), ready and not blocked, in roadmap order and then
   oldest assignment first;
3. a story the team **shelved whose question the operator has since answered**, oldest shelf first;
4. the **first story in roadmap order** that's unticked, has an ID, isn't claimed, in review or verified in the
   ledger, isn't assigned to another team, and isn't skipped.

The team's own claimed and in-review stories are listed as `current`, above the pick.

## Skips

A story is skipped, with the reason shown, when:

- it's assigned to another team (declared; it can still be claimed by agreement), see
  [clearance.md](clearance.md);
- another team holds it, it's in review, or it's verified and waiting for its tick;
- it has an open blocker on another team or story, including another team's question to the operator;
- its text says `Depends on X` and X is neither ticked on this roadmap nor verified or merged in the ledger.

A depends-on skip that isn't recorded yet comes with the `rally block` command that records it, so the skip
and its reason go into the ledger in one command.

## Stories that need the operator

Rally can't tell from a roadmap that a story needs the operator, so the team decides. A story that does **isn't
skipped**:

1. The team asks the operator, through Marshal to the operator's address, and records the question:
   `rally block --team <team> --story <STORY> --on-team operator --note "<the question>"`.
2. Until the window agreed with the operator has passed, the story stays the pick. `rally next` shows when the
   question was asked and when a shelve is due, and `after_shelving` names the story that would come next.
3. Once the window has passed, `rally next` says to run `rally shelve <N> --team <team>`. The shelve is a record
   that keeps the question and when it was asked. The service checks it against its own clock and its own
   window, and refuses it before the window has passed. The team then takes its next story.
4. When the operator answers, the team records it with `rally unblock <N> --note "<the answer>"` and
   `--direct`, or `--relayed-by <who>` if someone passed it on. Closing a question to the operator must say
   which, and closing any other blocker mustn't. The shelved story then comes back first.

`operator` is reserved: no team can use it as its own name, in a claim, a submit, a block or a team state, so no
team can look like the operator answering.

## When the operator is away

There's one operator, so shelves are counted across the whole rally. **Three shelves in a row with no answer from
the operator between them** mean the operator is away:

- Rally itself records it, as an **observed** `operator_away` record with when it started, when it ends (an hour
  later) and the three shelves that caused it. No agent can write one, and the ledger refuses one whose shelves
  aren't the run of unanswered shelves.
- **During the hour,** no story waiting on the operator is offered. A question already open is held, and
  `rally next` says not to ask new ones. Shelved stories stay shelved.
- **An answer during the hour** ends it at once, judged by the service's time on the answer's record, never a
  time a writer declares, as a backfill does. The operator is back, so it's treated as the hour's end: answered
  shelves come back first, as always, and the rest come back as below.
- **After the hour, or an answer that ends it,** every story it held, shelved or not, comes back into the pick in
  roadmap order, to be asked again. Its window counts from the end, and it can be shelved again after that,
  keeping each shelf.
- **The count starts again** at any answer from the operator, and when the hour ends: it takes three new
  unanswered shelves to make the operator away again.

`rally blockers` shows the latest `operator_away` and the `unanswered_shelves` counting towards the next one.

## The times

The operator agreed them, and the service keeps them, with flags or environment variables to change them:

| | Default | Flag | Variable |
|---|---|---|---|
| Wait before a shelve | 5 minutes | `--operator-window` | `RALLY_OPERATOR_WINDOW` |
| Unanswered shelves that mean away | 3 | `--operator-away-after` | `RALLY_OPERATOR_AWAY_AFTER` |
| How long away lasts | 1 hour | `--operator-away` | `RALLY_OPERATOR_AWAY` |

Times are a number with `s`, `m`, `h` or `d`. `GET /v1/whoami` reports all three, and `rally next` uses the
service's, so what it says is due is what the service will accept.

## Limits

- Entering away is a second write, made right after the write that completes the run. If it fails, it's tried
  again after the next write of any kind. Until then, the operator isn't treated as away, which fails towards
  asking the operator more, not less.
- Answers are declared. Any team's answer, `--direct` or `--relayed-by`, ends an away hour for the whole rally,
  since there's one operator. The operator can tighten that later, for example to answers from the operator's
  own credential.
- `rally next` reads up to 20 pages of stories and of blockers. If the ledger has more, it says the pick may be
  wrong.
- When a question starts again, and whether it's shelved, comes from the ledger, as of the service's clock, in
  each open question's `question` field in `rally blockers`. `rally next` uses that and the service's time, so
  the reader's clock doesn't matter.
- The roadmap is read as the team's checkout has it, which may be behind `main`.
- "Depends on" is read from the item's text, up to the end of that sentence, and only IDs written in full (or
  as a range, `RAL-54 to 57`) count. A dependency written another way isn't seen.
- A story's claim and blockers are declared, as everything in the ledger is. The pick is only as good as what
  teams record.
