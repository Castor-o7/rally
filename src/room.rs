//! How much memory and disk this computer has left, and when to wake the Lamplighter about it (RAL-328).
//!
//! `rally status` shows it. The `checks` part looks every minute, and while a rally is
//! open tells the Lamplighter once per shortage: a check every 15 minutes can come too late. Rally only says what it
//! measured. It never stops or deletes anything.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const MINUTE_MS: i64 = 60 * 1000;
const GB: u64 = 1024 * 1024 * 1024;

/// Memory is short when less than one part in this many is available. The Lamplighter's role says the same.
pub const MEMORY_PART: u64 = 5;
/// Disk is short below this. The Lamplighter's role says the same.
pub const DISK_GB: u64 = 20;
/// Disk is short too when it would run out this soon, at its rate over the last [`RATE_MS`].
const RUNS_OUT_MS: i64 = 60 * MINUTE_MS;
const RATE_MS: std::ops::RangeInclusive<i64> = 10 * MINUTE_MS..=20 * MINUTE_MS;
/// Looks in a row before a shortage counts, so that a moment's dip doesn't.
const LOOKS: u32 = 2;
/// A shortage is over once there has been a quarter more than the limit for this long.
const OVER_MS: i64 = 15 * MINUTE_MS;
/// Programs stopped by the kernel are told of at most this often.
const KILLS_MS: i64 = 15 * MINUTE_MS;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Space {
    pub free: u64,
    pub total: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Disk {
    /// `disk`, or `project disk` when the project is on another one.
    pub name: &'static str,
    pub path: PathBuf,
    pub space: Space,
}

/// What was measured just now. What this system can't tell is left out.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Room {
    pub memory: Option<Space>,
    pub disks: Vec<Disk>,
    /// The folder for temporary files, when it's held in memory, and the bytes in it.
    pub tmp: Option<(PathBuf, u64)>,
    /// The computer's current start, and the programs the kernel has stopped since for lack of memory.
    pub killed: Option<(String, u64)>,
}

/// Memory, from `/proc/meminfo`.
fn memory_in(meminfo: &str) -> Option<Space> {
    let kib = |name: &str| {
        let line = meminfo.lines().find_map(|l| l.strip_prefix(name))?;
        line.split_whitespace().next()?.parse::<u64>().ok()
    };
    Some(Space {
        free: kib("MemAvailable:")? * 1024,
        total: kib("MemTotal:")? * 1024,
    })
}

/// The kernel's count, from `/proc/vmstat`. It has the programs stopped at a limit of their own too, such as a
/// container's, which free memory doesn't show.
fn kills_in(vmstat: &str) -> Option<u64> {
    vmstat
        .lines()
        .find_map(|l| l.strip_prefix("oom_kill "))?
        .trim()
        .parse()
        .ok()
}

#[cfg(unix)]
fn space(path: &Path) -> Option<Space> {
    let stats = rustix::fs::statvfs(path).ok()?;
    Some(Space {
        free: stats.f_bavail.saturating_mul(stats.f_frsize),
        total: stats.f_blocks.saturating_mul(stats.f_frsize),
    })
}

#[cfg(not(unix))]
fn space(_path: &Path) -> Option<Space> {
    None
}

#[cfg(unix)]
fn same_disk(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let on = |path: &Path| std::fs::metadata(path).ok().map(|m| m.dev());
    on(a) == on(b)
}

#[cfg(not(unix))]
fn same_disk(_a: &Path, _b: &Path) -> bool {
    true
}

#[cfg(target_os = "linux")]
fn in_memory(path: &Path) -> Option<u64> {
    const TMPFS: i64 = 0x0102_1994;
    let stats = rustix::fs::statfs(path).ok()?;
    (stats.f_type as i64 == TMPFS)
        .then(|| (stats.f_blocks - stats.f_bfree).saturating_mul(stats.f_bsize as u64))
}

