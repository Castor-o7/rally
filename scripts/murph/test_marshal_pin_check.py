#!/usr/bin/env python3
"""Tests for marshal_pin_check.py (RAL-241), on scratch copies only: a fake /proc, a scratch git
repository, and stand-ins for `rally` and the roster that record what they're asked. Nothing here
reads or touches the live Marshal or the live Rally inbox.

    python3 -m unittest scripts/murph/test_marshal_pin_check.py
"""

import hashlib
import json
import os
import subprocess
import sys
import tempfile
import textwrap
import time
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
SCRIPT = os.path.join(HERE, "marshal-pin-check.sh")


def git(repo, *args):
	return subprocess.run(["git", "-C", repo] + list(args), check=True, capture_output=True, text=True).stdout.strip()


class Rig:
	"""A scratch Murph: binaries, a fake /proc, a repo, a record, a roster and a rally."""

	def __init__(self, root):
		self.root = root
		self.bin = os.path.join(root, "bin")
		self.proc = os.path.join(root, "proc")
		self.state = os.path.join(root, "state")
		self.repo = os.path.join(root, "marshal")
		for d in (self.bin, self.proc):
			os.makedirs(d)
		self.daemon = self.binary("marshal-daemon", b"daemon v2")
		self.shim = self.binary("marshal-shim", b"shim v2")
		# As /proc names a window's shim once a deploy has put a new file at its path.
		self.old_shim = self.binary("marshal-shim (deleted)", b"shim v1")
		# The fork's line, and a commit that isn't on it.
		os.makedirs(self.repo)
		git(self.repo, "init", "-q", "-b", "main")
		git(self.repo, "-c", "user.name=t", "-c", "user.email=t@example.invalid", "commit", "-q", "--allow-empty", "-m", "one")
		self.on_main = git(self.repo, "rev-parse", "HEAD")
		git(self.repo, "checkout", "-q", "-b", "elsewhere")
		git(self.repo, "-c", "user.name=t", "-c", "user.email=t@example.invalid", "commit", "-q", "--allow-empty", "-m", "off")
		self.off_main = git(self.repo, "rev-parse", "HEAD")
		git(self.repo, "checkout", "-q", "main")
		self.daemon_pid = self.process(4100, self.daemon, "marshal-daemon")
		self.record_path = os.path.join(root, "marshal-deployed")
		self.write_record()
		self.roster_path = os.path.join(root, "roster.json")
		self.set_roster([])
		self.rally_log = os.path.join(root, "rally.log")
		rally = os.path.join(self.bin, "rally")
		with open(rally, "w") as f:
			f.write(textwrap.dedent("""\
				#!/usr/bin/env python3
				import json, os, sys
				log = %r
				n = sum(1 for _ in open(log)) if os.path.exists(log) else 0
				with open(log, "a") as f:
					f.write(json.dumps(sys.argv[1:]) + "\\n")
				print(json.dumps({"recorded": 9000 + n}))
				""" % self.rally_log))
		os.chmod(rally, 0o755)
		roster = os.path.join(self.bin, "roster")
		with open(roster, "w") as f:
			f.write("#!/bin/sh\ncat %s\n" % self.roster_path)
		os.chmod(roster, 0o755)

	def binary(self, name, content):
		path = os.path.join(self.bin, name)
		os.makedirs(os.path.dirname(path), exist_ok=True)
		with open(path, "wb") as f:
			f.write(content)
		return path

	@staticmethod
	def sha(path):
		with open(path, "rb") as f:
			return hashlib.sha256(f.read()).hexdigest()

	def process(self, pid, exe, cmdline):
		d = os.path.join(self.proc, str(pid))
		os.makedirs(d, exist_ok=True)
		if os.path.lexists(os.path.join(d, "exe")):
			os.remove(os.path.join(d, "exe"))
		os.symlink(exe, os.path.join(d, "exe"))
		with open(os.path.join(d, "cmdline"), "wb") as f:
			f.write(cmdline.replace(" ", "\0").encode() + b"\0")
		return pid

	def write_record(self, commit=None, daemon=None, shim=None, shim_commit=None, drop=()):
		lines = {
			"commit": "commit %s" % (commit or self.on_main),
			"daemon": "%s  marshal-daemon" % (daemon or self.sha(self.daemon)),
			"shim": "%s  marshal-shim" % (shim or self.sha(self.shim)),
			"shim-commit": "shim-commit %s" % (shim_commit or self.on_main),
		}
		with open(self.record_path, "w") as f:
			f.write("".join(v + "\n" for k, v in lines.items() if k not in drop))

	def age_record(self, seconds):
		t = time.time() - seconds
		os.utime(self.record_path, (t, t))

	def set_roster(self, sessions):
		with open(self.roster_path, "w") as f:
			json.dump({"read_at": 1, "sessions": sessions}, f)

	@staticmethod
	def session(nick, machine, commit, version="0.61.0", connected=True):
		return {"session_id": nick + "-id", "nickname": nick, "recorded": {"bound_to_connection": connected},
			"declared": {"machine": machine, "shim": {"version": version, "commit": commit}}}

	def run(self, **env):
		e = {k: v for k, v in os.environ.items() if not k.startswith(("MARSHAL_", "PIN_", "ROSTER", "RALLY", "PROC", "BEHIND", "CLOSE"))}
		e.update({
			"MARSHAL_RECORD": self.record_path, "PIN_STATE": self.state, "MARSHAL_DAEMON_PID": str(self.daemon_pid),
			"MARSHAL_SHIM": self.shim, "MARSHAL_UPSTREAM_URL": self.repo, "MARSHAL_BRANCH": "main",
			"ROSTER": os.path.join(self.bin, "roster"), "RALLY": os.path.join(self.bin, "rally"), "PROC": self.proc,
		})
		e.update(env)
		out = subprocess.run([SCRIPT], capture_output=True, text=True, env=e, timeout=60)
		with open(os.path.join(self.state, "status.json")) as f:
			status = json.load(f)
		return out, status

	def rally_calls(self):
		if not os.path.exists(self.rally_log):
			return []
		with open(self.rally_log) as f:
			return [json.loads(l) for l in f]


