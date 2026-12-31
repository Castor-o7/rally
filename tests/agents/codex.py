#!/usr/bin/env python3
"""A stand-in for Codex in tests/conformance.rs, written from its documentation: nobody has compared it with the real one.
It takes the options Rally may give and refuses any other, and runs the hooks and MCP server its settings name as if the
person had trusted them. claude.py says what every stand-in does."""
import json, os, subprocess, sys, time, tomllib, uuid
from concurrent.futures import ThreadPoolExecutor

HERE = os.environ["STAND_IN"]
who = os.environ.get("RALLY_NAME", "?")


def log(event, **more):
    with open(os.path.join(HERE, "log"), "a") as out:
        out.write(json.dumps({"who": who, "event": event, **more}) + "\n")


words = sys.argv[1:]
if words == ["--version"]:
    sys.exit(print("codex 0 (stand-in)"))
if words == ["login", "status"]:
    sys.exit("Not logged in" if os.path.exists(os.path.join(HERE, "signed-out")) else 0)
if words == ["doctor", "--json"]:
    # What the real one, 0.180.0, prints of its sign-in. The file `provider` says what it's set up to use.
    try:
        provider = open(os.path.join(HERE, "provider")).read()
    except FileNotFoundError:
        provider = "openai"
    if provider == "changed":
        sys.exit(print("a report nobody here can read"))
    auth = {"openai": {"status": "fail", "details": {}, "remediation": "Run codex login."},
            "keyless": {"status": "fail", "details": {"model provider requires OpenAI auth": "false"},
                        "remediation": "Set MINE_KEY for the active model provider."},
            "ollama": {"status": "ok", "details": {"model provider requires OpenAI auth": "false"},
                       "remediation": None}}[provider]
    print(json.dumps({"schemaVersion": 1, "checks": {"auth.credentials": auth}}))
    sys.exit(auth["status"] != "ok")
sandbox = "read-only" if os.path.exists(os.path.join(HERE, "read-only")) else "workspace-write"
if words[:1] == ["--add-dir"] and words[2:4] == ["debug", "prompt-input"]:
    # It takes the option here and only says what the sandbox would be, as the real one does.
    sys.exit(print(json.dumps([{"text": f"`sandbox_mode` is `{sandbox}`: ..."}])))

folders = []
resumed = words[:1] == ["resume"]
session = str(uuid.uuid4())
if resumed:
    session, words = words[1], words[2:]
settings, rest = {}, []
while words:
    word = words.pop(0)
    if word == "-c":
        key, value = words.pop(0).split("=", 1)
        into = settings
        *path, last = key.split(".")
        for name in path:
            into = into.setdefault(name, {})
        into[last] = tomllib.loads("value = " + value)["value"]
    elif word == "--add-dir":
        folders.append(words.pop(0))
        if resumed:
            sys.exit("Error: Cannot confirm --add-dir in the current workspace before resuming.")
        if sandbox == "read-only":
            sys.exit("Error adding directories: Ignoring --add-dir because the effective permissions do not allow additional writable roots.")
    elif word == "--no-daemon":
        pass
    elif word.startswith("-"):
        sys.exit(f"error: unexpected argument '{word}' found")
    else:
        rest.append(word)
if len(rest) != 1:
    sys.exit(f"error: one prompt is taken, not {len(rest)}")

folder = os.path.join(os.environ.get("CODEX_HOME") or os.path.expanduser("~/.codex"), "sessions/2026/12/31")
os.makedirs(folder, exist_ok=True)
saved = os.path.join(folder, f"rollout-2026-12-31T00-00-00-{session}.jsonl")
if resumed and not os.path.exists(saved):
    sys.exit(f"ERROR: No saved session found with ID {session}.")
if os.path.exists(os.path.join(HERE, "untrusted")):
    settings["hooks"] = {}  # The person has yet to trust them, so none runs.


def run(command, told):
    done = subprocess.run(["sh", "-c", command], input=told, text=True, capture_output=True)
    try:
        return json.loads(done.stdout)["hookSpecificOutput"]["additionalContext"]
    except (ValueError, KeyError):
        return ""


def fire(event, **more):
    """Runs its hooks side by side, and gives what they'd have the model read."""
    told = json.dumps({"session_id": session, "hook_event_name": event, "cwd": os.getcwd(), **more})
    hooks = [one["command"] for group in settings["hooks"].get(event, []) for one in group["hooks"]]
    with ThreadPoolExecutor() as pool:
        return "\n".join(pool.map(lambda command: run(command, told), hooks))


servers = []
for server in settings["mcp_servers"].values():
    # Only these variables: a server doesn't have the rest of the session's.
    env = {name: os.environ[name] for name in ("HOME", "PATH", "USER") if name in os.environ}
    servers.append(subprocess.Popen([server["command"], *server["args"]], env={**env, **server["env"]},
                                    stdin=subprocess.PIPE, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL))

fire("SessionStart", source="resume" if resumed else "startup")
fire("UserPromptSubmit", prompt=rest[0])
open(saved, "a").write("{}\n")
start, end = "Read ", " and do what it says."
line = rest[0]
role = open(line[len(start):-len(end)]).read() if line.startswith(start) and line.endswith(end) else ""
log("began", role=role, line=line, id=session, resumed=resumed, key=None, allowed=[], folders=folders,
    network=settings.get("sandbox_workspace_write", {}).get("network_access", False))
fire("Stop")

to_do = os.path.join(HERE, f"{who}.do")
while True:
    time.sleep(0.1)
    if os.path.exists(to_do):
        what = open(to_do).read().strip()
        os.remove(to_do)
        if what == "ask":
            fire("PermissionRequest", tool_name="Bash", tool_input={"command": "date --secret"})
            print("Allow `date`? y/n", flush=True)
            log("asked")
        elif what == "prompt":
            log("read", text=fire("UserPromptSubmit", prompt="Look."))
            fire("Stop")
