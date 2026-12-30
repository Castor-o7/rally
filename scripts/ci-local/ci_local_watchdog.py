#!/usr/bin/env python3
"""ci-local-watchdog (RAL-259): is the local CI runner on Murph up, polling, and getting through
its queue?

Since 12-21 the local runner's statuses are what lets a pull request merge on rally and marshal,
so a runner that stops, or keeps running but stops getting anywhere, holds every merge, and only
a cockpit lamp showed it. This reads; it never restarts or changes the runner. Each run, from
ci-local-watchdog.timer, it checks:

  - the unit (ci-local.service) is active;
  - the runner's heartbeat (CI_LOCAL_HEARTBEAT, which ci_local.py writes by rename at the end of
    every poll, with when the next poll is due) is there, and that poll isn't more than STALE_AFTER
    seconds overdue;
  - no line has stopped moving: jobs wait in it, none in it is running, and none in it has started
    or ended for STALL_LIMIT seconds. A line is one repository's one job, since those run one at a
    time: on 12-21 marshal main's one-second dependency-audit ran while its check starved from 10:53
    to past 11:16. A long line that moves is no problem, however long one job in it has waited: on
    12-30 this raised an urgent item for a check 47 minutes in line, two minutes before it started
    (RAL-300);
  - no running job is more than OVER_LIMIT seconds past its own time limit, which should have ended it.

Any of those is a problem. While there is one it keeps ONE urgent action in the operator's Rally
inbox, raised under the team ci-local-watchdog and closed by this check, and only by it, when the
problems clear; its record number is kept in STATE/alarm.json, so it's never raised twice. It
tells the watchman too, through Marshal, once when the item goes up and once when it clears. The
watchman is found at run time as `rally digest` finds it: the designated name (`rally
designation`), followed through the open rally's `--succeeds` session records to a nickname on
Marshal's roster (`rally roster`), since nicknames change at every restart. The item never depends
on that: when no watchman resolves, or the message fails, the item's note says so. It never touches
the runner's own token alarm (TokenAlarm in ci_local.py). A raise, close or message that fails is
said in the output and tried again on the next run.

It writes STATE/status.json each run, in marshal-pin-check's shape, for the lamplighter's health
report, prints one line, and exits 1 while the item is up, else 0.

Settings (environment), each with its default on Murph:
  CI_LOCAL_UNIT       ci-local.service (a user unit)
  CI_LOCAL_HEARTBEAT  ~/.cache/ci/heartbeat.json
  WATCHDOG_STATE      ~/.local/state/ci-local-watchdog
  STALE_AFTER         300: seconds a due poll may be late
  STALL_LIMIT         2700: seconds a line may go with jobs waiting and nothing running, started
                      or ended (a check takes about 6 minutes)
  OVER_LIMIT          600: seconds a job may still run after its own time limit
  SYSTEMCTL           "systemctl --user"
  RALLY               rally
  TELL                "marshal-shim tell"
  WATCHMAN            unset: found from Rally as above; set, an override: who TELL messages
  CLOSE_OWN_ALARM     1
"""

import json
import os
import shlex
import subprocess
import sys
import time

TEAM = "ci-local-watchdog"
HOME = os.path.expanduser("~")


def setting(name, default):
	value = os.environ.get(name)
	return default if value is None else value


def clock(t):
	return time.strftime("%H:%M", time.localtime(t))


def unit_state(unit):
	"""The unit's ActiveState as systemd says it, such as 'active' or 'failed'."""
	cmd = shlex.split(setting("SYSTEMCTL", "systemctl --user")) + ["is-active", unit]
	try:
		out = subprocess.run(cmd, capture_output=True, text=True, timeout=20)
	except (OSError, subprocess.TimeoutExpired) as e:
		return "unknown (%s)" % e
	return out.stdout.strip() or "unknown"


