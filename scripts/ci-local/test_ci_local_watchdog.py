#!/usr/bin/env python3
"""Tests for ci_local_watchdog.py (RAL-259), on scratch copies only: a scratch heartbeat and state,
and stand-ins for `systemctl`, `rally` and `marshal-shim tell` that record what they're asked.
Nothing here reads the live runner or writes to the live Rally inbox or Marshal.

    python3 -m unittest discover -s scripts/ci-local
"""

import json
import os
import subprocess
import sys
import tempfile
import textwrap
import time
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
SCRIPT = os.path.join(HERE, "ci_local_watchdog.py")
HEAD = "rally@" + "b" * 40


class Rig:
	"""A scratch Murph: the runner's unit state, its heartbeat, a rally and a tell."""

	def __init__(self, root):
		self.root = root
		self.bin = os.path.join(root, "bin")
		self.state = os.path.join(root, "state")
		os.makedirs(self.bin)
		self.unit_file = os.path.join(root, "unit-state")
		self.heartbeat = os.path.join(root, "heartbeat.json")
		self.rally_log = os.path.join(root, "rally.log")
		self.tell_log = os.path.join(root, "tell.log")
		self.rally_fails = os.path.join(root, "rally-fails")
		self.set_unit("active")
		self.beat()
		self.script("systemctl", """\
			#!/bin/sh
			# Asked `systemctl --user is-active <unit>`: says the scratch state, exits as systemd does.
			s=$(cat %s); echo "$s"; [ "$s" = active ]
			""" % self.unit_file)
		# What Rally says of the watchman: lucid-stag is designated, and seafaring-springbok, a
		# confirmed restart of it (12-21, record 7184), is the one on the roster.
		self.read("designation", {"watchmen": [{"name": "lucid-stag", "scope": "all", "seq": 5756}]})
		self.read("rallies", {"open": {"sessions": [
			{"seq": 7100, "session": "lucid-stag", "remove": False, "succeeds": "mellow-weevil"},
			{"seq": 7184, "session": "seafaring-springbok", "remove": False, "succeeds": "lucid-stag"},
			{"seq": 7186, "session": "magenta-wrasse", "remove": False, "succeeds": "soaring-oasis"},
		]}})
		self.read("roster", {"sessions": [{"nickname": "seafaring-springbok"}, {"nickname": "magenta-wrasse"}]})
		self.script("rally", """\
			#!/usr/bin/env python3
			import json, os, sys
			log = %r
			if os.path.exists(%r):
				print("rally: the service couldn't be reached", file=sys.stderr)
				sys.exit(1)
			if sys.argv[1] in ("designation", "rallies", "roster"):
				print(open(os.path.join(%r, "read-" + sys.argv[1] + ".json")).read())
				sys.exit(0)
			n = sum(1 for _ in open(log)) if os.path.exists(log) else 0
			with open(log, "a") as f:
				f.write(json.dumps(sys.argv[1:]) + "\\n")
			print(json.dumps({"recorded": 9000 + n}))
			""" % (self.rally_log, self.rally_fails, self.root))
		self.script("tell", """\
			#!/usr/bin/env python3
			import json, sys
			with open(%r, "a") as f:
				f.write(json.dumps(sys.argv[1:]) + "\\n")
			""" % self.tell_log)

	def script(self, name, body):
		path = os.path.join(self.bin, name)
		with open(path, "w") as f:
			f.write(textwrap.dedent(body))
		os.chmod(path, 0o755)

	def read(self, what, answer):
		with open(os.path.join(self.root, "read-%s.json" % what), "w") as f:
			json.dump(answer, f)

	def set_unit(self, state):
		with open(self.unit_file, "w") as f:
			f.write(state + "\n")

	def beat(self, ago=10, due_in=50, queued_for=None, job="check", stalled_for=None, running_for=None,
			limit=2400, old=False):
		"""A heartbeat written `ago` seconds back, its next poll due `due_in` from now, and a job
		queued `queued_for` seconds, if given (job None: a head whose jobs aren't listed yet). Its line
		has stood still `stalled_for` seconds, if given, and a job has run `running_for` seconds of its
		`limit`, if given. `old`: from a runner older than RAL-300."""
		now = time.time()
		oldest = None if queued_for is None else {"head": HEAD, "job": job, "ref": "pull/7",
			"since": int(now - queued_for)}
		with open(self.heartbeat, "w") as f:
			beat = {"at": int(now - ago), "next_poll_at": int(now + due_in), "pid": 1,
				"heads": 0 if oldest is None else 1, "queued": 0 if oldest is None else 1,
				"oldest_queued": oldest}
			if not old:
				beat["stalled"] = None if stalled_for is None else {"head": HEAD, "job": job, "ref": "pull/7",
					"since": int(now - stalled_for), "waiting": 3}
				beat["running"] = [] if running_for is None else [{"head": HEAD, "job": job, "ref": "pull/7",
					"since": int(now - running_for), "limit": limit}]
			json.dump(beat, f)

	def run(self, **env):
		base = {k: v for k, v in os.environ.items()
			if k not in ("CI_LOCAL_UNIT", "CI_LOCAL_HEARTBEAT", "WATCHDOG_STATE", "STALE_AFTER",
				"STALL_LIMIT", "OVER_LIMIT", "SYSTEMCTL", "RALLY", "TELL", "WATCHMAN", "CLOSE_OWN_ALARM")}
		base.update({
			"CI_LOCAL_HEARTBEAT": self.heartbeat,
			"WATCHDOG_STATE": self.state,
			"SYSTEMCTL": os.path.join(self.bin, "systemctl") + " --user",
			"RALLY": os.path.join(self.bin, "rally"),
			"TELL": os.path.join(self.bin, "tell"),
		})
		base.update(env)
		out = subprocess.run([sys.executable, "-I", SCRIPT], env=base, capture_output=True, text=True, timeout=60)
		return out

	def calls(self, log):
		if not os.path.exists(log):
			return []
		with open(log) as f:
			return [json.loads(line) for line in f]

	def rally_calls(self):
		return self.calls(self.rally_log)

	def tells(self):
		return self.calls(self.tell_log)

	def status(self):
		with open(os.path.join(self.state, "status.json")) as f:
			return json.load(f)