#[cfg(not(target_os = "linux"))]
fn in_memory(_path: &Path) -> Option<u64> {
    None
}

/// Looks at the computer now: the disks are the one Rally's data is on, and the project's when that's another.
pub fn measure(data: &Path, project: Option<&Path>) -> Room {
    let read = |path: &str| std::fs::read_to_string(path).ok();
    // Before Rally's first start, its folder isn't there yet.
    let data = data
        .ancestors()
        .find(|path| path.exists())
        .unwrap_or(Path::new("/"));
    let project = project.filter(|project| project.exists() && !same_disk(data, project));
    let disks = [("disk", Some(data)), ("project disk", project)]
        .into_iter()
        .filter_map(|(name, path)| {
            let path = path?.to_owned();
            space(&path).map(|space| Disk { name, path, space })
        })
        .collect();
    let tmp = std::env::temp_dir();
    Room {
        memory: read("/proc/meminfo").and_then(|text| memory_in(&text)),
        disks,
        tmp: in_memory(&tmp).map(|used| (tmp, used)),
        killed: read("/proc/sys/kernel/random/boot_id")
            .zip(read("/proc/vmstat").and_then(|text| kills_in(&text)))
            .map(|(boot, count)| (boot.trim().to_owned(), count)),
    }
}

/// Bytes for a person: one decimal while that says something.
fn gb(bytes: u64) -> String {
    let gb = bytes as f64 / GB as f64;
    if gb < 99.95 {
        format!("{gb:.1} GB")
    } else {
        format!("{gb:.0} GB")
    }
}

impl Room {
    pub fn json(&self) -> Value {
        let space = |space: &Space| json!({"free_bytes": space.free, "total_bytes": space.total});
        json!({
            "memory": self.memory.as_ref().map(space),
            "disks": self.disks.iter().map(|disk| {
                let mut value = space(&disk.space);
                value["name"] = json!(disk.name);
                value["path"] = json!(disk.path);
                value
            }).collect::<Vec<_>>(),
            "tmp_in_memory": self.tmp.as_ref().map(|(path, used)| json!({"path": path, "used_bytes": used})),
        })
    }

    /// For a person, after `rally status`'s own lines.
    pub fn words(&self) -> String {
        let mut has = Vec::new();
        if let Some(memory) = self.memory {
            let (free, total) = (gb(memory.free), gb(memory.total));
            has.push(format!("{free} of {total} memory available"));
        }
        for disk in &self.disks {
            let whose = if disk.name == "disk" {
                ""
            } else {
                " where the project is"
            };
            has.push(format!("{} of disk free{whose}", gb(disk.space.free)));
        }
        if has.is_empty() {
            return String::new();
        }
        let mut out = format!("This computer has {}.", has.join(", "));
        if let Some((path, used)) = &self.tmp {
            let path = path.display();
            out += &format!(" {path} is held in memory, with {} in it.", gb(*used));
        }
        out + "\n"
    }
}

