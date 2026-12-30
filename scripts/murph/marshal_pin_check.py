#!/usr/bin/env python3
"""marshal-pin-check (RAL-241): is the Marshal running on Murph the build the lamplighter deployed?

Marshal ran upstream 0.60.2 for a month while every check said the fork was deployed: the
installed files were right, the running processes weren't. This compares what runs with the
lamplighter's deploy record, ~/.local/state/marshal-deployed, written by rename at the end of a
successful deploy:

    commit <sha the daemon was built from>
    <sha256>  marshal-daemon
    <sha256>  marshal-shim
    shim-commit <sha the shim was built from>      (optional)

Problems (they raise one urgent inbox item):
  - no record, or one it can't read;
  - the running daemon (its /proc/<pid>/exe) isn't the recorded daemon;
  - the recorded commit isn't on the fork's main (Castor-o7/marshal), read from the check's
    own bare mirror under STATE, never from a working checkout;
  - the installed shim isn't the recorded shim.

Behind (in the status file from the start; one separate, not urgent, inbox item once the
deploy is older than BEHIND_ALARM_AFTER):
  - a marshal-shim process on this host, started from the installed shim's path, whose executable
    isn't the recorded shim (an MCP shim or waiter started before the deploy). One started from
    another path is somebody else's, such as the Marshal a Rally brings along, and is only noted
    (RAL-308). If it does join this Marshal, the roster below shows it;
  - a connected session on the roster, any machine, whose shim declares another commit, or
    none ("unknown": a shim from before MAR-119).

It writes STATE/status.json for the lamplighter's health report (its shape is in
docs/marshal-pin-check.md), prints one line, and keeps at most two items in the operator's
Rally inbox, each raised once while its condition holds and closed by this check, and only by
it, when the condition clears (CLOSE_OWN_ALARM=0 leaves them to the operator). It never closes
an item it didn't raise: their record numbers are kept in STATE. Exits 1 while either item is
up, else 0. It reads and reports; it never restarts or changes Marshal.

Settings (environment), each with its default on Murph:
  MARSHAL_RECORD       ~/.local/state/marshal-deployed
  PIN_STATE            ~/.local/state/marshal-pin-check
  MARSHAL_UNIT         marshal-daemon.service (a user unit; its MainPID is the daemon)
  MARSHAL_DAEMON_PID   the daemon's pid, instead of asking systemd
  MARSHAL_SHIM         ~/.cargo/bin/marshal-shim
  MARSHAL_UPSTREAM_URL https://github.com/Castor-o7/marshal.git, the fork
  MARSHAL_BRANCH       main
  MIRROR               STATE/marshal.git, the check's own bare mirror of that branch, made on
                       first use; teams' checkouts are never fetched into or locked
  MARSHAL_FETCH        1: fetch the branch into the mirror first (a failure is noted, not
                       fatal: the last fetch is used)
  ROSTER               "$MARSHAL_SHIM roster"
  RALLY                rally
  PROC                 /proc
  BEHIND_ALARM_AFTER   86400 (seconds since the record was written)
  CLOSE_OWN_ALARM      1
"""

import hashlib
import json
import os
import shlex
import subprocess
import sys
import time

TEAM = "marshal-pin-check"
HOME = os.path.expanduser("~")


def setting(name, default):
	value = os.environ.get(name, "")
	return value if value else default


def sha256_of(path):
	h = hashlib.sha256()
	with open(path, "rb") as f:
		for block in iter(lambda: f.read(1 << 20), b""):
			h.update(block)
	return h.hexdigest()


def short(sha):
	return (sha or "?")[:12]


def read_record(path):
	"""The record as {commit, daemon, shim, shim_commit, written}. Raises ValueError saying why."""
	try:
		with open(path) as f:
			text = f.read()
		written = os.stat(path).st_mtime
	except OSError as e:
		raise ValueError("no deploy record at %s (%s)" % (path, e.strerror))
	rec = {"commit": None, "daemon": None, "shim": None, "shim_commit": None, "written": written}
	for line in text.splitlines():
		parts = line.split()
		if len(parts) != 2:
			continue
		a, b = parts
		if a == "commit":
			rec["commit"] = b
		elif a == "shim-commit":
			rec["shim_commit"] = b
		elif b in ("marshal-daemon", "marshal-shim") and len(a) == 64:
			rec[b.removeprefix("marshal-")] = a
	missing = [k for k in ("commit", "daemon", "shim") if not rec[k]]
	if missing:
		raise ValueError("the deploy record %s has no %s" % (path, " or ".join(missing)))
	return rec


def daemon_pid(unit):
	pid = os.environ.get("MARSHAL_DAEMON_PID")
	if pid:
		return int(pid)
	out = subprocess.run(["systemctl", "--user", "show", "-p", "MainPID", "--value", unit],
		capture_output=True, text=True, timeout=20)
	pid = int((out.stdout.strip() or "0"))
	if pid <= 0:
		raise ValueError("%s isn't running" % unit)
	return pid


