//! The `checks` part (RAL-294): tells the Watchman and the Lamplighter when their next check is due.
//!
//! Only while a rally is open, since each check uses some of the person's plan, and never a second
//! one while the last is unread. It sends through Rally's own Marshal, so it works with any agent
//! that hears messages, whether or not that agent has a timer.
//!
//! It tells the Watchman when an agent is stopped at a prompt for the person (RAL-330, `prompts.rs`), and
//! wakes the Lamplighter early when memory or disk runs short (RAL-328, `room.rs`).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::home::Home;
use crate::launch::{self, LAMPLIGHTER, WATCHMAN};
use crate::marshal::{self, Sent};
use crate::own_marshal::OwnMarshal;
use crate::prompts::Mark;
use crate::room::{self, Room};
use crate::{client, parts, view};

const MINUTE_MS: i64 = 60 * 1000;
/// Who is told, and how often. The roles say the same numbers.
pub const EVERY: [(&str, i64); 2] = [(WATCHMAN, 10 * MINUTE_MS), (LAMPLIGHTER, 15 * MINUTE_MS)];
/// How long between looks.
const LOOK: Duration = Duration::from_secs(60);
/// With no look for this long, the part is stuck.
const LATE_MS: i64 = 5 * MINUTE_MS;
const LIMIT: Duration = Duration::from_secs(10);

/// `checks.json`, kept so that a restart neither repeats a check nor skips one.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Kept {
    pub looked_ms: i64,
    /// It has been started, at `looked_ms`, and hasn't looked since.
    pub starting: bool,
    /// When the open rally opened; `None` when none is.
    pub open_since_ms: Option<i64>,
    /// Why the ledger couldn't be read at the last look.
    pub failed: Option<String>,
    pub last: BTreeMap<String, Last>,
    /// Who couldn't be sent a check that was due, and why.
    pub unreached: BTreeMap<String, String>,
    pub room: room::Kept,
    /// The prompt the Watchman was last told of, for each agent, by when it came (RAL-330).
    pub prompts_told: BTreeMap<String, i64>,
    /// The last look's news of memory or disk, when the Lamplighter can't be sent it (RAL-345).
    pub untold: Option<String>,
}

/// The last check someone was sent.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Last {
    pub at_ms: i64,
    /// The session it went to.
    pub to: String,
    /// `None`: Marshal never answered, so it may or may not have arrived.
    pub message: Option<String>,
}

fn file(home: &Home) -> PathBuf {
    home.root().join("parts/checks.json")
}

fn body(every_ms: i64) -> String {
    format!(
        "Your check is due: do what your role says to do at each check. Rally sends this every {} minutes \
         while a rally is open. Nobody is waiting for a reply.",
        every_ms / MINUTE_MS
    )
}

/// Whether enough time has passed, since the rally opened and since the last check.
fn due(open_since_ms: i64, last: Option<&Last>, every_ms: i64, now_ms: i64) -> bool {
    let from = last.map_or(open_since_ms, |last| last.at_ms.max(open_since_ms));
    now_ms - from >= every_ms
}

/// One look at `now_ms`: sends each check that's due. `rallies` reads the ledger's, `address` gives the
/// session someone runs in, or `None` for one that can't be sent messages.
fn look_with(
    mut kept: Kept,
    now_ms: i64,
    rallies: impl FnOnce() -> Result<Value, String>,
    address: impl Fn(&str) -> Option<String>,
    unread: impl Fn(&Last) -> Result<bool, String>,
    send: impl Fn(&str, &str) -> Sent,
) -> Kept {
    kept.looked_ms = now_ms;
    kept.starting = false;
    kept.failed = None;
    match rallies() {
        Ok(rallies) => kept.open_since_ms = rallies["open"]["at_ms"].as_i64(),
        // What it last knew still holds: a ledger that stopped answering is what the Lamplighter's check is for.
        Err(why) => kept.failed = Some(why),
    }
    kept.unreached.clear();
    let Some(open_since_ms) = kept.open_since_ms else {
        return kept;
    };
    for (who, every_ms) in EVERY {
        let last = kept.last.get(who);
        if !due(open_since_ms, last, every_ms, now_ms) {
            continue;
        }
        let Some(to) = address(who) else {
            continue;
        };
        // One started afresh since then never saw the last one.
        if let Some(last) = last.filter(|last| last.to == to) {
            match unread(last) {
                Ok(false) => {}
                Ok(true) => continue,
                Err(why) => {
                    kept.unreached.insert(who.to_owned(), why);
                    continue;
                }
            }
        }
        let message = match send(&to, &body(every_ms)) {
            Sent::Delivered { message_id, .. } => Some(message_id),
            // It may have arrived, so the next is a full interval away.
            Sent::Failed(why) => {
                kept.unreached.insert(who.to_owned(), why);
                None
            }
            Sent::NotHere(why) => {
                kept.unreached.insert(who.to_owned(), why);
                continue;
            }
        };
        let at_ms = now_ms;
        kept.last
            .insert(who.to_owned(), Last { at_ms, to, message });
    }
    kept
}