/// What the `checks` part keeps between looks, so that a restart tells nobody twice.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Kept {
    /// What was free on each disk, and when, over the last while.
    disk: BTreeMap<String, Vec<(i64, u64)>>,
    short: BTreeMap<String, Short>,
    killed: Option<Killed>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Short {
    since_ms: i64,
    looks: u32,
    /// Since when there has been enough again.
    enough_ms: Option<i64>,
    /// What was free when the Lamplighter was told.
    told: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Killed {
    boot: String,
    count: u64,
    /// The last look that found no more than `count`.
    since_ms: i64,
    told_ms: Option<i64>,
}

const MEMORY: &str = "memory";

/// Where a disk is heading: what it lost, in how long, and how long until it's full. `None` while it isn't falling, or
/// hasn't been looked at for long enough to say.
fn falling(looks: &[(i64, u64)], now_ms: i64, free: u64) -> Option<(u64, i64, i64)> {
    let (then_ms, before) = *looks.first()?;
    let over = now_ms - then_ms;
    let lost = before.checked_sub(free).filter(|lost| *lost > 0)?;
    RATE_MS.contains(&over).then(|| {
        let left = free as f64 / lost as f64 * over as f64;
        (lost, over, left as i64)
    })
}

impl Kept {
    /// Takes in one look.
    pub fn look(&mut self, room: &Room, now_ms: i64) {
        if let Some(memory) = room.memory {
            let short = memory.free.saturating_mul(MEMORY_PART) < memory.total;
            let enough = memory.free.saturating_mul(MEMORY_PART * 4) >= memory.total * 5;
            self.note(MEMORY, short, enough, now_ms);
        }
        for disk in &room.disks {
            let looks = self.disk.entry(disk.name.to_owned()).or_default();
            // A clock set back would leave looks from the future.
            looks.retain(|(at, _)| (0..=*RATE_MS.end()).contains(&(now_ms - at)));
            looks.push((now_ms, disk.space.free));
            let soon = falling(looks, now_ms, disk.space.free).is_some_and(|f| f.2 < RUNS_OUT_MS);
            let short = disk.space.free < DISK_GB * GB;
            let enough = !soon && disk.space.free >= DISK_GB * GB * 5 / 4;
            self.note(disk.name, short || soon, enough, now_ms);
        }
        if let Some((boot, count)) = &room.killed {
            match &mut self.killed {
                Some(kept) if kept.boot == *boot && kept.count < *count => {}
                Some(kept) if kept.boot == *boot => {
                    kept.count = *count;
                    kept.since_ms = now_ms;
                }
                // The first look since the computer started: what happened before isn't news.
                kept => {
                    *kept = Some(Killed {
                        boot: boot.clone(),
                        count: *count,
                        since_ms: now_ms,
                        told_ms: None,
                    });
                }
            }
        }
    }

    fn note(&mut self, name: &str, short: bool, enough: bool, now_ms: i64) {
        if short {
            let kept = self.short.entry(name.to_owned()).or_insert(Short {
                since_ms: now_ms,
                ..Short::default()
            });
            kept.looks = kept.looks.saturating_add(1);
            kept.enough_ms = None;
            return;
        }
        let Some(kept) = self.short.get_mut(name) else {
            return;
        };
        // Not told of yet, so it was a moment's dip or passed before anyone needed to know.
        if kept.told.is_none() {
            self.short.remove(name);
            return;
        }
        kept.enough_ms = enough.then(|| kept.enough_ms.unwrap_or(now_ms));
        if kept
            .enough_ms
            .is_some_and(|since| now_ms - since >= OVER_MS)
        {
            self.short.remove(name);
        }
    }

    /// Whether to tell of a shortage now: once, and again if only half as much is left.
    fn is_news(&self, name: &str, free: u64) -> bool {
        self.short.get(name).is_some_and(|short| {
            short.looks >= LOOKS
                && short.enough_ms.is_none()
                && short.told.is_none_or(|told| free < told / 2)
        })
    }

    fn new_kills(&self, room: &Room, now_ms: i64) -> Option<(u64, i64)> {
        let (kept, (boot, count)) = (self.killed.as_ref()?, room.killed.as_ref()?);
        let more = count.checked_sub(kept.count).filter(|more| *more > 0)?;
        (kept.boot == *boot && kept.told_ms.is_none_or(|told| now_ms - told >= KILLS_MS))
            .then_some((more, kept.since_ms))
    }

    /// The message to send now, if there's anything to tell.
    pub fn news(&self, room: &Room, now_ms: i64) -> Option<String> {
        let minutes = |ms: i64| match (ms + MINUTE_MS / 2) / MINUTE_MS {
            ..=1 => "minute".to_owned(),
            many => format!("{many} minutes"),
        };
        let since = |name: &str| minutes(now_ms - self.short[name].since_ms);
        let mut lines = Vec::new();
        if let Some(memory) = room.memory.filter(|m| self.is_news(MEMORY, m.free)) {
            lines.push(format!(
                "Memory: {} available of {}. It has been under a fifth for the last {}.",
                gb(memory.free),
                gb(memory.total),
                since(MEMORY)
            ));
        }
        for disk in &room.disks {
            if !self.is_news(disk.name, disk.space.free) {
                continue;
            }
            let looks = self.disk.get(disk.name).map_or(&[][..], Vec::as_slice);
            let mut line = format!(
                "Disk, at {}: {} free of {}.",
                disk.path.display(),
                gb(disk.space.free),
                gb(disk.space.total)
            );
            if disk.space.free < DISK_GB * GB {
                line += &format!(" That's under {DISK_GB} GB.");
            }
            if let Some((lost, over, left)) = falling(looks, now_ms, disk.space.free)
                && left < RUNS_OUT_MS
            {
                line += &format!(
                    " It lost {} in the last {}, and at that rate it's full in about {}.",
                    gb(lost),
                    minutes(over),
                    match minutes(left) {
                        one if one == "minute" => "a minute".to_owned(),
                        many => many,
                    }
                );
            }
            lines.push(line);
        }
        if let Some((more, since_ms)) = self.new_kills(room, now_ms) {
            let programs = if more == 1 { "program" } else { "programs" };
            lines.push(format!(
                "The kernel stopped {more} {programs} for lack of memory in the last {}. It counts every program on this \
                 computer, the person's own too, and those that reached a limit of their own while the computer had room. \
                 It doesn't say which.",
                minutes(now_ms - since_ms)
            ));
        }
        (!lines.is_empty()).then(|| {
            format!(
                "Rally measured this on the computer just now:\n- {}\nYour role says what to do. This comes once, and again \
                 only when it gets much worse, or happens again after there was enough. Nobody is waiting for a reply.",
                lines.join("\n- ")
            )
        })
    }

    /// Notes that the message `news` gave was sent.
    pub fn told(&mut self, room: &Room, now_ms: i64) {
        let free = room.memory.map(|m| (MEMORY, m.free));
        let free: Vec<_> = free
            .into_iter()
            .chain(room.disks.iter().map(|d| (d.name, d.space.free)))
            .filter(|(name, free)| self.is_news(name, *free))
            .collect();
        for (name, free) in free {
            if let Some(short) = self.short.get_mut(name) {
                short.told = Some(free);
            }
        }
        if self.new_kills(room, now_ms).is_some() {
            self.skip_kills(room, now_ms);
            if let Some(kept) = &mut self.killed {
                kept.told_ms = Some(now_ms);
            }
        }
    }

    /// While no rally is open nobody is told, and what the kernel stopped then isn't news later.
    pub fn skip_kills(&mut self, room: &Room, now_ms: i64) {
        if let (Some(kept), Some((_, count))) = (&mut self.killed, &room.killed) {
            kept.count = *count;
            kept.since_ms = now_ms;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn room(memory: u64, disk: u64, kills: u64) -> Room {
        let of = |free: u64, total: u64| Space {
            free: free * GB,
            total: total * GB,
        };
        Room {
            memory: Some(of(memory, 30)),
            disks: vec![Disk {
                name: "disk",
                path: "/data".into(),
                space: of(disk, 500),
            }],
            tmp: None,
            killed: Some(("boot".into(), kills)),
        }
    }

    /// Looks once a minute at each room in turn, from `from`, and gives the minutes with news, all of it sent.
    /// What's kept goes through its file each time, as if the part had been restarted.
    fn told(
        kept: &mut Kept,
        from: i64,
        rooms: impl IntoIterator<Item = Room>,
    ) -> Vec<(i64, String)> {
        let mut out = Vec::new();
        for (room, minute) in rooms.into_iter().zip(from..) {
            let now_ms = minute * MINUTE_MS;
            *kept = serde_json::from_str(&serde_json::to_string(kept).unwrap()).unwrap();
            kept.look(&room, now_ms);
            if let Some(news) = kept.news(&room, now_ms) {
                kept.told(&room, now_ms);
                out.push((minute, news));
            }
        }
        out
    }

    fn times(room: &Room, count: usize) -> Vec<Room> {
        vec![room.clone(); count]
    }

    #[test]
    fn a_shortage_is_told_once_and_again_when_much_worse_or_after_there_was_enough() {
        let mut kept = Kept::default();
        // One low look between good ones is a moment's dip.
        let dips = [room(20, 400, 0), room(5, 400, 0), room(20, 400, 0)];
        assert_eq!(told(&mut kept, 0, dips), []);
        // A fifth of 30 is 6: at 6 there's enough, under it there isn't.
        assert_eq!(told(&mut kept, 10, times(&room(6, 400, 0), 5)), []);
        let news = told(&mut kept, 20, times(&room(5, 400, 0), 60));
        assert_eq!(news.len(), 1);
        assert_eq!(news[0].0, 21, "at the second look");
        assert!(
            news[0].1.contains("Memory: 5.0 GB available of 30.0 GB"),
            "{}",
            news[0].1
        );
        assert!(!news[0].1.contains("Disk"), "{}", news[0].1);
        // Half of what there was when it was told.
        assert_eq!(told(&mut kept, 80, times(&room(2, 400, 0), 60)).len(), 1);
        // Enough for less than 15 minutes, or barely enough for long, isn't the end of it.
        assert_eq!(told(&mut kept, 140, times(&room(20, 400, 0), 14)), []);
        assert_eq!(told(&mut kept, 154, times(&room(6, 400, 0), 60)), []);
        assert_eq!(told(&mut kept, 214, times(&room(5, 400, 0), 10)), []);
        assert_eq!(told(&mut kept, 224, times(&room(20, 400, 0), 16)), []);
        assert_eq!(told(&mut kept, 240, times(&room(5, 400, 0), 10)).len(), 1);
    }

    #[test]
    fn a_disk_that_has_always_been_small_is_told_of_once() {
        let mut kept = Kept::default();
        let news = told(&mut kept, 0, times(&room(20, 15, 0), 5000));
        assert_eq!(news.len(), 1);
        assert!(
            news[0]
                .1
                .contains("15.0 GB free of 500 GB. That's under 20 GB."),
            "{}",
            news[0].1
        );
        assert!(!news[0].1.contains("rate"), "{}", news[0].1);
    }

    #[test]
    fn a_disk_that_will_soon_be_full_is_told_of_while_theres_room() {
        let mut kept = Kept::default();
        // 2 GB a minute from 150: full in an hour once 120 are left, at minute 15.
        let news = told(&mut kept, 0, (0..40).map(|m| room(20, 150 - 2 * m, 0)));
        assert_eq!(news.len(), 1);
        assert_eq!(news[0].0, 17);
        assert!(
            news[0].1.contains("116 GB free of 500 GB. It lost 34.0 GB in the last 17 minutes, and at that rate it's full in about 58 minutes."),
            "{}",
            news[0].1
        );
        // Slowly, or up and down, it isn't.
        let mut kept = Kept::default();
        assert_eq!(
            told(&mut kept, 0, (0..200).map(|m| room(20, 400 - m, 0))).len(),
            0
        );
        let mut kept = Kept::default();
        assert_eq!(
            told(&mut kept, 0, (0..200).map(|m| room(20, 60 + m % 5, 0))),
            []
        );
    }

    #[test]
    fn programs_the_kernel_stopped_are_told_of_with_what_isnt_known() {
        let mut kept = Kept::default();
        // Those before the first look aren't news, nor those before the computer restarted.
        assert_eq!(told(&mut kept, 0, times(&room(20, 400, 7), 3)), []);
        let news = told(&mut kept, 3, times(&room(20, 400, 8), 10));
        assert_eq!((news.len(), news[0].0), (1, 3));
        assert!(
            news[0]
                .1
                .contains("stopped 1 program for lack of memory in the last minute"),
            "{}",
            news[0].1
        );
        assert!(news[0].1.contains("the person's own too"), "{}", news[0].1);
        // More of them within 15 minutes are told of together, when those are over.
        let news = told(&mut kept, 13, (0..20).map(|m| room(20, 400, 9 + m.min(2))));
        assert_eq!((news.len(), news[0].0), (1, 18));
        assert!(news[0].1.contains("stopped 3 programs"), "{}", news[0].1);
        let again = Room {
            killed: Some(("another".into(), 2)),
            ..room(20, 400, 0)
        };
        assert_eq!(told(&mut kept, 60, times(&again, 5)), []);
        // Nobody was told, since no rally was open.
        let more = Room {
            killed: Some(("another".into(), 4)),
            ..room(20, 400, 0)
        };
        kept.look(&more, 70 * MINUTE_MS);
        kept.skip_kills(&more, 70 * MINUTE_MS);
        assert_eq!(told(&mut kept, 71, times(&more, 5)), []);
    }

    #[test]
    fn what_wasnt_sent_is_still_news() {
        let (mut kept, low) = (Kept::default(), room(5, 10, 0));
        for minute in 0..5 {
            kept.look(&low, minute * MINUTE_MS);
            assert_eq!(kept.news(&low, minute * MINUTE_MS).is_some(), minute > 0);
        }
        kept.told(&low, 5 * MINUTE_MS);
        assert_eq!(kept.news(&low, 5 * MINUTE_MS), None);
    }

    #[test]
    fn what_the_kernel_says_is_read() {
        let text = "MemTotal:       32000000 kB\nMemFree:  100 kB\nMemAvailable:   16000000 kB\n";
        let memory = memory_in(text).unwrap();
        assert_eq!(
            (memory.free, memory.total),
            (16_000_000 * 1024, 32_000_000 * 1024)
        );
        assert_eq!(memory_in("MemTotal: 5 kB\n"), None);
        assert_eq!(kills_in("pgfault 1\noom_kill 12\noom_kill_x 3\n"), Some(12));
        assert_eq!(kills_in("pgfault 1\n"), None);
    }

    #[test]
    fn this_computer_is_measured_and_shown() {
        let dir = tempfile::tempdir().unwrap();
        // A folder that isn't there yet, and a project on the same disk, which is counted once.
        let now = measure(&dir.path().join("not/yet"), Some(dir.path()));
        assert_eq!(now.disks.len(), 1, "{now:?}");
        assert!(now.disks[0].space.free <= now.disks[0].space.total);
        if cfg!(target_os = "linux") {
            assert!(now.memory.is_some() && now.killed.is_some(), "{now:?}");
        }
        let shown = Room {
            disks: vec![
                room(20, 400, 0).disks.remove(0),
                Disk {
                    name: "project disk",
                    ..room(20, 8, 0).disks.remove(0)
                },
            ],
            tmp: Some(("/tmp".into(), GB / 2)),
            ..room(20, 400, 0)
        };
        assert_eq!(
            shown.words(),
            "This computer has 20.0 GB of 30.0 GB memory available, 400 GB of disk free, 8.0 GB of disk free where the \
             project is. /tmp is held in memory, with 0.5 GB in it.\n"
        );
        assert_eq!(shown.json()["disks"][1]["free_bytes"], 8 * GB);
        assert_eq!(Room::default().words(), "");
    }

    #[test]
    fn the_role_says_the_same_limits() {
        let role = include_str!("../roles/lamplighter.md");
        assert_eq!(MEMORY_PART, 5);
        assert!(role.contains("less than a fifth of the memory"));
        assert!(role.contains(&format!("{DISK_GB} GB of disk")));
    }
}
