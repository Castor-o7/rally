#!/usr/bin/env bash
# Tries Rally's download (RAL-273) as a newcomer would, on a clean system: install, start, begin, stop, start again, remove.
# usage: scripts/release/test-package.sh <package-out-dir> [image]...
# Needs Docker. Everything is real but Claude Code, which is a stand-in. The containers go when it ends.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd -P)
if [ "${1:-}" != --inside ]; then
  out=$(cd "${1:?usage: test-package.sh <package-out-dir> [image]...}" && pwd -P); shift
  base=public.ecr.aws/docker/library
  [ $# -gt 0 ] || set -- $base/ubuntu:20.04 $base/ubuntu:24.04 $base/debian:12-slim $base/fedora:43 $base/archlinux:latest
  failed=0
  for image; do
    echo "== $image"
    docker run --rm --init --network host --memory 3g --memory-swap 3g -v "$here:/s:ro" -v "$out:/p:ro" "$image" bash -c '
      set -e
      if command -v apt-get >/dev/null; then (apt-get update -qq && DEBIAN_FRONTEND=noninteractive apt-get install -y -qq git procps zsh fish python3) >/tmp/log 2>&1
      elif command -v pacman >/dev/null; then pacman -Sy --noconfirm --needed git procps-ng zsh fish python >/tmp/log 2>&1
      else dnf -y -q install git procps-ng zsh fish python3 >/tmp/log 2>&1; fi || { tail /tmp/log; exit 1; }
      sh /p/install.sh /p/rally-*.tar.gz 2>&1 | grep -q "not as root" || { echo "it let root install it"; exit 1; }
      # Unpacked by hand, rally itself refuses root too, before it asks or makes anything.
      mkdir /root/r; tar -xzf /p/rally-*.tar.gz -C /root/r --strip-components=1
      screen() { /root/r/lib/rally/tmux/bin/tmux -f /dev/null -S /root/s "$@"; }
      screen new-session -d -x 120 -y 20 "/root/r/bin/rally; sleep 60"
      for _ in $(seq 40); do screen capture-pane -p | grep -q "run as root" && break; sleep .25; done
      screen capture-pane -p | grep -q "run as root" && [ ! -e /root/.rally ] || { echo "rally ran as root:"; screen capture-pane -p; exit 1; }
      screen kill-server
      useradd -m -s /bin/bash newcomer
      su - newcomer -c "bash /s/test-package.sh --inside"
      # Too long a home for a socket: 104 bytes is the most a path to one can have on some systems.
      long=/home/$(printf "a-long-folder-name-%.0s" 1 2 3 4 5 6)
      useradd -m -d "$long" -s /bin/bash faraway
      echo "-- a home of ${#long} characters"
      su - faraway -c "bash /s/test-package.sh --inside"' || { echo "FAILED on $image"; failed=1; }
  done
  exit $failed
fi

fail() { echo "FAILED: $*" >&2; exit 1; }
wait_for() { local what=$1; shift; for _ in $(seq 120); do "$@" >/dev/null 2>&1 && return; sleep .5; done; tmux_outer capture-pane -p >&2 || true; fail "$what"; }
archive=$(ls /p/rally-*.tar.gz)
tmux_outer() { "$HOME/.local/share/rally/app/lib/rally/tmux/bin/tmux" -f /dev/null -S "/tmp/outer-$USER.sock" "$@"; }
# refused <words> <archive>: the installer stops, and says that
refused() { local said; ! said=$(sh /p/install.sh "$2" 2>&1) && [[ $said == *"$1"* ]] || { echo "$said"; return 1; }; }
# prints <grep's options> -- <command>: whether what it prints matches. It's read whole first: a grep that stops at its
# first match can break the pipe, and with pipefail that hides the match.
prints() { local how=(); while [ "$1" != -- ]; do how+=("$1"); shift; done; shift; local all; all=$("$@") || fail "$* ended badly: $all"; grep -q "${how[@]}" <<<"$all"; }
# A new terminal: what the person's own shell finds.
new_shell() { env -i HOME="$HOME" USER="$USER" SHELL=/bin/bash TERM=xterm-256color PATH=/usr/local/bin:/usr/bin:/bin bash -ic "$1" 2>/dev/null; }

cp "$HOME/.bashrc" "$HOME/bashrc.before" 2>/dev/null || : >"$HOME/bashrc.before"
(cat "$archive"; echo) >"$HOME/changed.tar.gz"
refused "SHA-256 differs" "$HOME/changed.tar.gz" || fail "it took a changed archive"
[ ! -e "$HOME/.local/bin/rally" ] || fail "a refused archive left something behind"
sh /p/install.sh "$archive"
sh /p/install.sh "$archive" >/dev/null || fail "installing it again"
[ "$(grep -c "Added by Rally's installer" "$HOME/.bashrc")" -le 1 ] || fail "the PATH line is there twice"
for shell in zsh fish; do
  mkdir -p "$HOME/for-$shell"
  env HOME="$HOME/for-$shell" SHELL="$(command -v $shell)" sh /p/install.sh "$archive" >/dev/null
  env -i HOME="$HOME/for-$shell" TERM=xterm-256color PATH=/usr/local/bin:/usr/bin:/bin "$shell" -ic 'command -v rally' 2>/dev/null |
    grep -q "for-$shell/.local/bin/rally" || fail "a new $shell doesn't find rally"
  env HOME="$HOME/for-$shell" sh "$HOME/for-$shell/.local/share/rally/uninstall.sh" >/dev/null
  left=$(find "$HOME/for-$shell" -type f -exec grep -ls "Rally's installer" {} + || true)
  [ -z "$left" ] || fail "removing it left its line in $left"
done
# A rally.fish of the person's own stays as it is, through both.
mkdir -p "$HOME/for-own/.config/fish/conf.d"
echo "# mine" >"$HOME/for-own/.config/fish/conf.d/rally.fish"
# Read whole: grep -q would stop at its line, and the installer would fail at the next one it prints.
said=$(env HOME="$HOME/for-own" SHELL="$(command -v fish)" sh /p/install.sh "$archive")
[[ $said == *"a file of your own"* ]] || fail "it didn't say that a rally.fish was left alone"
env HOME="$HOME/for-own" sh "$HOME/for-own/.local/share/rally/uninstall.sh" >/dev/null
[ "$(cat "$HOME/for-own/.config/fish/conf.d/rally.fish")" = "# mine" ] || fail "a rally.fish that isn't ours was changed"
new_shell 'command -v rally' | grep -q "$HOME/.local/bin/rally" || fail "a new terminal doesn't find rally"

mkdir -p "$HOME/.claude/projects/p" "$HOME/app"
# The stand-ins note who started them, whether the ledger answers, and the SHA-256 of any key Rally gives them.
cat >"$HOME/.local/bin/claude" <<'C'
#!/bin/sh
case "$1 $2" in "--version "*) echo "1 (stand-in)"; exit ;; "auth status") echo '{"loggedIn": true}'; exit ;; esac
last= settings= mcp= id=
for word in "$@"; do
  [ "$last" = --session-id ] && : >"$HOME/.claude/projects/p/$word.jsonl"
  [ "$last" = --session-id ] && id=$word
  [ "$last" = --settings ] && settings=$word
  [ "$last" = --mcp-config ] && mcp=$word
  last=$word