/// Tells the Lamplighter what's new about memory and disk, while a rally is open.
fn tell_room(
    kept: &mut Kept,
    room: &Room,
    now_ms: i64,
    address: impl Fn(&str) -> Option<String>,
    send: impl Fn(&str, &str) -> Sent,
) {
    kept.room.look(room, now_ms);
    kept.untold = None;
    if kept.open_since_ms.is_none() {
        kept.room.skip_kills(room, now_ms);
        return;
    }
    let Some(news) = kept.room.news(room, now_ms) else {
        return;
    };
    let Some(to) = address(LAMPLIGHTER) else {
        kept.untold = Some(news);
        return;
    };
    match send(&to, &news) {
        Sent::Delivered { .. } => kept.room.told(room, now_ms),
        // It may have arrived, so it isn't sent again.
        Sent::Failed(why) => {
            kept.unreached.insert(LAMPLIGHTER.to_owned(), why);
            kept.room.told(room, now_ms);
        }
        // Tried again at the next look.
        Sent::NotHere(why) => {
            kept.unreached.insert(LAMPLIGHTER.to_owned(), why);
        }
    }
}

/// How long a prompt is open before the Watchman is told, so that one the person answers at once wakes nobody.
const PROMPT_MS: i64 = 30 * 1000;

/// Tells the Watchman, once for each, of the agents stopped at a prompt only the person can answer.
fn tell_prompts(
    kept: &mut Kept,
    stopped: &[(String, Mark)],
    now_ms: i64,
    address: impl Fn(&str) -> Option<String>,
    send: impl Fn(&str, &str) -> Sent,
) {
    let new: Vec<&(String, Mark)> = stopped
        .iter()
        .filter(|(who, mark)| {
            who != WATCHMAN
                && now_ms - mark.at_ms >= PROMPT_MS
                && kept.prompts_told.get(who) != Some(&mark.at_ms)
        })
        .collect();
    let Some(to) = address(WATCHMAN).filter(|_| !new.is_empty()) else {
        return;
    };
    let lines: Vec<String> = new
        .iter()
        .map(|(who, mark)| {
            if mark.not_begun() {
                format!(
                    "{who} was started and hasn't begun. Its agent may be asking the person something first, such as \
                     to sign in or to trust the folder: `rally attach {who}`"
                )
            } else {
                format!(
                    "{who} is waiting for the person: `rally attach {who}`. Its agent has stopped at a question only \
                     they can answer, such as a permission."
                )
            }
        })
        .collect();
    let body = format!(
        "{}\nTell them now, with the command. Never answer it, and don't have another agent do it. Nobody is waiting for a reply.",
        lines.join("\n")
    );
    match send(&to, &body) {
        Sent::Delivered { .. } => {}
        // It may have arrived, so it isn't sent again.
        Sent::Failed(why) => {
            kept.unreached.insert(WATCHMAN.to_owned(), why);
        }
        // Tried again at the next look.
        Sent::NotHere(why) => {
            kept.unreached.insert(WATCHMAN.to_owned(), why);
            return;
        }
    }
    for (who, mark) in new {
        kept.prompts_told.insert(who.clone(), mark.at_ms);
    }
}

/// What's kept. A file that can't be read is started again: at worst, one check comes early.
fn read(home: &Home) -> Kept {
    view::read_json(&file(home))
        .ok()
        .flatten()
        .unwrap_or_default()
}

