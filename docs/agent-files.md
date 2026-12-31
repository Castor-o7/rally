# Agent files

What Rally knows about one agent program is in one TOML file, such as [`agents/claude.toml`](../agents/claude.toml). The
launcher, the background parts, setup and the key ask the file, so describing another agent takes a file and no code,
as long as the agent can be driven in the ways below. Files are built into `rally`; it reads none of the person's own yet.

The file's name, without `.toml`, is what `settings.json` calls the agent and what its API key is kept under.

## Top level

| Field | Meaning |
|---|---|
| `name`, `program` | What the person calls it, and the command that starts it |
| `not_ready`, `not_ready_why` | For an agent that Rally doesn't work with yet: the mark beside its name in setup's list, and what setup says when it's chosen. Both or neither |
| `first_time` | What the person has to do the first time |
| `install_from` | Where to get it, said when it isn't there |
| `plan` | What it's paid with when it isn't by a key: the person's plan, or whatever it's set up with |
| `session_variables` | Variables that tie a program to a session of this agent. Rally starts sessions without them. A `*` at the end is every name starting so |
| `arguments` | The words after the program's name, in groups. A group with a slot this start has nothing for is left out |

## Slots

A name in braces is filled in. Anything else in braces is left as it is, and a file that names a slot Rally doesn't have
is refused.

- **In `arguments`:** `{who}`, `{role}` (the role file), `{read_role}` (a line that says to read it, at a fresh start), `{line}` (what the
  agent is told first), `{file:<slot>}` (a file written for the session), `{setting:<slot>}`, and some that are there only at
  times: `{other_folder}`, `{network}` (`true`) with the person's yes, `{new_other_folder}`, `{new_id}` and, with that yes, `{new_git_folder}` (its group once for each of git's folders it may write to) at a fresh start, and `{resumed_id}` and `{resumed_line}` (`{line}`, then) when a
  conversation goes on.
- **In files:** `{who}`, `{home}`, `{keys}` (the folder of API keys), `{rally}`, `{shim}` and `{hooks}` (Marshal's program
  and address), `{mark}` (the file that says the agent is waiting for the person), `{waiting_kinds}`, and the file's own
  `[words]`. `{sh:home}` is `{home}` as one word for a shell.
- **As a whole text in a file:** `{allowed}`, the list of command rules, and `{own_marshal_off}`.

## Sections

| Section | Meaning |
|---|---|
| `[can]` | What Rally may rely on: `receive` messages, `wake` for one while idle, `resume` a conversation, `say_begun`, `say_waiting`. One left out is `false`, and `rally status` and the role say what that means |
| `[trust]` | It asks whether the folder is trusted. `to_refuse` and `to_accept` are the words for how |
| `[sign_in]` | `check`: its arguments. `field`: the one that's `true` in the JSON it prints when signed in. Without `field`, it exits with 0 then |
| `[sign_in.not_needed]` | Asked only when `[sign_in]` says it's signed out: whether what it's set up to use, such as a model on this computer, needs a sign-in. `check`: its arguments, which print JSON. In that, as [JSON pointers](https://www.rfc-editor.org/rfc/rfc6901): `field` is `false` when no sign-in is needed, `status` is `ok` when nothing else is missing, and `missing` is what to do otherwise, which Rally passes on. If there's no `status`, Rally can't tell and starts |
| `[other_folder]` | For an agent that closes when it can't have `{other_folder}`. `check`: arguments that make it say, in the project's folder, whether it would. It would if what it prints has one of `taken` in it. Otherwise, or if it can't say, the group with `{other_folder}` is left out of that start |
| `[limits]` | For an agent that keeps its sessions off the network and out of git's folders. Setup then asks whether Rally may give both, by `{network}` and `{new_git_folder}` in `arguments`. A conversation goes on only while its git folders would be the same, since it keeps those it began with. `file` and `lines`: how the person allows them by hand, shown after a no, with `{folders}` for the folders. `watchman`: what its Watchman's role says of what stays refused after a yes. A read-only `[other_folder]` answer leaves the folders out |
| `[key]` | `variable`: the one whose key it uses before any other |
| `[conversations]` | `folder`, `folder_variable`, and `saved`, the file of the conversation `{id}`. A `*` is any part of one name. `names_its_own`: it chooses the id, and its hook gives `rally saw-session` a `session_id` |
| `[waiting]` | What its hook gives `rally saw-prompt`: `kinds` are the values of `field` that wait for the person |
| `[commands]` | Its rule for one `rally` `{command}`, `alone` and `with_more` words after it |
| `[own_marshal]` | How to find the person's own Marshal in their settings of it, so that a session isn't on two |
| `[[file]]` | A file written for each session: its `slot`, its `name` and its `json`. `[[file.also]]` adds to it `when` `commands_allowed`, `key_kept` or `own_marshal` |
| `[[setting]]` | A setting for the command line, `<key>=<value in TOML>`, from its `json`. Other accounts can read a command line, so nothing secret goes here |

`tests/agent_file.rs` compares everything Claude Code is started with to what it was given before it had a file.

## Adding an agent

1. Write `agents/<name>.toml`, and add it to `OURS` in `src/agent_file.rs`. Put `false` for what you haven't seen work.
2. Write a stand-in, `tests/agents/<name>.py`: a program that takes that agent's own options and files and does what it
   does with them. `tests/agents/claude.py` says what every stand-in must write down.
3. Run `cargo test --test conformance`. It starts a whole Rally with the stand-in and tries each thing the file says the
   agent can do: its role, sign-in, key, command rules, conversation after a stop, the mark of a question, messages. For
   each it can't, it checks that `rally status` or the role says so.

Messages are tried only with the real Marshal: set `RALLY_TEST_MARSHAL_BIN` to a folder with `marshal-daemon` and
`marshal-shim`. CI hasn't got it, so run that yourself. A stand-in does what its author believes the program does, so the
test shows that Rally and the file fit together, not that the real program works. Only a real run shows that.
