#!/usr/bin/env python3
"""A stand-in for Claude Code in tests/conformance.rs. It takes the options Rally may give and refuses any other, runs the
hooks and the MCP server its files name as Claude Code does, and writes down what it sees. It knows nothing of Rally.

Every stand-in here follows the same rules. In the folder $STAND_IN: it exits as signed out while `signed-out` is there;
it adds a line of JSON to `log` for each `event`; and a word in `<who>.do` is something to do: `ask` stops at a
permission question, and `prompt` begins a turn as the person does, for a stand-in of an agent that isn't woken. The
events are `began` (with role, line, id, resumed, key, allowed), `asked`, `woken` and `read` (with the messages' text).
`<who>` is what the agent is started as. One that isn't told finds it in $RALLY_NAME.
"""
import json, os, subprocess, sys, threading, time

HERE = os.environ["STAND_IN"]
who = "?"


def log(event, **more):
    with open(os.path.join(HERE, "log"), "a") as out:
        out.write(json.dumps({"who": who, "event": event, **more}) + "\n")


def options(words):
    """Each option with its values. `--mcp-config` and `--add-dir` take every word up to the next option."""
    many, one = ("--mcp-config", "--add-dir"), ("--settings", "--name", "--session-id", "--resume", "--append-system-prompt-file")
    given, rest = {}, []
    while words:
        word = words.pop(0)
        if word in many:
            given[word] = []
            while words and not words[0].startswith("--"):
                given[word].append(words.pop(0))
        elif word in one:
            given[word] = words.pop(0)
        elif word.startswith("-"):
            sys.exit(f"error: unknown option '{word}'")
        else:
            rest.append(word)
    return given, rest


if sys.argv[1:] == ["--version"]:
    sys.exit(print("0 (stand-in)"))
if sys.argv[1:] == ["auth", "status", "--json"]:
    out = os.path.exists(os.path.join(HERE, "signed-out"))
    print(json.dumps({"loggedIn": not out}))
    sys.exit(out)

given, rest = options(sys.argv[1:])
who = given["--name"]
session = given.get("--resume") or given["--session-id"]
settings = json.load(open(given["--settings"]))
env = {**os.environ, "CLAUDE_CODE_SESSION_ID": session}
saved = os.path.expanduser(f"~/.claude/projects/p/{session}.jsonl")
if bool(given.get("--resume")) != os.path.exists(saved):
    sys.exit("error: no conversation to resume, or one with that id already")


def hook(one, told):
    done = subprocess.run(["sh", "-c", one["command"]], input=told, text=True, capture_output=True, env=env)
    if one.get("asyncRewake") and done.returncode == 2:
        log("woken", text=done.stdout + done.stderr)
        fire("Stop")


def fire(event, **more):
    told = json.dumps({"session_id": session, "hook_event_name": event, "cwd": os.getcwd(), **more})
    for group in settings["hooks"].get(event, []):
        if "matcher" in group and more.get("notification_type") not in group["matcher"].split("|"):
            continue
        for one in group["hooks"]:
            if one.get("async") or one.get("asyncRewake"):
                threading.Thread(target=hook, args=(one, told), daemon=True).start()
            else:
                hook(one, told)


servers = [server for path in given["--mcp-config"] for server in json.load(open(path))["mcpServers"].values()]
running = []
for server in servers:
    run = subprocess.Popen([server["command"], *server["args"]], env={**env, **server["env"]}, text=True,
                           stdin=subprocess.PIPE, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    try:
        for line in ({"id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18", "capabilities": {},
                      "clientInfo": {"name": "claude-code", "version": "0"}}}, {"method": "notifications/initialized"}):
            run.stdin.write(json.dumps({"jsonrpc": "2.0", **line}) + "\n")
        run.stdin.flush()
    except BrokenPipeError:
        pass  # A stand-in Marshal has no MCP server.
    running.append(run)

fire("SessionStart", source="resume" if given.get("--resume") else "startup")
fire("UserPromptSubmit")
os.makedirs(os.path.dirname(saved), exist_ok=True)
open(saved, "a").write("{}\n")
key = settings.get("apiKeyHelper")
key = subprocess.run(["sh", "-c", key], text=True, capture_output=True, env=env).stdout.strip() if key else None
log("began", role=open(given["--append-system-prompt-file"]).read(), line=" ".join(rest), id=session,
    resumed="--resume" in given, key=key, allowed=settings["permissions"].get("allow", []))
fire("Stop")

to_do = os.path.join(HERE, f"{who}.do")
while True:
    time.sleep(0.1)
    if os.path.exists(to_do):
        what = open(to_do).read().strip()
        os.remove(to_do)
        if what == "ask":
            print("May I run `date`? 1. Yes  2. No", flush=True)
            fire("Notification", notification_type="permission_prompt", message="Bash: date --secret")
            log("asked")