/// Notes that the part is being started, so that what the last one left isn't taken for its health.
pub fn starting(home: &Home, now_ms: i64) -> Result<(), String> {
    let kept = Kept {
        looked_ms: now_ms,
        starting: true,
        failed: None,
        unreached: BTreeMap::new(),
        ..read(home)
    };
    parts::write_whole(&file(home), &kept)
}

/// One look, through Rally's own Marshal.
pub fn look(home: &Home, now_ms: i64) -> Result<Kept, String> {
    let own = OwnMarshal::of(home);
    let send = |to: &str, body: &str| marshal::send_by(&own, "checks", to, body);
    let mut kept = look_with(
        read(home),
        now_ms,
        || rallies(&parts::person_pairing(home)),
        |who| launch::address(home, who),
        |last| match &last.message {
            Some(message) => marshal::unread(&own, message, &last.to, LIMIT),
            None => Ok(false),
        },
        send,
    );
    let project = launch::running(home).ok().flatten();
    let room = room::measure(home.root(), project.as_deref());
    tell_room(
        &mut kept,
        &room,
        now_ms,
        |who| launch::address(home, who),
        send,
    );
    // tmux not answering is said by `rally status`, and is no reason to miss a check.
    let stopped = launch::all_stopped_at(home).unwrap_or_default();
    tell_prompts(
        &mut kept,
        &stopped,
        now_ms,
        |who| launch::address(home, who),
        send,
    );
    parts::write_whole(&file(home), &kept)?;
    Ok(kept)
}

fn rallies(pairing: &Path) -> Result<Value, String> {
    let pairing = parts::read_pairing(pairing)?;
    let reply = client::request_for(&pairing, "GET", "/v1/rallies", LIMIT)
        .map_err(|why| format!("the service doesn't answer: {why}"))?;
    if reply.status != 200 {
        return Err(format!("the service answered {}", reply.status));
    }
    serde_json::from_str(&reply.body).map_err(|why| format!("the service's answer: {why}"))
}

/// Looks every minute until it's stopped. Not slept through, so a laptop that was closed catches up.
pub fn keep(home: &Home) -> Result<(), String> {
    let mut before = None;
    loop {
        let kept = look(home, parts::now_ms())?;
        let trouble = (kept.failed, kept.unreached);
        if before.as_ref() != Some(&trouble) {
            let (failed, unreached) = &trouble;
            let all = failed.iter().map(|why| format!("the ledger: {why}"));
            let all = all.chain(unreached.iter().map(|(who, why)| format!("{who}: {why}")));
            let all: Vec<String> = all.collect();
            let said = if all.is_empty() {
                "all well".to_owned()
            } else {
                all.join("; ")
            };
            println!("{} {said}", parts::now_ms());
            before = Some(trouble);
        }
        std::thread::sleep(LOOK);
    }
}

/// How the part is doing, in a sentence for a person.
pub fn health(home: &Home, now_ms: i64) -> Result<String, String> {
    let kept: Kept = view::read_json(&file(home))?.ok_or("hasn't looked yet")?;
    let ago = now_ms - kept.looked_ms;
    if ago >= LATE_MS && kept.starting {
        return Err(format!(
            "started {} minutes ago and hasn't looked yet",
            ago / MINUTE_MS
        ));
    }
    if ago >= LATE_MS {
        return Err(format!("last looked {} minutes ago", ago / MINUTE_MS));
    }
    if kept.starting {
        return Ok("is starting".into());
    }
    if let Some(why) = kept.failed {
        return Err(format!("can't tell whether a rally is open: {why}"));
    }
    if let Some((who, why)) = kept.unreached.first_key_value() {
        return Ok(format!("couldn't send the {who} a message: {why}"));
    }
    Ok(match kept.open_since_ms {
        Some(_) => "tells the Watchman and the Lamplighter when a check is due",
        None => "waits for a rally to open",
    }
    .into())
}