def exe_name(proc, pid):
	try:
		target = os.readlink(os.path.join(proc, str(pid), "exe"))
	except OSError:
		return None
	return os.path.basename(target.removesuffix(" (deleted)"))


def running_shims(proc, uid):
	"""(pid, sha256, path) of this account's marshal-shim processes. The path is where each was started
	from, also when a deploy has replaced the file since (/proc says " (deleted)" then)."""
	out = []
	for entry in os.listdir(proc):
		if not entry.isdigit():
			continue
		try:
			if os.stat(os.path.join(proc, entry)).st_uid != uid:
				continue
		except OSError:
			continue
		if exe_name(proc, entry) != "marshal-shim":
			continue
		try:
			sha = sha256_of(os.path.join(proc, entry, "exe"))
			path = os.readlink(os.path.join(proc, entry, "exe")).removesuffix(" (deleted)")
		except OSError:
			continue   # gone meanwhile
		out.append((int(entry), sha, path))
	return sorted(out)


def check_ancestry(rec, problems, notes, state):
	url = setting("MARSHAL_UPSTREAM_URL", "https://github.com/Castor-o7/marshal.git")
	branch = setting("MARSHAL_BRANCH", "main")
	mirror = setting("MIRROR", os.path.join(state, "marshal.git"))
	git = ["git", "-C", mirror]
	if not os.path.isdir(mirror):
		subprocess.run(["git", "init", "-q", "--bare", mirror], capture_output=True, check=True)
	fetched = None   # not tried
	if setting("MARSHAL_FETCH", "1") == "1":
		try:
			f = subprocess.run(git + ["fetch", "-q", "--no-tags", url, "+refs/heads/%s:refs/heads/%s" % (branch, branch)],
				capture_output=True, text=True, timeout=120)
			fetched = f.returncode == 0
		except subprocess.TimeoutExpired:
			fetched = False
		if not fetched:
			notes.append("couldn't fetch %s %s; judged against the last fetch" % (url, branch))
	known = subprocess.run(git + ["cat-file", "-e", rec["commit"] + "^{commit}"], capture_output=True)
	if known.returncode != 0:
		if fetched is False:
			# A deploy's own run fetches a commit that's new by definition; a failed fetch (a
			# rate limit, the network) says nothing about it, so it's not an alarm (RAL-243).
			notes.append("couldn't judge the fork's line: the fetch failed and the mirror hasn't %s"
				% short(rec["commit"]))
		else:
			problems.append("the recorded commit %s isn't on the fork's %s" % (short(rec["commit"]), branch))
		return
	anc = subprocess.run(git + ["merge-base", "--is-ancestor", rec["commit"], "refs/heads/" + branch], capture_output=True)
	if anc.returncode != 0:
		problems.append("the recorded commit %s isn't on the fork's %s" % (short(rec["commit"]), branch))


def roster_behind(rec, notes):
	"""Connected sessions whose shim isn't the recorded one, as 'nickname@machine (shim …)'."""
	shim = setting("MARSHAL_SHIM", os.path.join(HOME, ".cargo/bin/marshal-shim"))
	cmd = shlex.split(setting("ROSTER", shlex.quote(shim) + " roster"))
	try:
		out = subprocess.run(cmd, capture_output=True, text=True, timeout=60)
		roster = json.loads(out.stdout)
		sessions = roster["sessions"]
	except (OSError, subprocess.TimeoutExpired, ValueError, KeyError, TypeError):
		notes.append("couldn't read the roster, so other machines' shims weren't checked")
		return []
	want = rec["shim_commit"]
	behind = []
	for s in sessions:
		if not (s.get("recorded") or {}).get("bound_to_connection"):
			continue   # a hook-only row has no shim of its own to judge
		declared = s.get("declared") or {}
		shim_of = declared.get("shim") or {}
		commit = str(shim_of.get("commit") or "unknown")
		version = str(shim_of.get("version") or "unknown")
		if commit == "unknown" or (want and not want.startswith(commit)):
			behind.append("%s@%s (shim %s %s)" % (s.get("nickname") or str(s.get("session_id"))[:8],
				declared.get("machine") or "?", version, commit))
	return behind


