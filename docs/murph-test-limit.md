# Murph's limit on test programs

Murph has 31 GB of memory and no swap, and several teams and the CI run `cargo test` on it at once. Two files in
`scripts/murph/` keep that from running it short:

- **`murph-test-runner`** is set as cargo's `runner` in `~/.cargo/config.toml`, so every `cargo test` on the computer
  starts each test program through it. At most three test programs run at once; a fourth waits for a slot.
- **`murph_test_count.py`** (RAL-377) says whether there is room for one more while others run.

## What is counted

A test program is rarely alone: a launcher or conformance test starts a scratch Rally, tmux panes, agents and a database.
The runner gives each test program it lets through `MURPH_TEST_ID` and `MURPH_TEST_NAME` in its environment, and whatever
that program starts inherits them. The count reads `/proc` for every program that carries an id and adds up the memory
each such family holds that is not file cache.

One more test program starts beside others only if

    available memory - what the running families have yet to take - what the new one will take  >=  a quarter of all memory

"Yet to take" and "will take" come from the most each test's family was seen to hold on earlier runs, kept in
`~/.local/state/murph-test/peaks.json` (up at once, down a tenth a run; a test never measured counts as 256 MB). One test
program alone always runs. If the count is missing or fails, the rule is the old one: a quarter of the memory available.

## Reading it

    python3 ~/.local/bin/murph_test_count.py report

shows the families running now, those a finished test left behind (a scratch Rally never stopped shows here), and the
most each test is known to hold.

## What it doesn't count

- **Builds.** `rustc` and the linker aren't test programs. A team asks the Lamplighter for a turn before a build above
  two jobs.
- **A loaded model.** Ollama keeps up to 8 GB of main memory beside the card's. A model is loaded only on the
  Lamplighter's word.
- **Files under `/tmp`**, which is RAM on Murph; a program started with an emptied environment; and a program whose
  environment can't be read, such as the sandboxed parts of a browser.
- **The disk.** One CI check writes about 25 GB in six minutes; the limit doesn't look at disk wait.

## Install

    install -m 755 scripts/murph/murph-test-runner scripts/murph/murph_test_count.py ~/.local/bin/

in a gap when no cargo runs. The runner finds the count beside itself. Turning the limit off is deleting the marked lines
in `~/.cargo/config.toml`.
