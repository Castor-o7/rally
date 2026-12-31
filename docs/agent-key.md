# The agent's API key (RAL-291)

A person signed in to their agent needs no key. For one who isn't, or who would rather be billed through a key, Rally keeps it in
one file, `keys/<agent>` in its home, readable by its owner only. A file that others could read is refused, with what to do.

**How the agent gets it.** For Claude Code, the settings Rally writes for each session name a command, as `apiKeyHelper`.
Claude Code runs it when it needs the key. So the key is in no environment variable, and the commands an agent runs don't
inherit it. The line is there only while there's a key, because Claude Code uses it before the person's own sign-in: with
a key, use is billed to the key. An `ANTHROPIC_API_KEY` in the person's own shell comes before ours.

Another agent reads its key from a variable, which the person names in setup. `rally with-key` sets it and becomes the agent,
so the key is on no command line. The commands that agent runs can see it, and setup says so.

**Later.** `rally key` adds, replaces or removes it, typed hidden as in setup. A role with an agent of its own has a key of its
own, `keys/other-<role>` for one started by a command. When there's more than one agent to choose from, `rally key` asks whose.

**What an agent is refused.** The same settings deny the reading command and the key's folder, and Claude Code asks
the person before an agent runs `rally key`. An agent works
as the person, though, and this isn't a wall: one set on reading the file could, as it could read Claude Code's own sign-in.

**Where it never is:** the ledger, `settings.json`, a command line, a log, a backup, a message, the dashboard or an error. The
service, the viewer and the other parts aren't given it. `tests/parts.rs` runs a Rally with a made-up key, then looks for that key
in every file and process.