def check(state):
	problems, behind, notes = [], [], []
	record_path = setting("MARSHAL_RECORD", os.path.join(HOME, ".local/state/marshal-deployed"))
	proc = setting("PROC", "/proc")
	try:
		rec = read_record(record_path)
	except ValueError as e:
		return [str(e)], [], notes, None
	try:
		pid = daemon_pid(setting("MARSHAL_UNIT", "marshal-daemon.service"))
		running = sha256_of(os.path.join(proc, str(pid), "exe"))
		if running != rec["daemon"]:
			problems.append("the running daemon (pid %d) is %s, not the deployed %s"
				% (pid, short(running), short(rec["daemon"])))
	except (ValueError, OSError, subprocess.TimeoutExpired) as e:
		problems.append("couldn't read the running daemon: %s" % e)
	check_ancestry(rec, problems, notes, state)
	shim = setting("MARSHAL_SHIM", os.path.join(HOME, ".cargo/bin/marshal-shim"))
	try:
		installed = sha256_of(shim)
		if installed != rec["shim"]:
			problems.append("the installed shim %s is %s, not the deployed %s"
				% (shim, short(installed), short(rec["shim"])))
	except OSError as e:
		problems.append("no installed shim at %s (%s)" % (shim, e.strerror))
	others = [(p, path) for p, sha, path in running_shims(proc, os.getuid()) if sha != rec["shim"]]
	own = {shim, os.path.realpath(shim)}
	old = [p for p, path in others if path in own]
	elsewhere = ["%d from %s" % (p, path) for p, path in others if path not in own]
	if old:
		behind.append("%d marshal-shim process%s here not the deployed one (pid %s)"
			% (len(old), "" if len(old) == 1 else "es", ", ".join(str(p) for p in old)))
	if elsewhere:
		notes.append("not this Marshal's, so not judged: marshal-shim %s" % ", ".join(elsewhere))
	behind += roster_behind(rec, notes)
	return problems, behind, notes, rec


def write_status(state, status):
	os.makedirs(state, exist_ok=True)
	tmp = os.path.join(state, "status.json.tmp")
	with open(tmp, "w") as f:
		json.dump(status, f, indent=1)
		f.write("\n")
	os.replace(tmp, os.path.join(state, "status.json"))


def rally(*args):
	cmd = shlex.split(setting("RALLY", "rally")) + ["--as", TEAM] + list(args)
	return subprocess.run(cmd, capture_output=True, text=True, timeout=60)


ALARMS = {
	# kind: (state file, extra `rally inbox add` flags, opening words)
	"problems": ("alarm-problems", ["--urgent"], "Marshal isn't the deployed build: "),
	"behind": ("alarm-behind", [], "Marshal windows still on an older shim, a day after the deploy: "),
}


def alarm(state, kind, up, note):
	"""Keep one inbox item of `kind` while `up`. Returns (its record number or None, a word for the log)."""
	path = os.path.join(state, ALARMS[kind][0])
	try:
		with open(path) as f:
			held = f.read().strip()
	except OSError:
		held = ""
	if up and not held:
		out = rally("inbox", "add", "--team", TEAM, "--notice", *ALARMS[kind][1],
			"--note", (ALARMS[kind][2] + note)[:900])
		try:
			number = str(json.loads(out.stdout)["recorded"])
		except (ValueError, KeyError, TypeError):
			return None, "couldn't raise the %s item: %s" % (kind, (out.stderr.strip() or out.stdout.strip())[:200])
		with open(path + ".tmp", "w") as f:
			f.write(number + "\n")
		os.replace(path + ".tmp", path)
		return number, "raised inbox item %s" % number
	if not up and held:
		said = "let inbox item %s go (left for the operator)" % held
		if setting("CLOSE_OWN_ALARM", "1") == "1":
			out = rally("inbox", "done", held, "--note", "cleared: " + {
				"problems": "Marshal runs the deployed build again",
				"behind": "every window runs the deployed shim"}[kind])
			if out.returncode != 0:
				return held, "couldn't close inbox item %s: %s" % (held, (out.stderr.strip() or "failed")[:200])
			said = "closed inbox item %s" % held
		os.remove(path)
		return None, said
	return (held or None), ("inbox item %s still up" % held if held else "")


def main():
	now = time.time()
	state = setting("PIN_STATE", os.path.join(HOME, ".local/state/marshal-pin-check"))
	os.makedirs(state, exist_ok=True)
	problems, behind, notes, rec = check(state)
	behind_after = float(setting("BEHIND_ALARM_AFTER", "86400"))
	overdue = bool(behind) and rec is not None and now - rec["written"] > behind_after
	items, said = {}, []
	for kind, up, what in (("problems", bool(problems), problems), ("behind", overdue, behind)):
		number, word = alarm(state, kind, up, "; ".join(what))
		items[kind] = None if number is None else int(number)
		if word:
			said.append(word)
	write_status(state, {
		"at_ms": int(now * 1000),
		"ok": not problems and not behind,
		"problems": problems,
		"behind": behind,
		"behind_overdue": overdue,
		"alarms": items,
		"notes": notes,
		"record": None if rec is None else {k: rec[k] for k in ("commit", "daemon", "shim", "shim_commit")},
	})
	if problems:
		line = "marshal-pin-check: PROBLEM: " + "; ".join(problems)
		if behind:
			line += "; behind: " + "; ".join(behind)
	elif behind:
		line = "marshal-pin-check: behind the deploy%s: %s" % (" for over a day" if overdue else "", "; ".join(behind))
	else:
		line = "marshal-pin-check: ok: Marshal runs the deployed %s" % short(rec["commit"])
	print("; ".join([line] + said + notes))
	return 1 if problems or overdue else 0


if __name__ == "__main__":
	sys.exit(main())
