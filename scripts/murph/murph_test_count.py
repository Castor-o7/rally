#!/usr/bin/env python3
"""What Murph's test programs hold, counting everything each one started (RAL-377).

`murph-test-runner` gives each test program it lets through a name of its own in the environment
(`MURPH_TEST_ID`), and every program that one starts inherits it: a scratch Rally, its tmux panes, the
agents in them, a database. This reads `/proc` for the programs that carry each name and adds up the
memory they hold, so the limit can count a test's whole family, not only the test program.

  murph_test_count.py room <test name>              exit 0: one more may start; exit 1: wait (says why)
  murph_test_count.py watch <id> <test name> <pid>  beside one test: learns the most its family holds
  murph_test_count.py report                        what tests hold now, what finished ones left behind,
                                                    and the most each test is known to hold

Not counted: files a test writes under /tmp (RAM on Murph), and a program started with an emptied
environment. Reads only; the one file it writes is the learned peaks, `$MURPH_TEST_STATE/peaks.json`
(default ~/.local/state/murph-test)."""
from __future__ import annotations

import fcntl
import json
import os
import sys
import time
from pathlib import Path

ROOM_FRACTION = 4               # one more starts only if a quarter of the memory stays available
UNKNOWN_KB = 256 * 1024         # a test never measured is taken to need this much
FORGET = 0.9                    # a learned peak shrinks by a tenth each run that stays under it
WATCH_SECONDS = 2.0
WATCH_LONGEST = 2 * 3600


def state_dir() -> Path:
    return Path(os.environ.get("MURPH_TEST_STATE") or Path.home() / ".local/state/murph-test")


def _held_kb(proc: Path, pid: str) -> int:
    """Memory that is this program's own and not file cache: its share of anonymous and shared pages."""
    try:
        fields = dict(line.split(":", 1) for line in (proc / pid / "smaps_rollup").read_text().splitlines()[1:])
        return int(fields["Pss_Anon"].split()[0]) + int(fields["Pss_Shmem"].split()[0])
    except (OSError, KeyError, ValueError, IndexError):
        pass
    try:
        fields = dict(line.split(":", 1) for line in (proc / pid / "status").read_text().splitlines())
        return int(fields["RssAnon"].split()[0]) + int(fields["RssShmem"].split()[0])
    except (OSError, KeyError, ValueError, IndexError):
        return 0


def _start_time(proc: Path, pid: str) -> str | None:
    try:
        return (proc / pid / "stat").read_text().rsplit(")", 1)[1].split()[19]
    except (OSError, IndexError):
        return None


def runner_alive(proc: Path, test_id: str) -> bool:
    """An id is `<the runner's pid>-<when it started>`, so a later program with the same pid isn't it."""
    pid, _, started = test_id.partition("-")
    return pid.isdigit() and _start_time(proc, pid) == started


def families(proc: Path = Path("/proc"), skip: int | None = None) -> dict[str, dict]:
    """Each test's family: {id: {"name", "kb", "programs", "running"}}. `running` is whether its runner
    still lives; a family whose runner is gone is what a finished test left behind."""
    out: dict[str, dict] = {}
    for entry in os.listdir(proc):
        if not entry.isdigit() or (skip is not None and int(entry) == skip):
            continue
        try:
            env = (proc / entry / "environ").read_bytes()
        except OSError:
            continue                    # another user's, or gone
        if b"MURPH_TEST_ID=" not in env:
            continue
        found = dict(v.split(b"=", 1) for v in env.split(b"\0") if v.startswith(b"MURPH_TEST_"))
        test_id = found.get(b"MURPH_TEST_ID", b"").decode(errors="replace")
        if not test_id:
            continue
        family = out.setdefault(test_id, {
            "name": found.get(b"MURPH_TEST_NAME", b"?").decode(errors="replace"), "kb": 0, "programs": 0,
            "running": runner_alive(proc, test_id)})
        family["kb"] += _held_kb(proc, entry)
        family["programs"] += 1
    return out