/// What the person has to do themselves while a rally is open, when a check or a warning can't do its work: a
/// sentence for `rally status`, and the words for the dashboard.
pub fn unsent(home: &Home) -> Option<(String, [&'static str; 2])> {
    let kept = read(home);
    kept.open_since_ms?;
    let to_do = [
        (
            WATCHMAN,
            "the Watchman's",
            "Ask it now and then to do its check",
        ),
        (
            LAMPLIGHTER,
            "the Lamplighter's",
            "Ask it now and then to look at the computer",
        ),
    ];
    let mut lines: Vec<String> = to_do
        .iter()
        .filter_map(|(who, whose, ask)| {
            let why = launch::unsent(home, who)?;
            Some(format!("{whose} {why}. {ask}"))
        })
        .collect();
    if lines.is_empty() {
        return None;
    }
    let Some(news) = kept
        .untold
        .filter(|_| launch::cannot_hear(home, LAMPLIGHTER))
    else {
        return Some((lines.join(". "), parts::UNSENT));
    };
    lines.insert(
        0,
        format!(
            "this computer is running short, and the Lamplighter can't be told. {}",
            news.trim_end_matches('.')
        ),
    );
    let shown = [
        "This computer is running short",
        "The Lamplighter can't be told. Type rally status",
    ];
    Some((lines.join(". "), shown))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::cell::RefCell;

    const OPEN: i64 = 1_000 * MINUTE_MS;

    /// A look `minutes` after the rally opened, and who was sent a check.
    fn at(
        kept: Kept,
        minutes: i64,
        rallies: Result<Value, String>,
        unread: bool,
        send: impl Fn() -> Sent,
    ) -> (Kept, Vec<String>) {
        let sent = RefCell::new(Vec::new());
        let kept = look_with(
            kept,
            OPEN + minutes * MINUTE_MS,
            || rallies,
            |who| Some(format!("{who}-id")),
            |_| Ok(unread),
            |to, _| {
                sent.borrow_mut().push(to.to_owned());
                send()
            },
        );
        (kept, sent.into_inner())
    }

    fn open() -> Result<Value, String> {
        Ok(json!({"open": {"name": "one", "at_ms": OPEN}}))
    }

    fn delivered() -> Sent {
        Sent::Delivered {
            message_id: "m".into(),
            to_session_id: "s".into(),
        }
    }

    /// RAL-330: the Watchman hears of each prompt once, whether or not a rally is open, and not of its own.
    #[test]
    fn the_watchman_is_told_once_of_an_agent_that_waits_for_the_person() {
        let mark = |at_ms| Mark {
            kind: "permission_prompt".into(),
            at_ms,
        };
        let mut kept = Kept::default();
        let mut look = |stopped: &[(String, Mark)], now: i64, sent: fn() -> Sent| {
            let told = RefCell::new(Vec::new());
            let address = |who: &str| Some(format!("{who}-id"));
            tell_prompts(&mut kept, stopped, now, address, |to, body| {
                assert_eq!(to, "watchman-id");
                told.borrow_mut().push(body.to_owned());
                sent()
            });
            told.into_inner()
        };
        let team = |at_ms| vec![("team-2".to_owned(), mark(at_ms))];
        assert!(
            look(&team(0), PROMPT_MS - 1, delivered).is_empty(),
            "just asked"
        );
        let gone = || Sent::NotHere("not here".into());
        assert_eq!(look(&team(0), PROMPT_MS, gone).len(), 1);
        let told = look(&team(0), 2 * PROMPT_MS, delivered);
        assert!(told[0].contains("`rally attach team-2`"), "{told:?}");
        assert!(told[0].contains("Never answer it"), "{told:?}");
        assert!(look(&team(0), 9 * PROMPT_MS, delivered).is_empty(), "once");
        assert_eq!(look(&team(1), 9 * PROMPT_MS, delivered).len(), 1, "another");
        let begins = Mark {
            kind: crate::prompts::NOT_BEGUN.into(),
            at_ms: 2,
        };
        let told = look(&[("team-3".into(), begins)], 9 * PROMPT_MS, delivered);
        assert!(
            told[0].contains("team-3 was started and hasn't begun"),
            "{told:?}"
        );
        assert!(told[0].contains("Never answer it"), "{told:?}");
        let own = vec![(WATCHMAN.to_owned(), mark(0))];
        assert!(look(&own, 9 * PROMPT_MS, delivered).is_empty());
    }

    #[test]
    fn what_reaches_nobody_is_said_and_never_called_well() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home::at(dir.path().join("r"));
        std::fs::create_dir_all(home.root().join("parts")).unwrap();
        let started = |can: &str| launch::started_for_test(&home, &[WATCHMAN, LAMPLIGHTER], can);
        let gb = 1u64 << 30;
        let low = Room {
            memory: Some(room::Space {
                free: gb,
                total: 16 * gb,
            }),
            ..Room::default()
        };
        let look = |open: bool| {
            let mut kept = Kept {
                open_since_ms: open.then_some(OPEN),
                ..read(&home)
            };
            for minute in 0..3 {
                let now = OPEN + minute * MINUTE_MS;
                let none = |_: &str| None;
                tell_room(&mut kept, &low, now, none, |_, _| unreachable!());
                kept.looked_ms = now;
            }
            parts::write_whole(&file(&home), &kept).unwrap();
        };
        started(r#"{"receive": false}"#);
        look(false);
        assert_eq!(unsent(&home), None, "no rally is open, so nothing is due");
        look(true);
        let (said, shown) = unsent(&home).unwrap();
        assert!(
            said.contains("Memory: 1.0 GB available of 16.0 GB"),
            "{said}"
        );
        assert!(
            said.contains("the Watchman's agent can't be sent messages"),
            "{said}"
        );
        assert!(shown[0].contains("running short"), "{shown:?}");
        // One that has them later is sent them, so only the waking is said.
        started(r#"{"receive": true, "wake": false}"#);
        let (said, shown) = unsent(&home).unwrap();
        assert!(
            said.contains("isn't woken") && !said.contains("Memory"),
            "{said}"
        );
        assert_eq!(shown, parts::UNSENT);
        started(r#"{"receive": true, "wake": true}"#);
        assert_eq!(unsent(&home), None);
    }

    #[test]
    fn each_is_told_at_its_own_pace_while_a_rally_is_open() {
        let mut kept = Kept::default();
        let mut told = Vec::new();
        for minutes in 0..=30 {
            let (next, sent) = at(kept, minutes, open(), false, delivered);
            kept = next;
            told.extend(sent.into_iter().map(|to| (minutes, to)));
        }
        let to = |minutes, who: &str| (minutes, format!("{who}-id"));
        assert_eq!(
            told,
            [
                to(10, WATCHMAN),
                to(15, LAMPLIGHTER),
                to(20, WATCHMAN),
                to(30, WATCHMAN),
                to(30, LAMPLIGHTER)
            ]
        );
        // Closed: nobody is told, however long it lasts.
        let (kept, sent) = at(kept, 900, Ok(json!({"open": null})), false, delivered);
        assert_eq!((kept.open_since_ms, sent), (None, vec![]));
    }

    #[test]
    fn a_second_waits_until_the_first_is_read() {
        let (kept, sent) = at(Kept::default(), 15, open(), false, delivered);
        assert_eq!(sent.len(), 2);
        let (kept, sent) = at(kept, 90, open(), true, delivered);
        assert!(sent.is_empty(), "{sent:?}");
        let (kept, sent) = at(kept, 91, open(), false, delivered);
        assert_eq!(sent.len(), 2, "one each, not one for every one missed");
        // A session started afresh hasn't got the unread one.
        let sent = RefCell::new(Vec::new());
        look_with(
            kept,
            OPEN + 200 * MINUTE_MS,
            open,
            |who| (who == WATCHMAN).then(|| "new-id".to_owned()),
            |_| Ok(true),
            |to, _| {
                sent.borrow_mut().push(to.to_owned());
                delivered()
            },
        );
        assert_eq!(
            sent.into_inner(),
            ["new-id"],
            "and none to one that can't hear"
        );
    }

    #[test]
    fn a_shortage_is_told_to_the_lamplighter_while_a_rally_is_open_and_once_even_after_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home::at(dir.path().join("r"));
        std::fs::create_dir_all(home.root().join("parts")).unwrap();
        let gb = 1u64 << 30;
        let low = Room {
            memory: Some(room::Space {
                free: gb,
                total: 16 * gb,
            }),
            ..Room::default()
        };
        let sent = RefCell::new(Vec::new());
        let look = |minute: i64, open: bool, answer: fn() -> Sent| {
            // As a restart leaves it: what the last one wrote, and nothing else.
            starting(&home, OPEN + minute * MINUTE_MS).unwrap();
            let mut kept = read(&home);
            kept.open_since_ms = open.then_some(OPEN);
            tell_room(
                &mut kept,
                &low,
                OPEN + minute * MINUTE_MS,
                |who| Some(format!("{who}-id")),
                |to, body| {
                    sent.borrow_mut().push((minute, to.to_owned()));
                    assert!(body.contains("Memory: 1.0 GB available"), "{body}");
                    answer()
                },
            );
            parts::write_whole(&file(&home), &kept).unwrap();
            kept
        };
        for minute in 0..5 {
            look(minute, false, delivered);
        }
        assert!(sent.borrow().is_empty(), "no rally is open");
        let kept = look(5, true, || Sent::NotHere("not running".into()));
        assert_eq!(kept.unreached[LAMPLIGHTER], "not running");
        for minute in 6..60 {
            look(minute, true, delivered);
        }
        // Another rally, the same shortage.
        look(60, false, delivered);
        look(61, true, delivered);
        let to = |minute| (minute, format!("{LAMPLIGHTER}-id"));
        assert_eq!(*sent.borrow(), [to(5), to(6)]);
    }

    #[test]
    fn a_ledger_that_stopped_answering_doesnt_stop_the_checks() {
        let down = || Err("refused".to_owned());
        let (kept, sent) = at(Kept::default(), 20, down(), false, delivered);
        assert!(sent.is_empty(), "nobody knows of a rally: {sent:?}");
        let (kept, _) = at(kept, 1, open(), false, delivered);
        let (kept, sent) = at(kept, 20, down(), false, delivered);
        assert_eq!(sent.len(), 2);
        assert_eq!(kept.failed.as_deref(), Some("refused"));
    }

    #[test]
    fn one_that_wasnt_there_is_tried_again_and_one_in_doubt_is_not() {
        let away = || Sent::NotHere("not running".into());
        let (kept, sent) = at(Kept::default(), 15, open(), false, away);
        assert_eq!((sent.len(), kept.last.len()), (2, 0));
        assert_eq!(kept.unreached[WATCHMAN], "not running");
        let doubt = || Sent::Failed("no answer".into());
        let (kept, sent) = at(kept, 16, open(), false, doubt);
        assert_eq!(sent.len(), 2);
        let (kept, sent) = at(kept, 17, open(), false, delivered);
        assert!(sent.is_empty() && kept.unreached.is_empty(), "{sent:?}");
    }

    #[test]
    fn one_just_started_is_well_and_one_that_never_looks_isnt() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home::at(dir.path().join("r"));
        std::fs::create_dir_all(home.root().join("parts")).unwrap();
        assert!(health(&home, OPEN).is_err(), "never started");
        starting(&home, OPEN).unwrap();
        assert_eq!(health(&home, OPEN + 1).unwrap(), "is starting");
        assert!(
            health(&home, OPEN + LATE_MS)
                .unwrap_err()
                .contains("hasn't looked yet")
        );

        // A long stop later: what the last one left isn't the new one's fault, and the clocks stay.
        let (kept, _) = at(Kept::default(), 15, open(), false, delivered);
        let kept = Kept {
            failed: Some("refused".into()),
            ..kept
        };
        parts::write_whole(&file(&home), &kept).unwrap();
        let later = OPEN + 900 * MINUTE_MS;
        assert!(health(&home, later).is_err());
        starting(&home, later).unwrap();
        assert!(health(&home, later).is_ok());
        let now = read(&home);
        assert_eq!(
            (&now.last, now.open_since_ms),
            (&kept.last, kept.open_since_ms)
        );
        assert!(!at(now, 901, open(), false, delivered).0.starting);
    }

    #[test]
    fn the_roles_say_how_often() {
        for (role, (_, every_ms)) in [
            include_str!("../roles/watchman.md"),
            include_str!("../roles/lamplighter.md"),
        ]
        .into_iter()
        .zip(EVERY)
        {
            let said = format!("every {} minutes while", every_ms / MINUTE_MS);
            assert!(role.contains(&said), "{said}");
        }
    }
}