def check(now):
	"""(problems, the heartbeat as read or None)."""
	problems = []
	unit = setting("CI_LOCAL_UNIT", "ci-local.service")
	state = unit_state(unit)
	if state != "active":
		problems.append("%s isn't running (%s)" % (unit, state))
	path = setting("CI_LOCAL_HEARTBEAT", os.path.join(HOME, ".cache/ci/heartbeat.json"))
	try:
		with open(path) as f:
			beat = json.load(f)
		due = float(beat["next_poll_at"])
	except (OSError, ValueError, KeyError, TypeError) as e:
		problems.append("no heartbeat it can read at %s (%s)" % (path, getattr(e, "strerror", None) or e))
		return problems, None
	late = now - due
	if late > float(setting("STALE_AFTER", "300")):
		problems.append("the runner has stopped polling: its last poll was at %s and the next was due at %s"
			% (clock(float(beat.get("at", 0))), clock(due)))
		return problems, beat   # a stuck poller's queue says nothing new
	if "stalled" not in beat or "running" not in beat:
		problems.append("the heartbeat doesn't say which lines move: the runner is older than this check (RAL-300)")
		return problems, beat
	line = beat["stalled"]
	if line and now - float(line["since"]) > float(setting("STALL_LIMIT", "2700")):
		still = (now - float(line["since"])) // 60
		if line.get("job"):
			problems.append("nothing in %s's %s line has started or ended for %d min, and none is running; "
				"%d waiting, first %s (%s)" % (line["head"].split("@")[0], line["job"], still,
					line["waiting"], line["head"], line["ref"]))
		else:
			problems.append("%s (%s) was found %d min ago and its jobs aren't listed yet"
				% (line["head"], line["ref"], still))
	for job in beat["running"]:
		over = now - float(job["since"]) - float(job["limit"])
		if over > float(setting("OVER_LIMIT", "600")):
			problems.append("job %s of %s (%s) is still running %d min past its %d min limit"
				% (job["job"], job["head"], job["ref"], over // 60, float(job["limit"]) // 60))
	return problems, beat


def run(cmd):
	try:
		out = subprocess.run(cmd, capture_output=True, text=True, timeout=60)
	except (OSError, subprocess.TimeoutExpired) as e:
		return None, str(e)
	if out.returncode != 0:
		return None, (out.stderr.strip() or out.stdout.strip() or "exit %d" % out.returncode)[:200]
	return out.stdout, None


def rally(*args):
	return run(shlex.split(setting("RALLY", "rally")) + ["--as", TEAM] + list(args))


def read_json(*args):
	out, err = run(shlex.split(setting("RALLY", "rally")) + list(args))
	if out is None:
		raise ValueError("`rally %s`: %s" % (" ".join(args), err))
	try:
		return json.loads(out)
	except ValueError:
		raise ValueError("`rally %s` didn't print JSON" % " ".join(args))


def find_watchman():
	"""(the nickname to tell, or None, and how it was found or why not)."""
	who = setting("WATCHMAN", "")
	if who:
		return who, "WATCHMAN=%s" % who
	try:
		designation = read_json("designation")
		names = [w["name"] for w in designation.get("watchmen") or [] if w.get("name")]
		if not names:
			return None, "no watchman is designated"
		rallies = read_json("rallies")
		succeeds = {}      # old nickname -> its confirmed restart, the newest record winning
		for rec in sorted((rallies.get("open") or {}).get("sessions") or [], key=lambda r: r.get("seq", 0)):
			if rec.get("succeeds") and not rec.get("remove"):
				succeeds[rec["succeeds"]] = rec["session"]
		on_roster = {r.get("nickname") for r in read_json("roster").get("sessions") or []}
	except (ValueError, KeyError, TypeError, AttributeError) as e:
		return None, "couldn't find the watchman: %s" % e
	for name in names:
		chain = [name]
		while chain[-1] in succeeds and succeeds[chain[-1]] not in chain:
			chain.append(succeeds[chain[-1]])
		if chain[-1] in on_roster:
			return chain[-1], " -> ".join(chain)
	return None, "the watchman (%s) isn't on Marshal's roster" % ", ".join(names)


def tell(message):
	"""(whether it was sent, words for the log and the item's note)."""
	who, how = find_watchman()
	if who is None:
		return False, "didn't tell the watchman: %s" % how
	out, err = run(shlex.split(setting("TELL", "marshal-shim tell")) + [who, message])
	if out is None:
		return False, "couldn't tell the watchman %s: %s" % (who, err)
	return True, "told the watchman %s (%s)" % (who, how)


def read_alarm(path):
	try:
		with open(path) as f:
			held = json.load(f)
		return {"item": held.get("item"), "told": bool(held.get("told")), "told_note": held.get("told_note")}
	except (OSError, ValueError, AttributeError):
		return {"item": None, "told": False, "told_note": None}


def keep_alarm(path, held):
	with open(path + ".tmp", "w") as f:
		json.dump(held, f)
	os.replace(path + ".tmp", path)


def alarm(state, problems):
	"""Keeps one inbox item while there are problems, and tells the watchman when it goes up and
	when it clears. Returns (the item's record number or None, words for the log)."""
	path = os.path.join(state, "alarm.json")
	held = read_alarm(path)
	said = []
	if problems:
		what = "; ".join(problems)
		if not held["told"]:
			# Before the raise, so the item can say whether the watchman heard.
			held["told"], held["told_note"] = tell("ci-local-watchdog: the local CI runner is stuck, "
				"and an urgent item is in the operator's inbox: %s" % what)
			said.append(held["told_note"])
		if held["item"] is None:
			out, err = rally("inbox", "add", "--team", TEAM, "--action", "--urgent",
				"--note", ("ci-local is stuck, so no local/* check runs and nothing merges: %s (%s)"
					% (what, held.get("told_note") or "the watchman was told"))[:900],
				"--ask", "systemctl --user status ci-local; journalctl --user -u ci-local -n 50; "
					"then systemctl --user restart ci-local. This check closes the item itself once it clears")
			try:
				held["item"] = int(json.loads(out)["recorded"])
				said.append("raised inbox item %d" % held["item"])
			except (TypeError, ValueError, KeyError):
				said.append("couldn't raise the inbox item: %s" % (err or (out or "").strip()[:200]))
		else:
			said.append("inbox item %d still up" % held["item"])
	else:
		if held["item"] is not None:
			if setting("CLOSE_OWN_ALARM", "1") == "1":
				out, err = rally("inbox", "done", str(held["item"]), "--note",
					"cleared: ci-local is running and polling, and its queue is moving")
				if out is None:
					said.append("couldn't close inbox item %d: %s" % (held["item"], err))
				else:
					said.append("closed inbox item %d" % held["item"])
					held["item"] = None
			else:
				said.append("let inbox item %d go (left for the operator)" % held["item"])
				held["item"] = None
		if held["told"]:
			ok, word = tell("ci-local-watchdog: cleared: the local CI runner is running and polling, "
				"and its queue is moving")
			held["told"] = not ok
			said.append(word)
	if held["item"] is None and not held["told"]:
		try:
			os.remove(path)
		except FileNotFoundError:
			pass
	else:
		keep_alarm(path, held)
	return held["item"], said


def write_status(state, status):
	tmp = os.path.join(state, "status.json.tmp")
	with open(tmp, "w") as f:
		json.dump(status, f, indent=1)
		f.write("\n")
	os.replace(tmp, os.path.join(state, "status.json"))


def main():
	now = time.time()
	state = setting("WATCHDOG_STATE", os.path.join(HOME, ".local/state/ci-local-watchdog"))
	os.makedirs(state, exist_ok=True)
	problems, beat = check(now)
	item, said = alarm(state, problems)
	write_status(state, {
		"at_ms": int(now * 1000),
		"ok": not problems,
		"problems": problems,
		"alarms": {"stuck": item},
		"heartbeat": beat,
	})
	if problems:
		line = "ci-local-watchdog: PROBLEM: " + "; ".join(problems)
	else:
		line = "ci-local-watchdog: ok: polling, %d job(s) queued" % int(beat.get("queued", 0))
	print("; ".join([line] + said))
	return 1 if item is not None or problems else 0


if __name__ == "__main__":
	sys.exit(main())