class PinCheck(unittest.TestCase):
	def setUp(self):
		self.tmp = tempfile.TemporaryDirectory()
		self.rig = Rig(self.tmp.name)

	def tearDown(self):
		self.tmp.cleanup()

	def test_all_as_deployed_is_ok_and_raises_nothing(self):
		self.rig.process(4200, self.rig.shim, "marshal-shim")
		self.rig.set_roster([self.rig.session("calm", "Murph", self.rig.on_main[:12])])
		out, status = self.rig.run()
		self.assertEqual(out.returncode, 0, out.stdout + out.stderr)
		self.assertIn("ok: Marshal runs the deployed", out.stdout)
		self.assertTrue(status["ok"])
		self.assertEqual((status["problems"], status["behind"]), ([], []))
		self.assertEqual(status["alarms"], {"problems": None, "behind": None})
		self.assertEqual(status["record"]["commit"], self.rig.on_main)
		self.assertEqual(self.rig.rally_calls(), [])

	def test_a_different_running_daemon_raises_one_urgent_item_closed_when_right_again(self):
		self.rig.process(self.rig.daemon_pid, self.rig.binary("upstream/marshal-daemon", b"0.60.2"), "marshal-daemon")
		out, status = self.rig.run()
		self.assertEqual(out.returncode, 1)
		self.assertIn("the running daemon (pid 4100)", status["problems"][0])
		calls = self.rig.rally_calls()
		self.assertEqual(len(calls), 1)
		self.assertEqual(calls[0][:5], ["--as", "marshal-pin-check", "inbox", "add", "--team"])
		self.assertIn("--urgent", calls[0])
		self.assertIn("--notice", calls[0])
		self.assertEqual(status["alarms"]["problems"], 9000)
		# Still wrong: no second item.
		out, status = self.rig.run()
		self.assertEqual(len(self.rig.rally_calls()), 1)
		self.assertIn("inbox item 9000 still up", out.stdout)
		# Right again: that item, and only it, is closed.
		self.rig.process(self.rig.daemon_pid, self.rig.daemon, "marshal-daemon")
		out, status = self.rig.run()
		self.assertEqual(out.returncode, 0, out.stdout)
		self.assertEqual(self.rig.rally_calls()[1][:5], ["--as", "marshal-pin-check", "inbox", "done", "9000"])
		self.assertEqual(status["alarms"]["problems"], None)
		self.assertFalse(os.path.exists(os.path.join(self.rig.state, "alarm-problems")))
		self.rig.run()
		self.assertEqual(len(self.rig.rally_calls()), 2, "nothing more once it's clear")

	def test_an_installed_shim_other_than_the_record_is_a_problem(self):
		self.rig.write_record(shim="0" * 64)
		out, status = self.rig.run()
		self.assertEqual(out.returncode, 1)
		self.assertTrue(any("the installed shim" in p for p in status["problems"]), status)

	def test_the_commit_must_be_on_the_forks_line(self):
		self.rig.write_record(commit=self.rig.off_main)
		out, status = self.rig.run()
		self.assertTrue(any("isn't on the fork's main" in p for p in status["problems"]), status)
		self.rig.write_record(commit="1234567" * 5 + "12345")
		out, status = self.rig.run()
		self.assertTrue(any("isn't on the fork's main" in p for p in status["problems"]), status)

	def test_it_fetches_into_its_own_mirror_never_a_checkout(self):
		# RAL-243: the fork's line is read from a bare mirror under the check's state, so a
		# working checkout (~/src/marshal, which teams use) is never fetched into or locked.
		refs_before = git(self.rig.repo, "for-each-ref")
		out, status = self.rig.run()
		self.assertEqual(out.returncode, 0, out.stdout)
		mirror = os.path.join(self.rig.state, "marshal.git")
		self.assertEqual(git(mirror, "rev-parse", "--is-bare-repository"), "true")
		self.assertEqual(git(mirror, "rev-parse", "refs/heads/main"), self.rig.on_main)
		self.assertEqual(git(self.rig.repo, "for-each-ref"), refs_before)
		self.assertFalse(os.path.exists(os.path.join(self.rig.repo, ".git", "FETCH_HEAD")))

	def test_a_failed_fetch_is_noted_and_the_last_fetch_used(self):
		self.rig.run()
		out, status = self.rig.run(MARSHAL_UPSTREAM_URL=os.path.join(self.rig.root, "nowhere"))
		self.assertEqual(out.returncode, 0, out.stdout)
		self.assertTrue(status["ok"], status)
		self.assertIn("couldn't fetch", status["notes"][0])

	def test_a_failed_fetch_with_an_empty_mirror_is_a_note_not_an_alarm(self):
		# The deploy's own run checks a new commit: a fetch refused by a rate limit mustn't say
		# Marshal isn't the fork's build.
		out, status = self.rig.run(MARSHAL_UPSTREAM_URL=os.path.join(self.rig.root, "nowhere"))
		self.assertEqual(out.returncode, 0, out.stdout)
		self.assertEqual(status["problems"], [])
		self.assertTrue(any("couldn't judge the fork's line" in n for n in status["notes"]), status)
		self.assertEqual(self.rig.rally_calls(), [])

	def test_a_fetch_that_succeeds_without_the_commit_is_a_problem(self):
		self.rig.write_record(commit="1234567" * 5 + "12345")
		out, status = self.rig.run()
		self.assertEqual(out.returncode, 1)
		self.assertEqual(status["notes"], [])
		self.assertIn("isn't on the fork's main", status["problems"][0])
		self.assertEqual(len(self.rig.rally_calls()), 1)

	def test_no_record_or_a_short_one_is_a_problem(self):
		os.remove(self.rig.record_path)
		out, status = self.rig.run()
		self.assertEqual(out.returncode, 1)
		self.assertIn("no deploy record", status["problems"][0])
		self.assertIsNone(status["record"])
		self.rig.write_record(drop=("shim",))
		out, status = self.rig.run()
		self.assertIn("has no shim", status["problems"][0])

	def test_a_restart_with_the_same_binary_is_fine(self):
		# lucid-stag's retraction: the record may be older than the daemon's start.
		self.rig.age_record(3 * 86400)
		out, status = self.rig.run()
		self.assertEqual(out.returncode, 0, out.stdout)
		self.assertTrue(status["ok"])

	def test_old_running_shims_are_behind_and_alarm_only_once_the_deploy_is_a_day_old(self):
		self.rig.process(4300, self.rig.old_shim, "marshal-shim")
		self.rig.process(4301, self.rig.shim, "marshal-shim claude-hook wait")
		self.rig.set_roster([
			self.rig.session("calm", "Murph", "unknown", version="unknown"),
			self.rig.session("trusty", "a1.local", "6b9bf011706a"),
			self.rig.session("current", "a1.local", self.rig.on_main[:12]),
			self.rig.session("codex", "Murph", "unknown", connected=False),
		])
		out, status = self.rig.run()
		self.assertEqual(out.returncode, 0, out.stdout)
		self.assertFalse(status["ok"])
		self.assertFalse(status["behind_overdue"])
		self.assertEqual(status["behind"], [
			"1 marshal-shim process here not the deployed one (pid 4300)",
			"calm@Murph (shim unknown unknown)",
			"trusty@a1.local (shim 0.61.0 6b9bf011706a)",
		])
		self.assertEqual(self.rig.rally_calls(), [], "behind, but the deploy is new: no item")
		# A day on: one item, not urgent, naming the windows; the problems item is untouched.
		self.rig.age_record(86400 + 60)
		out, status = self.rig.run()
		self.assertEqual(out.returncode, 1)
		calls = self.rig.rally_calls()
		self.assertEqual(len(calls), 1)
		self.assertNotIn("--urgent", calls[0])
		note = calls[0][calls[0].index("--note") + 1]
		self.assertIn("calm@Murph", note)
		self.assertIn("trusty@a1.local", note)
		self.assertEqual(status["alarms"], {"problems": None, "behind": 9000})
		# The windows reconnect: that item closes.
		self.rig.process(4300, self.rig.shim, "marshal-shim")
		self.rig.set_roster([self.rig.session("calm", "Murph", self.rig.on_main[:12])])
		out, status = self.rig.run()
		self.assertEqual(out.returncode, 0, out.stdout)
		self.assertEqual(self.rig.rally_calls()[1][2:5], ["inbox", "done", "9000"])
		self.assertTrue(status["ok"])

	def test_a_shim_started_from_elsewhere_is_noted_not_behind(self):
		# 2026-12-30: a test run of the Marshal that Rally ships raised the "older shim" item (RAL-308).
		self.rig.age_record(86400 + 60)
		theirs = self.rig.binary("rally-0.1.0/marshal/marshal-shim", b"shim of a shipped Marshal")
		self.rig.process(4310, theirs, "marshal-shim claude-hook wait")
		out, status = self.rig.run()
		self.assertEqual(out.returncode, 0, out.stdout)
		self.assertTrue(status["ok"])
		self.assertEqual(status["behind"], [])
		self.assertEqual(self.rig.rally_calls(), [])
		self.assertEqual(status["notes"], ["not this Marshal's, so not judged: marshal-shim 4310 from %s" % theirs])
		# Once it joins this Marshal, the roster shows it whatever its path.
		self.rig.set_roster([self.rig.session("guest", "Murph", "6b9bf011706a")])
		out, status = self.rig.run()
		self.assertEqual(status["behind"], ["guest@Murph (shim 0.61.0 6b9bf011706a)"])
		self.assertEqual(status["alarms"], {"problems": None, "behind": 9000})
		# A window of this Marshal's own beside it is still named, and it alone.
		self.rig.set_roster([])
		self.rig.process(4300, self.rig.old_shim, "marshal-shim")
		out, status = self.rig.run()
		self.assertEqual(status["behind"], ["1 marshal-shim process here not the deployed one (pid 4300)"])

	def test_the_two_items_are_raised_and_cleared_on_their_own(self):
		self.rig.age_record(86400 + 60)
		self.rig.process(4300, self.rig.old_shim, "marshal-shim")
		self.rig.write_record(shim="0" * 64)
		self.rig.age_record(86400 + 60)
		out, status = self.rig.run()
		self.assertEqual(status["alarms"], {"problems": 9000, "behind": 9001})
		self.rig.write_record()   # the installed shim is right; record new, so behind isn't overdue either
		out, status = self.rig.run()
		dones = [c[4] for c in self.rig.rally_calls() if c[3] == "done"]
		self.assertEqual(sorted(dones), ["9000", "9001"])
		self.rig.write_record()
		self.rig.age_record(86400 + 60)
		out, status = self.rig.run()
		self.assertEqual(status["alarms"], {"problems": None, "behind": 9004})

	def test_with_close_own_alarm_off_the_item_is_left_for_the_operator(self):
		self.rig.write_record(shim="0" * 64)
		self.rig.run()
		self.rig.write_record()
		out, status = self.rig.run(CLOSE_OWN_ALARM="0")
		self.assertEqual([c[3] for c in self.rig.rally_calls()], ["add"])
		self.assertIn("left for the operator", out.stdout)
		self.assertFalse(os.path.exists(os.path.join(self.rig.state, "alarm-problems")))

	def test_an_unreadable_roster_is_noted_not_an_alarm(self):
		with open(self.rig.roster_path, "w") as f:
			f.write("Error: couldn't reach the daemon")
		out, status = self.rig.run()
		self.assertEqual(out.returncode, 0, out.stdout)
		self.assertIn("couldn't read the roster", status["notes"][0])

	def test_a_raise_that_fails_is_said_and_tried_again_next_run(self):
		self.rig.write_record(shim="0" * 64)
		out, status = self.rig.run(RALLY="/bin/false")
		self.assertIn("couldn't raise the problems item", out.stdout)
		self.assertIsNone(status["alarms"]["problems"])
		out, status = self.rig.run()
		self.assertEqual(status["alarms"]["problems"], 9000)


if __name__ == "__main__":
	unittest.main()