def meminfo(proc: Path = Path("/proc")) -> tuple[int, int]:
    fields = {line.split(":")[0]: int(line.split()[1]) for line in (proc / "meminfo").read_text().splitlines()}
    return fields["MemAvailable"], fields["MemTotal"]


def read_peaks(path: Path | None = None) -> dict[str, int]:
    try:
        data = json.loads((path or state_dir() / "peaks.json").read_text())
        return {str(k): int(v) for k, v in data.items()}
    except (OSError, ValueError, AttributeError, TypeError):
        return {}


def learn(name: str, seen_kb: int, path: Path | None = None) -> int:
    """Keeps the most a test's family was seen to hold: up at once, down a tenth a run."""
    path = path or state_dir() / "peaks.json"
    path.parent.mkdir(parents=True, exist_ok=True)
    with open(path.with_suffix(".lock"), "w") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        peaks = read_peaks(path)
        peaks[name] = max(seen_kb, int(peaks.get(name, 0) * FORGET))
        tmp = path.with_suffix(".new")
        tmp.write_text(json.dumps(peaks, indent=1, sort_keys=True) + "\n")
        os.replace(tmp, path)
        return peaks[name]


def room(name: str, available_kb: int, total_kb: int, held: dict[str, dict],
         peaks: dict[str, int]) -> tuple[bool, str]:
    """Whether one more test program may start beside those running. Available memory already shows
    what every family holds now; what it can't show is what the running tests have yet to take, and
    what the new one will. Both come from the learned peaks."""
    owed = sum(max(0, peaks.get(f["name"], UNKNOWN_KB) - f["kb"]) for f in held.values() if f["running"])
    mine = peaks.get(name, UNKNOWN_KB)
    left = available_kb - owed - mine
    need = total_kb // ROOM_FRACTION
    gb = lambda kb: f"{kb / 2**20:.1f} GB"
    why = (f"{gb(available_kb)} available, less {gb(owed)} the running tests have yet to take and "
           f"{gb(mine)} for {name}, leaves {gb(left)}; {gb(need)} must stay")
    return left >= need, why


def watch(test_id: str, name: str, runner: int, proc: Path = Path("/proc"), sleep=time.sleep,
          peaks_path: Path | None = None) -> int:
    most, started, end = 0, _start_time(proc, str(runner)), time.time() + WATCH_LONGEST
    sleep(WATCH_SECONDS / 2)
    while time.time() < end and started is not None and _start_time(proc, str(runner)) == started:
        family = families(proc, skip=os.getpid()).get(test_id)
        if family:
            most = max(most, family["kb"])
        sleep(WATCH_SECONDS)
    if most:
        learn(name, most, peaks_path)
    return most


def report(proc: Path = Path("/proc")) -> str:
    held, peaks = families(proc), read_peaks()
    available, total = meminfo(proc)
    gb = lambda kb: f"{kb / 2**20:5.1f} GB"
    lines = [f"available {gb(available)} of {gb(total)}"]
    for kind, running in (("running", True), ("left behind by a finished test", False)):
        some = sorted((f for f in held.values() if f["running"] is running), key=lambda f: -f["kb"])
        lines.append(f"{kind}: {len(some)} famil{'y' if len(some) == 1 else 'ies'}, "
                     f"{gb(sum(f['kb'] for f in some))}")
        lines += [f"  {gb(f['kb'])}  {f['programs']:4} programs  {f['name']}" for f in some]
    lines.append("the most each test is known to hold:")
    lines += [f"  {gb(kb)}  {name}" for name, kb in sorted(peaks.items(), key=lambda x: -x[1])[:15]]
    return "\n".join(lines)


def main(argv: list[str]) -> int:
    if len(argv) == 2 and argv[0] == "room":
        available, total = meminfo()
        ok, why = room(argv[1], available, total, families(), read_peaks())
        if not ok:
            print(why)
        return 0 if ok else 1
    if len(argv) == 4 and argv[0] == "watch" and argv[3].isdigit():
        watch(argv[1], argv[2], int(argv[3]))
        return 0
    if argv == ["report"]:
        print(report())
        return 0
    print(__doc__, file=sys.stderr)
    return 2


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