done
helper=$(sed -n 's/^ *"apiKeyHelper": "\(.*\)",\{0,1\}$/\1/p' "$settings" | sed 's/\\\(.\)/\1/g')
key=none; [ -z "$helper" ] || key=$(sh -c "$helper" | tr -d '\n' | sha256sum | cut -c1-64)
echo "$RALLY_AGENT $(rally check | grep -c '"ok": true') key=$key $*" >>"$HOME/started"
[ "$RALLY_AGENT" != team-1 ] || exec python3 "$HOME/team.py" "$mcp" "$settings" "$id"
exec sleep 600
C
# A team that asks the person something and then waits, idle, for what Marshal brings, as Claude Code does: through
# the server and the hook in the files Rally started it with.
cat >"$HOME/team.py" <<'P'
import json, os, subprocess, sys, time
mcp, settings, session = sys.argv[1:]
server = json.load(open(mcp))["mcpServers"]["marshal"]
env = {**os.environ, "CLAUDE_CODE_SESSION_ID": session}
shim = subprocess.Popen([server["command"], *server["args"]], env={**env, **server["env"]}, stdin=subprocess.PIPE,
                        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, text=True)
for line in ({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18",
              "capabilities": {}, "clientInfo": {"name": "stand-in", "version": "0"}}},
             {"jsonrpc": "2.0", "method": "notifications/initialized"}):
    print(json.dumps(line), file=shim.stdin, flush=True)
