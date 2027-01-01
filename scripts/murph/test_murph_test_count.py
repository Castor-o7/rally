"""RAL-377: Murph's test limit counts everything a test starts. Scratch folders and this test's own
short-lived programs only; nothing here touches the real slots or the learned peaks."""
import json
import os
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import murph_test_count as count  # noqa: E402

RUNNER = HERE / "murph-test-runner"
GB = 2**20      # in kB


class RoomTests(unittest.TestCase):
    def family(self, name, kb, running=True):
        return {"name": name, "kb": kb, "programs": 3, "running": running}

    def test_room_when_nothing_is_owed(self):
        ok, _ = count.room("unit", 20 * GB, 32 * GB, {}, {})
        self.assertTrue(ok)

    def test_a_running_test_that_has_yet_to_grow_is_counted(self):
        """The 12-31 shortage: suites admitted on what was free at that moment, then each started a Rally."""
        held = {"1-1": self.family("launcher", 1 * GB), "2-2": self.family("conformance", 1 * GB)}
        peaks = {"launcher": 6 * GB, "conformance": 5 * GB, "dashboard": 2 * GB}
        ok, why = count.room("dashboard", 18 * GB, 32 * GB, held, peaks)
        self.assertFalse(ok)            # 18 - (5 + 4) - 2 = 7 < 8
        self.assertIn("9.0 GB the running tests have yet to take", why)
        ok, _ = count.room("dashboard", 19 * GB, 32 * GB, held, peaks)
        self.assertTrue(ok)

    def test_what_a_family_already_holds_is_not_counted_twice(self):
        held = {"1-1": self.family("launcher", 6 * GB)}
        ok, _ = count.room("unit", 9 * GB, 32 * GB, held, {"launcher": 6 * GB, "unit": GB // 2})
        self.assertTrue(ok)             # available memory already shows the 6 GB

    def test_what_a_finished_test_left_behind_owes_nothing_more(self):
        held = {"1-1": self.family("launcher", 1 * GB, running=False)}
        ok, _ = count.room("unit", 9 * GB, 32 * GB, held, {"launcher": 20 * GB, "unit": GB // 2})
        self.assertTrue(ok)

    def test_a_test_never_measured_is_taken_to_need_a_little(self):
        ok, why = count.room("new", 8 * GB + count.UNKNOWN_KB - 1, 32 * GB, {}, {})
        self.assertFalse(ok)
        self.assertIn("for new", why)


class PeaksTests(unittest.TestCase):
    def test_a_peak_goes_up_at_once_and_down_slowly(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "state" / "peaks.json"
            self.assertEqual(count.learn("launcher", 1000, path), 1000)
            self.assertEqual(count.learn("launcher", 5000, path), 5000)
            self.assertEqual(count.learn("launcher", 100, path), 4500)
            self.assertEqual(count.learn("unit", 7, path), 7)
            self.assertEqual(count.read_peaks(path), {"launcher": 4500, "unit": 7})

    def test_a_broken_file_reads_as_nothing_learned(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "peaks.json"
            path.write_text("{not json")
            self.assertEqual(count.read_peaks(path), {})
            path.write_text("[1, 2]")
            self.assertEqual(count.read_peaks(path), {})


class FamilyTests(unittest.TestCase):
    """Against the real /proc, with this test's own children."""

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.dir = Path(self.tmp.name)
        (self.dir / "deps").mkdir()
        self.started = []
        self.addCleanup(self.stop)

    def stop(self):
        for line in (self.dir / "pids").read_text().split() if (self.dir / "pids").exists() else []:
            try:
                os.kill(int(line), 15)
            except (ProcessLookupError, ValueError):
                pass
        for p in self.started:
            p.kill()
            p.wait()

    def env(self, **more):
        env = {k: v for k, v in os.environ.items() if not k.startswith("MURPH_TEST_")}
        return dict(env, MURPH_TEST_DIR=str(self.dir / "slots"), MURPH_TEST_STATE=str(self.dir / "state"), **more)

    def program(self, name, script):
        path = self.dir / "deps" / f"{name}-0123456789abcdef"
        path.write_text("#!/bin/bash\n" + script)
        path.chmod(0o755)
        return path

    def wait_for(self, what, seconds=15):
        end = time.time() + seconds
        while time.time() < end:
            got = what()
            if got:
                return got
            time.sleep(0.1)
        self.fail("it never came")

    def mine(self, name):
        """This test's own families by that name: other tests may be running on the computer."""
        ours = (self.dir / "ids").read_text().split()
        return [(i, f) for i, f in count.families().items() if f["name"] == name and i in ours]

    def test_what_a_test_starts_is_counted_with_it_and_after_it(self):
        """A test starts a program that holds 60 MB and outlives it, in a session of its own, as a
        scratch Rally's tmux server does. While the test runs its family has both; afterwards the
        family is still counted, as left behind; and the most it held was learned."""
        holder = ("import sys,time,os; b=bytearray(60*2**20)\n"
                  "for i in range(0,len(b),4096): b[i]=1\n"
                  f"open('{self.dir}/pids','a').write(str(os.getpid())+'\\n'); time.sleep(60)")
        prog = self.program("family_demo", f"""
echo "$MURPH_TEST_ID" >> {self.dir}/ids
setsid python3 -I -c "{holder}" </dev/null >/dev/null 2>&1 &
while [ ! -e {self.dir}/go ]; do sleep 0.1; done
""")
        run = subprocess.Popen([str(RUNNER), str(prog)], env=self.env())
        self.started.append(run)
        self.wait_for(lambda: (self.dir / "pids").exists() and (self.dir / "pids").read_text().strip())

        def running_family():
            got = self.mine("family_demo")
            return got if got and got[0][1]["kb"] > 55 * 1024 else None
        (test_id, family), = self.wait_for(running_family)
        self.assertTrue(family["running"])
        self.assertGreaterEqual(family["programs"], 2)          # the test and what it started
        time.sleep(count.WATCH_SECONDS * 1.6)                  # the watcher's first look
        (self.dir / "go").write_text("")
        self.assertEqual(run.wait(20), 0)

        def left_behind():
            got = dict(self.mine("family_demo")).get(test_id)
            return got if got and not got["running"] else None
        after = self.wait_for(left_behind)
        self.assertEqual(after["programs"], 1)
        self.assertGreater(after["kb"], 55 * 1024)
        peaks = self.wait_for(lambda: count.read_peaks(self.dir / "state" / "peaks.json"))
        self.assertGreater(peaks["family_demo"], 55 * 1024)
        self.assertIn("left behind by a finished test", count.report())

    def test_the_runner_waits_when_the_count_says_no_and_runs_when_it_says_yes(self):
        answer = self.dir / "answer"
        answer.write_text("1")
        fake = self.dir / "fake_count.py"
        fake.write_text(f"import sys\nif sys.argv[1] == 'room':\n"
                        f"    code = int(open('{answer}').read()); print('no room, says the test') if code else None\n"
                        f"    sys.exit(code)\n")
        first = self.program("first", f"while [ ! -e {self.dir}/go ]; do sleep 0.1; done\n")
        second = self.program("second", f"touch {self.dir}/second-ran\n")
        env = self.env(MURPH_TEST_COUNT=str(fake))
        a = subprocess.Popen([str(RUNNER), str(first)], env=env)
        self.started.append(a)
        self.wait_for(lambda: list((self.dir / "slots").glob("slot0")))
        time.sleep(0.5)
        b = subprocess.Popen([str(RUNNER), str(second)], env=env, stderr=subprocess.PIPE, text=True)
        self.started.append(b)
        time.sleep(2.5)
        self.assertFalse((self.dir / "second-ran").exists())    # a slot is free, but there's no room
        answer.write_text("0")
        self.assertEqual(b.wait(15), 0)
        self.assertTrue((self.dir / "second-ran").exists())
        self.assertIn("no room, says the test", b.stderr.read())
        b.stderr.close()
        (self.dir / "go").write_text("")
        self.assertEqual(a.wait(15), 0)

    def test_a_count_that_fails_leaves_the_old_rule(self):
        fake = self.dir / "broken.py"
        fake.write_text("raise SystemExit(3)\n")
        first = self.program("first", f"while [ ! -e {self.dir}/go ]; do sleep 0.1; done\n")
        second = self.program("second", "exit 7\n")
        env = self.env(MURPH_TEST_COUNT=str(fake))
        a = subprocess.Popen([str(RUNNER), str(first)], env=env)
        self.started.append(a)
        self.wait_for(lambda: list((self.dir / "slots").glob("slot0")))
        time.sleep(0.5)
        available, total = count.meminfo()
        if available * 4 < total:
            self.skipTest("under a quarter of the memory is available: the old rule would wait too")
        self.assertEqual(subprocess.run([str(RUNNER), str(second)], env=env, timeout=15).returncode, 7)
        (self.dir / "go").write_text("")
        self.assertEqual(a.wait(15), 0)

    def test_what_is_not_a_test_program_goes_straight_through(self):
        out = subprocess.run([str(RUNNER), "/bin/sh", "-c", "echo ${MURPH_TEST_ID:-none}"], env=self.env(),
                             capture_output=True, text=True, timeout=10)
        self.assertEqual(out.stdout.strip(), "none")
        self.assertFalse((self.dir / "slots").exists())


if __name__ == "__main__":
    unittest.main()