class WatchdogTests(unittest.TestCase):
	def setUp(self):
		self.tmp = tempfile.TemporaryDirectory()
		self.addCleanup(self.tmp.cleanup)
		self.rig = Rig(self.tmp.name)

	def go(self, code, **env):
		out = self.rig.run(**env)
		self.assertEqual(out.returncode, code, out.stdout + out.stderr)
		return out.stdout

	def adds(self):
		return [c for c in self.rig.rally_calls() if c[2:4] == ["inbox", "add"]]

	def test_a_healthy_runner_raises_and_tells_nothing(self):
		said = self.go(0)
		self.assertIn("ci-local-watchdog: ok: polling, 0 job(s) queued", said)
		self.assertEqual(self.rig.rally_calls(), [])
		self.assertEqual(self.rig.tells(), [])
		status = self.rig.status()
		self.assertTrue(status["ok"])
		self.assertEqual(status["problems"], [])
		self.assertEqual(status["alarms"], {"stuck": None})
		self.assertFalse(os.path.exists(os.path.join(self.rig.state, "alarm.json")))

	def test_a_stopped_unit_raises_one_urgent_item_and_tells_the_watchman_once(self):
		self.rig.set_unit("failed")
		said = self.go(1)
		self.assertIn("ci-local.service isn't running (failed)", said)
		self.assertIn("raised inbox item 9000", said)
		[add] = self.adds()
		self.assertEqual(add[:2], ["--as", "ci-local-watchdog"])
		self.assertIn("--urgent", add)
		self.assertIn("--action", add)
		self.assertEqual(add[add.index("--team") + 1], "ci-local-watchdog")
		self.assertIn("ci-local.service isn't running (failed)", add[add.index("--note") + 1])
		[told] = self.rig.tells()
		self.assertEqual(told[0], "seafaring-springbok", "the designated lucid-stag's confirmed restart")
		self.assertIn("isn't running", told[1])
		self.assertIn("urgent item is in the operator's inbox", told[1])
		self.assertIn("told the watchman seafaring-springbok (lucid-stag -> seafaring-springbok)",
			add[add.index("--note") + 1])
		self.assertEqual(self.rig.status()["alarms"], {"stuck": 9000})
		# Still stopped, later runs: nothing raised or told again.
		for _ in range(2):
			self.assertIn("inbox item 9000 still up", self.go(1))
		self.assertEqual(len(self.adds()), 1)
		self.assertEqual(len(self.rig.tells()), 1)

	def test_a_runner_that_stopped_polling_is_stuck(self):
		self.rig.beat(ago=900, due_in=-840)     # its next poll was due 14 minutes ago
		said = self.go(1)
		self.assertIn("the runner has stopped polling", said)
		self.assertEqual(len(self.adds()), 1)

	def test_a_poll_a_little_late_is_not_stuck(self):
		self.rig.beat(ago=200, due_in=-140)     # inside STALE_AFTER's 5 minutes
		self.go(0)
		self.assertEqual(self.adds(), [])

	def test_a_long_backoff_is_not_stuck(self):
		# A rate-limit backoff: the last beat was 20 minutes ago, but it said the next poll is
		# due in 10 more.
		self.rig.beat(ago=1200, due_in=600)
		self.go(0)
		self.assertEqual(self.adds(), [])

	def test_no_heartbeat_is_a_problem(self):
		os.remove(self.rig.heartbeat)
		said = self.go(1)
		self.assertIn("no heartbeat it can read", said)
		self.assertEqual(len(self.adds()), 1)

	def test_a_line_that_stands_still_is_stuck(self):
		# 12-21: marshal main's one-second dependency-audit ran while its check waited from 10:53 to
		# past 11:16. The heartbeat names the check's line, whatever other lines did.
		self.rig.beat(queued_for=60 * 60, stalled_for=50 * 60)
		said = self.go(1)
		self.assertIn("nothing in rally's check line has started or ended for 50 min, and none is running; "
			"3 waiting, first " + HEAD + " (pull/7)", said)
		[add] = self.adds()
		self.assertIn("rally's check line", add[add.index("--note") + 1])

	def test_a_long_line_that_moves_is_not_stuck(self):
		# 12-30: a check 47 minutes in line, with others passing ahead of it, raised an urgent item.
		self.rig.beat(queued_for=47 * 60, running_for=3 * 60)
		self.assertIn("1 job(s) queued", self.go(0))
		self.rig.beat(queued_for=3 * 3600, stalled_for=60)     # between two jobs
		self.go(0)
		self.assertEqual(self.adds(), [])
		self.assertEqual(self.rig.tells(), [])

	def test_a_head_whose_jobs_are_not_listed_yet_counts_too(self):
		self.rig.beat(queued_for=50 * 60, stalled_for=50 * 60, job=None)
		self.assertIn(HEAD + " (pull/7) was found 50 min ago and its jobs aren't listed yet", self.go(1))

	def test_a_job_past_its_time_limit_is_stuck(self):
		self.rig.beat(running_for=45 * 60, limit=40 * 60)      # inside OVER_LIMIT's 10 minutes
		self.go(0)
		self.rig.beat(running_for=55 * 60, limit=40 * 60)
		self.assertIn("job check of " + HEAD + " (pull/7) is still running 15 min past its 40 min limit", self.go(1))
		self.assertEqual(len(self.adds()), 1)

	def test_the_limits_are_settings(self):
		self.rig.beat(stalled_for=50 * 60, running_for=55 * 60, limit=40 * 60)
		self.go(0, STALL_LIMIT="3600", OVER_LIMIT="1800")

	def test_an_older_runner_s_heartbeat_is_said_not_passed(self):
		self.rig.beat(old=True)
		self.assertIn("the runner is older than this check", self.go(1))

	def test_it_closes_its_own_item_and_tells_the_watchman_when_it_clears(self):
		self.rig.set_unit("inactive")
		self.go(1)
		self.rig.set_unit("active")
		said = self.go(0)
		self.assertIn("closed inbox item 9000", said)
		done = [c for c in self.rig.rally_calls() if c[2:4] == ["inbox", "done"]]
		self.assertEqual(len(done), 1)
		self.assertEqual(done[0][4], "9000")
		self.assertTrue(done[0][done[0].index("--note") + 1].startswith("cleared: "))
		tells = self.rig.tells()
		self.assertEqual(len(tells), 2)
		self.assertIn("cleared", tells[1][1])
		self.assertFalse(os.path.exists(os.path.join(self.rig.state, "alarm.json")))
		# Healthy again: nothing more is said or closed.
		self.go(0)
		self.assertEqual(len(self.rig.rally_calls()), 2)
		self.assertEqual(len(self.rig.tells()), 2)
		# And a new outage is a new item.
		self.rig.set_unit("failed")
		self.go(1)
		self.assertEqual(len(self.adds()), 2)

	def test_a_raise_rally_cant_take_is_tried_again_next_run(self):
		self.rig.set_unit("failed")
		open(self.rig.rally_fails, "w").close()
		said = self.go(1)
		self.assertIn("couldn't raise the inbox item", said)
		# Rally down: who the watchman is can't be read either, so nobody is told yet.
		self.assertIn("didn't tell the watchman: couldn't find the watchman", said)
		self.assertEqual(self.rig.tells(), [])
		os.remove(self.rig.rally_fails)
		self.assertIn("raised inbox item", self.go(1))
		self.assertEqual(len(self.adds()), 1)
		self.assertEqual(len(self.rig.tells()), 1)
		self.go(1)
		self.assertEqual(len(self.adds()), 1)
		self.assertEqual(len(self.rig.tells()), 1, "told once per outage")

	def test_a_watchman_off_the_roster_is_said_in_the_item(self):
		self.rig.read("roster", {"sessions": [{"nickname": "magenta-wrasse"}]})
		self.rig.set_unit("failed")
		self.go(1)
		self.assertEqual(self.rig.tells(), [])
		[add] = self.adds()
		self.assertIn("didn't tell the watchman: the watchman (lucid-stag) isn't on Marshal's roster",
			add[add.index("--note") + 1])
		# It comes back: told on the next run, and the item isn't raised again.
		self.rig.read("roster", {"sessions": [{"nickname": "seafaring-springbok"}]})
		self.go(1)
		self.assertEqual([t[0] for t in self.rig.tells()], ["seafaring-springbok"])
		self.assertEqual(len(self.adds()), 1)

	def test_no_designation_is_said_in_the_item(self):
		self.rig.read("designation", {"watchmen": []})
		self.rig.set_unit("failed")
		self.go(1)
		[add] = self.adds()
		self.assertIn("didn't tell the watchman: no watchman is designated", add[add.index("--note") + 1])

	def test_a_tell_that_fails_is_said_in_the_item(self):
		self.rig.script("tell", "#!/bin/sh\necho 'marshal: no such session' >&2; exit 1\n")
		self.rig.set_unit("failed")
		self.go(1)
		[add] = self.adds()
		self.assertIn("couldn't tell the watchman seafaring-springbok: marshal: no such session",
			add[add.index("--note") + 1])

	def test_watchman_overrides_rally(self):
		self.rig.set_unit("failed")
		self.go(1, WATCHMAN="josh@example.invalid")
		self.assertEqual([t[0] for t in self.rig.tells()], ["josh@example.invalid"])

	def test_it_never_closes_an_item_it_did_not_raise(self):
		# The runner's own token alarm lives elsewhere; the watchdog's state has no item.
		self.go(0, CLOSE_OWN_ALARM="1")
		self.assertEqual(self.rig.rally_calls(), [])

	def test_close_own_alarm_0_leaves_the_item_for_the_operator(self):
		self.rig.set_unit("failed")
		self.go(1)
		self.rig.set_unit("active")
		self.assertIn("let inbox item 9000 go", self.go(0, CLOSE_OWN_ALARM="0"))
		self.assertEqual([c for c in self.rig.rally_calls() if c[2:4] == ["inbox", "done"]], [])


if __name__ == "__main__":
	unittest.main()