hook = json.load(open(settings))["hooks"]["Stop"][0]["hooks"][0]["command"]
wait = subprocess.Popen(["sh", "-c", hook], env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                        stderr=subprocess.STDOUT, text=True)
subprocess.run(["rally", "block", "--team", "team-1", "--on-team", "operator", "--note", "which colour?"], check=True)
said = wait.communicate(json.dumps({"session_id": session, "hook_event_name": "Stop", "cwd": os.getcwd()}))[0]
open(os.path.expanduser("~/heard"), "w").write(said)
time.sleep(600)
P
# The person at the dashboard: opens the address `rally view` gives, and answers the one question there.
cat >"$HOME/person.py" <<'P'
import http.client, json, re, subprocess, time
from urllib.parse import urlsplit
said = subprocess.run(["rally", "view", "--no-open"], capture_output=True, text=True)
found = re.search(r"(http://[^\s\"]+)code=([^\s\"&]+)", said.stdout + said.stderr)
assert found, said
at = urlsplit(found[1]).netloc
def ask(method, path, body=None, **headers):
    to = http.client.HTTPConnection(at, timeout=20)
    to.request(method, path, body, {"Origin": f"http://{at}", **{k.replace("_", "-"): v for k, v in headers.items()}})
    answer = to.getresponse()
    return answer, answer.read().decode()
answer, _ = ask("POST", "/", "code=" + found[2], Content_Type="application/x-www-form-urlencoded")
assert answer.status == 303, answer.status
cookie = answer.getheader("Set-Cookie").split(";")[0]
for _ in range(120):
    status = json.loads(ask("GET", "/api/status", Cookie=cookie)[1])
    asked = [i for i in ((status.get("ledger") or {}).get("inbox") or {}).get("items", []) if i.get("answerable")]
    if asked and status["answers"]["available"]:
        break
    time.sleep(.5)
assert len(asked) == 1, status
answer, body = ask("POST", "/api/answer", json.dumps({"item": asked[0]["seq"], "answer": "the blue one"}),
                   Cookie=cookie, x_rally_tick=status["tick"]["token"])
assert answer.status == 200 and json.loads(body)["delivery"] == "sent", (answer.status, body)
P
cat >"$HOME/.local/bin/my-agent" <<'C'
#!/bin/sh
key=none; [ -z "${MY_AGENT_KEY:-}" ] || key=$(printf %s "$MY_AGENT_KEY" | sha256sum | cut -c1-64)
echo "$RALLY_AGENT $(rally check | grep -c '"ok": true') key=$key $*" >>"$HOME/started"
exec sleep 600
C
chmod +x "$HOME/.local/bin/claude" "$HOME/.local/bin/my-agent"
cd "$HOME/app"
git init -q .
git -c user.name=n -c user.email=n@localhost commit -q --allow-empty -m first
export PATH=$HOME/.local/bin:$PATH

in_a_terminal() { tmux_outer kill-server 2>/dev/null || true; tmux_outer new-session -d -s o -x 120 -y 50 -c "$HOME/app" "$@"; }
shows() { tmux_outer capture-pane -p | grep -qE "$1"; }
# answer <the words of a question> <what to type>: types it once the question is there and waits for it
answer() {
  wait_for "the question: $1" shows "$1"
  sleep .3 # A person takes longer. The key's prompt stops showing what's typed just after it appears.
  [ -z "$2" ] || tmux_outer send-keys -l "$2"
  tmux_outer send-keys Enter
}
hash_of() { printf %s "$1" | sha256sum | cut -c1-64; }
# kept_to_itself <key> <its file>: the key is in that file, and nowhere else a file, a screen or a program could show it.
# It's handed to grep as a file, so that this search isn't what it finds.
kept_to_itself() {
  local found pid
  [ "$(stat -c %a "$2")" = 600 ] || fail "others can read the key's file"
  found=$(grep -rlaF -f <(printf '%s\n' "$1") "$HOME" /tmp 2>/dev/null || true)
  [ "$found" = "$2" ] || fail "the key should be in $2 alone, and is in: $found"
  ! tmux_outer capture-pane -p -S - | grep -qF -f <(printf '%s\n' "$1") || fail "the key shows on the screen"
  ! prints -F -e "$1" -- rally records || fail "the key is in the ledger"
  for pid in $(pgrep -u "$USER"); do
    ! tr '\0' '\n' 2>/dev/null <"/proc/$pid/cmdline" | grep -qF -f <(printf '%s\n' "$1") || fail "the key is on the command line of $pid"
    # Another agent's own session has it, as setup says.
    ! tr '\0' '\n' 2>/dev/null <"/proc/$pid/environ" | grep -q '^MY_AGENT_KEY=' || tr '\0' '\n' <"/proc/$pid/environ" | grep -q '^RALLY_AGENT=' ||
      fail "a program that is no agent was given the key: $(ps -o args= -p "$pid")"
    ! tr '\0' '\n' 2>/dev/null <"/proc/$pid/environ" | grep -v '^MY_AGENT_KEY=' | grep -qF -f <(printf '%s\n' "$1") || fail "the key is in the environment of $pid"
  done
}

key=sk-made-up-$(od -An -N16 -tx1 /dev/urandom | tr -d ' \n')
in_a_terminal rally
answer 'Which agent' ''
answer "don't need an API key" "$key"
answer 'Lamplighter is the session' ''
answer 'How many teams' ''
answer 'without asking' ''
wait_for "the Lamplighter's start" grep -q '^lamplighter 1 ' "$HOME/started"
rally status
prints 'NOT OK' -- rally status && fail "a part isn't well"
# By name, so that one missing from both the list and the processes shows.
for part in database messages service viewer digest checks backups; do
  prints -E "^  $part +ok: " -- rally status || fail "$part isn't among the parts that are well"
done
rally begin --name First --project APP --teams 2 >/dev/null
wait_for "two teams" sh -c "[ \$(grep -c '^team-[12] 1 ' '$HOME/started') = 2 ]"
[ "$(grep -c "key=$(hash_of "$key") " "$HOME/started")" = 4 ] || { cut -c1-120 "$HOME/started"; fail "an agent didn't get the key"; }
kept_to_itself "$key" "$HOME/.rally/keys/claude"
python3 "$HOME/person.py" || fail "the question couldn't be answered on the dashboard"
SECONDS=0
wait_for "the answer to reach the team" grep -q 'The answer: the blue one' "$HOME/heard"
[ "$SECONDS" -le 10 ] || fail "the answer took $SECONDS seconds to reach the team"
pids=$(grep -oE '"pid": *[0-9]+' "$HOME/.rally/parts/parts.json" | grep -oE '[0-9]+')
[ "$(echo "$pids" | wc -l)" = "$(rally status | grep -cE '^  [a-z]+ +ok: ')" ] || fail "rally status lists other parts than these run: $pids"
rally stop
for pid in $pids; do ! ps -o pid=,stat=,args= -p "$pid" || fail "process $pid is still running"; done
in_a_terminal sh -c 'rally key; exec sleep 60'
answer 'type remove' remove
wait_for "the key's removal" shows 'The key is removed'
[ ! -e "$HOME/.rally/keys/claude" ] || fail "the removed key is still there"
in_a_terminal rally
wait_for "the second start" sh -c "[ \$(grep -c -- --resume '$HOME/started') = 2 ]"
[ "$(grep -c -- 'key=none .*--resume' "$HOME/started")" = 2 ] || fail "a removed key is still given"
prints '"First"' -- rally rallies || fail "the ledger forgot the rally"
refused "Rally is running" "$archive" || fail "it replaced a running Rally"

# Looking in another folder than the one that's running, it removes nothing.
mkdir "$HOME/another"
! said=$(RALLY_HOME=$HOME/another sh "$HOME/.local/share/rally/uninstall.sh" 2>&1) && [[ $said == *"RALLY_HOME='$HOME/.rally' sh "* ]] || fail "it would leave a Rally running: $said"
prints 'NOT OK' -- rally status && fail "a refused removal stopped something"
rmdir "$HOME/another"
# Removed while it runs: it stops first, and keeps the data.
sh "$HOME/.local/share/rally/uninstall.sh"
tmux_outer kill-server 2>/dev/null || true
! pgrep -u "$USER" -f 'rally|postgres|marshal' | grep -vx "$$" | grep -q . || { pgrep -u "$USER" -af 'rally|postgres|marshal'; fail "something still runs"; }
[ ! -e "$HOME/.local/bin/rally" ] && [ ! -e "$HOME/.local/share/rally" ] || fail "programs are left"
[ -d "$HOME/.rally/parts" ] || fail "the data went too"
[ "$(grep -v '^$' "$HOME/bashrc.before")" = "$(grep -v '^$' "$HOME/.bashrc")" ] || fail ".bashrc isn't as it was"
sh /p/install.sh "$archive" >/dev/null
copy=$(ls -d "$HOME"/.rally/worktrees/*/team-1)
unsaved() { local said; ! said=$(sh "$HOME/.local/share/rally/uninstall.sh" --delete-data 2>&1) && [[ $said == *"$copy"* ]] && [ -e "$HOME/.local/bin/rally" ]; }
echo work >"$copy/unsaved"
unsaved || fail "--delete-data would lose a file that isn't committed"
git -C "$copy" add unsaved
git -C "$copy" -c user.name=n -c user.email=n@localhost commit -q -m unsaved
unsaved || fail "--delete-data would lose a commit that is on no branch"
git -C "$copy" branch kept
echo .env >>"$(git -C "$copy" rev-parse --git-common-dir)/info/exclude"
echo secret >"$copy/.env"
unsaved || fail "--delete-data would lose a file that Git ignores"
# On another disk, say, with a link to it.
mv "$HOME/.rally" "$HOME/real-rally"
ln -s real-rally "$HOME/.rally"
sh "$HOME/.local/share/rally/uninstall.sh" --delete-data --with-ignored-files
[ ! -e "$HOME/real-rally" ] && [ ! -L "$HOME/.rally" ] || fail "--delete-data left the data"

# From the start again, with an agent Rally knows nothing about.
sh /p/install.sh "$archive" >/dev/null
rm "$HOME/started" "$HOME/.local/bin/claude"
key=made-up-$(od -An -N16 -tx1 /dev/urandom | tr -d ' \n')
in_a_terminal rally
answer 'Which agent' 3
answer 'What command starts it' 'my-agent --prompt {start}'
answer 'Does your agent need an API key' MY_AGENT_KEY
answer 'Paste the key for MY_AGENT_KEY' "$key"
answer 'Lamplighter is the session' ''
answer 'How many teams' ''
wait_for "the other agent's Lamplighter and Watchman" sh -c "[ \$(grep -cE '^(lamplighter|watchman) 1 ' '$HOME/started') = 2 ]"
rally begin --name Second --project APP --teams 1 >/dev/null
wait_for "the other agent's team" grep -q '^team-1 1 ' "$HOME/started"
[ "$(grep -c "key=$(hash_of "$key") --prompt Read .* and do what it says" "$HOME/started")" = 3 ] || { cat "$HOME/started"; fail "the other agent wasn't started as asked"; }
kept_to_itself "$key" "$HOME/.rally/keys/other"
rally stop >/dev/null
sh "$HOME/.local/share/rally/uninstall.sh" --delete-data >/dev/null

# A key added, and setup never finished: that key goes too.
sh /p/install.sh "$archive" >/dev/null
in_a_terminal sh -c 'rally key; exec sleep 60'
answer 'has no API key' "$key"
wait_for "the key to be kept" shows 'Key taken'
[ -e "$HOME/.rally/keys/claude" ] || fail "the key wasn't kept"
tmux_outer kill-server 2>/dev/null || true
sh "$HOME/.local/share/rally/uninstall.sh" --delete-data >/dev/null || fail "--delete-data refused a Rally whose setup wasn't finished"
[ ! -e "$HOME/.rally" ] || fail "--delete-data left a key behind"
echo "passed"
