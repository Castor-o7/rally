//! The person's answers from the dashboard (RAL-284): recording one through the viewer's own
//! pairing, sending it to the team that asked, and saying how that went.
//!
//! The answer is a record. Whether it was sent isn't: that's the viewer's own note, in a private
//! file beside its key, and the ledger's answer stands without it. A team Marshal can't reach
//! finds the answer in the ledger, at `rally session-start` and `rally next`.

use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::home::Home;
use crate::marshal::Sent;

/// The most characters an answer may have, as the ledger has it.
pub const MAX_CHARS: usize = crate::ledger::MAX_ANSWER_CHARS;

/// How long an answer that couldn't be sent is tried again for.
pub const TRY_FOR_MS: i64 = 24 * 60 * 60 * 1000;

/// How often those are tried again.
pub const TRY_EVERY: Duration = Duration::from_secs(30);

/// How long the page waits to hear that its answer was sent, before it's told "waiting".
const REPLY_WITHIN: Duration = Duration::from_secs(6);

/// How many answers' notes are kept, newest first.
const NOTES_KEPT: usize = 500;

/// The most of the question's own text its answer repeats.
const QUESTION_CHARS: usize = 400;

/// What an answer is not, said with each one sent.
pub const NO_PERMISSION: &str =
    "This answers that question only. It gives no permission in Claude Code.";

/// How sending an answer to the team that asked went.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Delivery {
    /// Marshal took it. That isn't "read", which Rally can't know.
    Sent,
    /// Not sent yet, and tried again every [`TRY_EVERY`].
    Waiting,
    /// It won't be tried again.
    Unavailable,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Note {
    delivery: Delivery,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    why: Option<String>,
}

/// An answer as the page asked for it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Asked {
    pub item: u64,
    pub answer: String,
    /// The write's request key, so a retry records once.
    #[serde(default)]
    pub key: Option<String>,
    /// The answer the page was showing when the person chose to replace it.
    #[serde(default)]
    pub replaces: Option<u64>,
}

/// A refusal: the HTTP status, and a body with its `error`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refused {
    pub status: u16,
    pub body: Value,
}

fn refused(status: u16, error: impl Into<String>) -> Refused {
    Refused {
        status,
        body: json!({"error": error.into()}),
    }
}

/// The inbox with its closed items, as `/v1/inbox/all` gives it.
pub type ReadInbox = Box<dyn Fn() -> Result<Value, String> + Send + Sync>;
/// Writes a record's body under a request key: the service's status and its answer.
pub type Write = Box<dyn Fn(&Value, &str) -> Result<(u16, Value), String> + Send + Sync>;
/// Sends a message to whoever asked, given the open rally.
pub type SendTo = Box<dyn Fn(&Asker, &Value, &str) -> Sent + Send + Sync>;

/// Who an answer goes to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Asker {
    /// The names to try, best first: the session that asked, then its team.
    pub names: Vec<String>,
    /// When they asked, in milliseconds since the Unix epoch.
    pub at_ms: i64,
}

#[derive(Default)]
struct State {
    notes: BTreeMap<u64, Note>,
    /// Answers being sent now, so that none is sent twice.
    sending: HashSet<u64>,
    /// The newest answers this viewer gave, as last read, and the open rally.
    given: Vec<Value>,
    open: Value,
    /// Why this viewer can't answer; `None` once it can.
    cannot: Option<String>,
}

pub struct Answers {
    read: ReadInbox,
    write: Write,
    send: SendTo,
    file: PathBuf,
    state: Mutex<State>,
    /// One answer at a time, so that each is checked against the one before it.
    one: Mutex<()>,
}

fn held<T>(lock: &Mutex<T>) -> MutexGuard<'_, T> {
    lock.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Whether the person can answer this inbox row: a question or something to do, open or answered
/// before. Not a notice, nor an item Rally filed itself, which no team would hear the answer of.
pub fn answerable(row: &Value) -> bool {
    (row["from"] == "question" || row["item"] == "action")
        && row["raised_by"]["credential"] != crate::store::RALLY_ITSELF
        && (row["closed"].is_null() || !row["answer"].is_null())
}

/// Who to send a row's answer to.
fn asked_by(row: &Value) -> Asker {
    let mut names: Vec<String> = Vec::new();
    for name in ["name", "team"] {
        if let Some(name) = row["raised_by"][name].as_str().map(str::trim)
            && !name.is_empty()
            && !names.iter().any(|had| had.eq_ignore_ascii_case(name))
        {
            names.push(name.to_owned());
        }
    }
    Asker {
        names,
        at_ms: row["at_ms"].as_i64().unwrap_or(0),
    }
}

/// The message the team gets.
fn message(row: &Value) -> String {
    let question = row["note"].as_str().unwrap_or("");
    let mut short: String = question.chars().take(QUESTION_CHARS).collect();
    if short.len() < question.len() {
        short.push('…');
    }
    let replaces = if row["answer"]["replaced"].as_u64().unwrap_or(0) > 0 {
        "This replaces the earlier answer to the same question.\n"
    } else {
        ""
    };
    format!(
        "An answer given on Rally's dashboard (record {}), to what you raised at record {}.\n\
         You asked: {short}\nThe answer: {}\n{replaces}{NO_PERMISSION}",
        row["answer"]["seq"],
        row["seq"],
        row["answer"]["text"].as_str().unwrap_or(""),
    )
}

impl Answers {
    /// Answers kept track of in `file`, whose notes are read now. A file that can't be read is
    /// taken as empty: the worst that does is send an answer of the last day again, which names
    /// its record.
    pub fn new(read: ReadInbox, write: Write, send: SendTo, file: PathBuf) -> Self {
        let notes = std::fs::read_to_string(&file)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default();
        Self {
            read,
            write,
            send,
            file,
            state: Mutex::new(State {
                notes,
                cannot: Some("still reading the ledger".into()),
                ..State::default()
            }),
            one: Mutex::new(()),
        }
    }

    /// Takes in a read of the ledger: whether the service takes answers from this viewer, by its
    /// `/v1/whoami`, and which ones this viewer gave.
    pub fn look(&self, who: &Value, inbox: &Value, open: &Value) {
        let cannot = if who["viewer"] != true {
            Some("this viewer's pairing can't answer: pair it with `rally add-machine --viewer`")
        } else if who["answers"] != true {
            Some("the service doesn't take answers yet: start it with --answers")
        } else {
            None
        };
        let given = inbox["items"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|row| {
                row["answer"]["credential"].is_string()
                    && row["answer"]["credential"] == who["credential"]
            })
            .cloned()
            .collect();
        let mut state = held(&self.state);
        state.cannot = cannot.map(str::to_owned);
        state.given = given;
        state.open = open.clone();
    }

    /// What the page is told: whether it can offer an answer at all.
    pub fn status(&self) -> Value {
        match &held(&self.state).cannot {
            None => json!({"available": true}),
            Some(why) => json!({"available": false, "reason": why}),
        }
    }

    /// Adds to each row of the inbox whether it can be answered, and how sending its answer went.
    pub fn decorate(&self, inbox: &mut Value, now_ms: i64) {
        let state = held(&self.state);
        for row in inbox["items"].as_array_mut().into_iter().flatten() {
            row["answerable"] = json!(answerable(row));
            if row["answer"].is_object() {
                let (delivery, why) = delivery(&state, &row["answer"], now_ms);
                row["answer"]["delivery"] = json!(delivery);
                row["answer"]["delivery_note"] = json!(why);
            }
        }
    }

    /// Records the person's answer and sends it to the team that asked.
    pub fn answer(self: &Arc<Self>, asked: &Asked, now_ms: i64) -> Result<Value, Refused> {
        if let Some(why) = &held(&self.state).cannot {
            return Err(refused(403, why.clone()));
        }
        let text = asked.answer.trim();
        if text.is_empty() {
            return Err(refused(400, "an answer needs some words"));
        }
        if text.chars().count() > MAX_CHARS {
            return Err(refused(
                400,
                format!("an answer may have at most {MAX_CHARS} characters"),
            ));
        }
        let key = match &asked.key {
            Some(key) if crate::ledger::is_request_key(key) => key.clone(),
            Some(_) => {
                return Err(refused(400, "a key is 16 to 64 letters, digits, - or _"));
            }
            None => uuid::Uuid::new_v4().simple().to_string(),
        };
        let _one = held(&self.one);
        let mut row = self.row(asked.item)?;
        if !answerable(&row) {
            return Err(if row["closed"].is_null() {
                refused(400, "only a question or something to do can be answered")
            } else {
                closed_already(&row)
            });
        }
        let last = row["answer"].clone();
        if last["text"].as_str().is_some_and(|had| had.trim() == text) {
            let (delivery, why) = delivery(&held(&self.state), &last, now_ms);
            return Ok(json!({"recorded": last["seq"], "repeat": true,
                             "delivery": delivery, "delivery_note": why}));
        }
        if last.is_object() && asked.replaces != last["seq"].as_u64() {
            return Err(self.answered_already(row, now_ms));
        }
        let body = json!({"change": "answer", "item": asked.item, "text": text,
                          "via": "dashboard"});
        let (status, reply) = (self.write)(&body, &key).map_err(|why| {
            refused(
                502,
                format!("can't tell whether that was recorded, so send it again: {why}"),
            )
        })?;
        if status == 409 {
            // Someone answered or ticked it since it was read.
            let row = self.row(asked.item)?;
            return Err(if row["answer"].is_object() {
                self.answered_already(row, now_ms)
            } else {
                closed_already(&row)
            });
        }
        let Some(seq) = reply["recorded"].as_u64().filter(|_| status < 300) else {
            let why = reply["error"].as_str().unwrap_or("the service refused it");
            let status = if (400..500).contains(&status) {
                status
            } else {
                502
            };
            return Err(refused(status, why));
        };
        row["answer"] = json!({
            "seq": seq, "at_ms": now_ms, "text": text,
            "replaced": last["replaced"].as_u64().map_or(0, |before| before + 1),
        });
        let (told, hear) = mpsc::channel();
        let sender = self.clone();
        std::thread::spawn(move || {
            sender.deliver(&row);
            let _ = told.send(());
        });
        let _ = hear.recv_timeout(REPLY_WITHIN);
        let (delivery, why) = delivery(
            &held(&self.state),
            &json!({"seq": seq, "at_ms": now_ms}),
            now_ms,
        );
        Ok(json!({"recorded": seq, "delivery": delivery, "delivery_note": why}))
    }

    /// Sends the answers still waiting. Run every [`TRY_EVERY`].
    pub fn send_waiting(&self, now_ms: i64) {
        let waiting: Vec<Value> = {
            let state = held(&self.state);
            let given = state.given.iter();
            given
                .filter(|row| delivery(&state, &row["answer"], now_ms).0 == Delivery::Waiting)
                .cloned()
                .collect()
        };
        for row in waiting {
            self.deliver(&row);
        }
    }

    fn row(&self, item: u64) -> Result<Value, Refused> {
        let inbox = (self.read)().map_err(|why| refused(502, why))?;
        inbox["items"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|row| row["seq"] == item)
            .cloned()
            .ok_or_else(|| refused(404, format!("record {item} isn't in the operator's inbox")))
    }

    fn answered_already(&self, row: Value, now_ms: i64) -> Refused {
        let mut shown = json!({"items": [row]});
        self.decorate(&mut shown, now_ms);
        Refused {
            status: 409,
            body: json!({"error": "this was answered since the page showed it",
                         "answer": shown["items"][0]["answer"]}),
        }
    }

    /// Sends one answer, unless it's been sent or is being sent now.
    fn deliver(&self, row: &Value) {
        let Some(seq) = row["answer"]["seq"].as_u64() else {
            return;
        };
        let open = {
            let mut state = held(&self.state);
            let done = state
                .notes
                .get(&seq)
                .is_some_and(|note| note.delivery != Delivery::Waiting);
            if done || !state.sending.insert(seq) {
                return;
            }
            state.open.clone()
        };
        let note = match (self.send)(&asked_by(row), &open, &message(row)) {
            Sent::Delivered { .. } => Note {
                delivery: Delivery::Sent,
                why: None,
            },
            Sent::NotHere(why) => Note {
                delivery: Delivery::Waiting,
                why: Some(why),
            },
            // It may have arrived, so it's never sent a second time.
            Sent::Failed(why) => Note {
                delivery: Delivery::Unavailable,
                why: Some(why),
            },
        };
        let mut state = held(&self.state);
        state.sending.remove(&seq);
        state.notes.insert(seq, note);
        while state.notes.len() > NOTES_KEPT {
            state.notes.pop_first();
        }
        let text = serde_json::to_vec(&state.notes).unwrap_or_default();
        let whole = self.file.with_extension("new");
        if let Err(why) = crate::access::write_private(&whole, &text)
            .map_err(|why| why.to_string())
            .and_then(|()| std::fs::rename(&whole, &self.file).map_err(|why| why.to_string()))
        {
            eprintln!("rally: can't keep which answers were sent: {why}");
        }
    }
}

fn closed_already(row: &Value) -> Refused {
    Refused {
        status: 409,
        body: json!({"error": "this was closed without an answer", "closed": row["closed"]}),
    }
}

/// How sending `answer` stands, and why it isn't sent.
fn delivery(state: &State, answer: &Value, now_ms: i64) -> (Delivery, Option<String>) {
    let note = answer["seq"].as_u64().and_then(|seq| state.notes.get(&seq));
    let old = now_ms.saturating_sub(answer["at_ms"].as_i64().unwrap_or(0)) >= TRY_FOR_MS;
    match note {
        Some(note) if note.delivery != Delivery::Waiting => (note.delivery, note.why.clone()),
        note if old => (
            Delivery::Unavailable,
            Some(note.and_then(|note| note.why.clone()).unwrap_or_else(|| {
                "it wasn't sent within a day; the team finds it at its next start".into()
            })),
        ),
        Some(note) => (Delivery::Waiting, note.why.clone()),
        None => (Delivery::Waiting, None),
    }
}

/// Why a message wasn't sent, in words for the person, with the details in the viewer's log. They're logged when
/// they change rather than at every try.
fn not_sent(plain: String, details: &str) -> String {
    static LAST: Mutex<String> = Mutex::new(String::new());
    let mut last = held(&LAST);
    if *last != details {
        eprintln!("rally: an answer wasn't sent: {details}");
        details.clone_into(&mut last);
    }
    plain
}

/// Sends through Marshal's daemon at `address` to whoever asked. Its names are looked for in turn: as an agent that
/// `rally` started, by the session the launcher wrote down in `home` (RAL-289); then as a live session, or one whose
/// successor in the open rally is (RAL-199).
pub fn through_marshal(
    address: &str,
    home: Option<&Home>,
    asker: &Asker,
    open: &Value,
    body: &str,
) -> Sent {
    if let (Some(home), Some(first)) = (home, asker.names.first())
        && crate::launch::cannot_hear(home, first)
    {
        return Sent::Failed(
            // The page puts "Recorded, but it can't be sent: " in front.
            "this team's agent takes no messages, so it sees the answer when it next looks".into(),
        );
    }
    let roster = match crate::marshal::roster_at(address, Duration::from_secs(5)) {
        Ok(roster) => roster,
        Err(why) => {
            return Sent::NotHere(not_sent("Rally's messages aren't running".into(), &why));
        }
    };
    let sessions = roster["sessions"].as_array().cloned().unwrap_or_default();
    let live: Vec<String> = sessions
        .iter()
        .filter(|session| crate::shims::stale(session).is_none())
        .filter_map(|session| session["nickname"].as_str().map(str::to_owned))
        .collect();
    let mut details = "nobody is named as having asked".to_owned();
    for name in &asker.names {
        let launched = home
            .and_then(|home| crate::launch::address_of_then(home, name, asker.at_ms))
            // Marshal keeps the mail of a session it knows, so one that's stopped still gets it.
            .filter(|id| sessions.iter().any(|session| session["session_id"] == **id));
        let to = match launched {
            Some(id) => id,
            None => match crate::marshal::route(name, open, &live) {
                Ok(route) => route.to,
                Err(why) => {
                    details = why;
                    continue;
                }
            },
        };
        return match crate::marshal::send_from(address, "answers", &to, body) {
            Sent::Failed(why) => Sent::Failed(not_sent(
                "Rally can't tell whether it arrived. The team also finds it by itself".into(),
                &why,
            )),
            Sent::NotHere(why) => {
                Sent::NotHere(not_sent(format!("{name} couldn't be reached"), &why))
            }
            sent => sent,
        };
    }
    let who = asker.names.first().map_or("whoever asked", String::as_str);
    Sent::NotHere(not_sent(format!("{who} isn't running now"), &details))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::Ledger;
    use crate::record::{Kind, Record, Source};

    /// Who each message went to, and its text.
    type SentLog = Arc<Mutex<Vec<(Vec<String>, String)>>>;

    /// A ledger the answers are really applied to, and what was sent.
    struct Bench {
        answers: Arc<Answers>,
        ledger: Arc<Mutex<Ledger>>,
        sent: SentLog,
        reach: Arc<Mutex<Sent>>,
        dir: tempfile::TempDir,
    }

    fn write_to(
        ledger: &Mutex<Ledger>,
        credential: &str,
        name: &str,
        body: &Value,
    ) -> (u16, Value) {
        let mut ledger = held(ledger);
        let seq = ledger.last_seq() + 1;
        let source = Source {
            credential: credential.into(),
            declared_name: Some(name.into()),
            request: None,
        };
        let record = Record::new(Kind::Declared, source, 1_000, body.clone()).unwrap();
        match ledger.apply(seq, &record) {
            Ok(()) => (200, json!({"recorded": seq})),
            Err(error) => (409, json!({"error": error.to_string()})),
        }
    }

    fn who() -> Value {
        json!({"viewer": true, "answers": true, "credential": "dashboard"})
    }

    fn bench() -> Bench {
        let ledger = Arc::new(Mutex::new(Ledger::default()));
        for body in [
            json!({"change": "block", "team": "ral", "on_team": "operator", "note": "which?"}),
            json!({"change": "operator_item", "item": "notice", "team": "ral", "note": "fyi"}),
            json!({"change": "operator_item", "item": "action", "team": "ral", "note": "do it"}),
        ] {
            assert_eq!(write_to(&ledger, "a1", "calm-otter", &body).0, 200);
        }
        let sent = Arc::new(Mutex::new(Vec::new()));
        let reach = Arc::new(Mutex::new(Sent::Delivered {
            message_id: "m".into(),
            to_session_id: "s".into(),
        }));
        let dir = tempfile::tempdir().unwrap();
        let answers = Arc::new(again(&ledger, &sent, &reach, dir.path()));
        Bench {
            answers,
            ledger,
            sent,
            reach,
            dir,
        }
    }

    fn again(
        ledger: &Arc<Mutex<Ledger>>,
        sent: &SentLog,
        reach: &Arc<Mutex<Sent>>,
        dir: &std::path::Path,
    ) -> Answers {
        let (reads, writes) = (ledger.clone(), ledger.clone());
        let (sent, reach) = (sent.clone(), reach.clone());
        let answers = Answers::new(
            Box::new(move || Ok(crate::inbox::inbox(&held(&reads), true, 2_000))),
            Box::new(move |body, _| Ok(write_to(&writes, "dashboard", "operator", body))),
            Box::new(move |asker, _, body| {
                held(&sent).push((asker.names.clone(), body.to_owned()));
                held(&reach).clone()
            }),
            dir.join("answers-sent.json"),
        );
        look(&answers, ledger);
        answers
    }

    fn look(answers: &Answers, ledger: &Mutex<Ledger>) {
        let inbox = crate::inbox::inbox(&held(ledger), true, 2_000);
        answers.look(&who(), &inbox, &Value::Null);
    }

    fn ask(item: u64, answer: &str, replaces: Option<u64>) -> Asked {
        Asked {
            item,
            answer: answer.into(),
            key: None,
            replaces,
        }
    }

    #[test]
    fn an_answer_is_recorded_once_and_sent_with_what_it_isnt() {
        let bench = bench();
        let reply = bench.answers.answer(&ask(1, "the blue one", None), 2_000);
        assert_eq!(
            reply.unwrap(),
            json!({"recorded": 4, "delivery": "sent", "delivery_note": null})
        );
        let (names, body) = held(&bench.sent)[0].clone();
        assert_eq!(names, ["calm-otter", "ral"]);
        for part in [
            "record 4",
            "You asked: which?",
            "The answer: the blue one",
            NO_PERMISSION,
        ] {
            assert!(body.contains(part), "{part}: {body}");
        }
        assert!(!body.contains("replaces"), "{body}");

        // A double click: the same answer, neither recorded nor sent again.
        let twice = bench
            .answers
            .answer(&ask(1, "the blue one ", None), 2_000)
            .unwrap();
        assert_eq!(
            (&twice["recorded"], &twice["repeat"]),
            (&json!(4), &json!(true))
        );
        // Other words, from a page that hadn't shown the first answer, are refused with it.
        let unseen = bench
            .answers
            .answer(&ask(1, "green", None), 2_000)
            .unwrap_err();
        assert_eq!(unseen.status, 409);
        assert_eq!(unseen.body["answer"]["text"], "the blue one");
        assert_eq!(held(&bench.sent).len(), 1);
        // From one that had, they replace it, and the team is told so.
        let fixed = bench
            .answers
            .answer(&ask(1, "green", Some(4)), 2_000)
            .unwrap();
        assert_eq!(fixed["recorded"], 5);
        assert!(
            held(&bench.sent)[1]
                .1
                .contains("replaces the earlier answer")
        );
    }

    #[test]
    fn what_cant_be_answered_is_refused_and_writes_nothing() {
        let bench = bench();
        let status = |asked: &Asked| bench.answers.answer(asked, 2_000).unwrap_err().status;
        assert_eq!(status(&ask(2, "ok", None)), 400, "a notice");
        assert_eq!(status(&ask(99, "ok", None)), 404);
        assert_eq!(status(&ask(1, " ", None)), 400);
        assert_eq!(status(&ask(1, &"x".repeat(MAX_CHARS + 1), None)), 400);
        let tick = json!({"change": "close_item", "item": 3, "note": "done", "via": "viewer"});
        write_to(&bench.ledger, "a1", "operator", &tick);
        let ticked = bench
            .answers
            .answer(&ask(3, "ok", None), 2_000)
            .unwrap_err();
        assert_eq!(ticked.status, 409);
        assert_eq!(ticked.body["closed"]["note"], "done");

        for (who, says) in [
            (json!({"viewer": false, "answers": true}), "--viewer"),
            (json!({"viewer": true, "answers": false}), "--answers"),
        ] {
            bench.answers.look(&who, &json!({}), &Value::Null);
            let shown = bench.answers.status();
            assert_eq!(shown["available"], false);
            assert!(shown["reason"].as_str().unwrap().contains(says), "{shown}");
            assert_eq!(status(&ask(1, "ok", None)), 403);
        }
        assert_eq!(held(&bench.ledger).last_seq(), 4);
        assert!(held(&bench.sent).is_empty());
    }

    #[test]
    fn an_answer_nobody_could_be_sent_waits_and_is_sent_once_across_a_restart() {
        let bench = bench();
        *held(&bench.reach) = Sent::NotHere("calm-otter isn't there".into());
        let reply = bench.answers.answer(&ask(1, "yes", None), 2_000).unwrap();
        assert_eq!(reply["delivery"], "waiting");
        assert_eq!(reply["delivery_note"], "calm-otter isn't there");

        *held(&bench.reach) = Sent::Delivered {
            message_id: "m".into(),
            to_session_id: "s".into(),
        };
        let started = again(&bench.ledger, &bench.sent, &bench.reach, bench.dir.path());
        started.send_waiting(3_000);
        started.send_waiting(3_000);
        let after = again(&bench.ledger, &bench.sent, &bench.reach, bench.dir.path());
        after.send_waiting(3_000);
        assert_eq!(
            held(&bench.sent).len(),
            2,
            "one try that failed, one that didn't"
        );

        let mut shown = crate::inbox::inbox(&held(&bench.ledger), true, 3_000);
        after.decorate(&mut shown, 3_000);
        let row = |seq: u64| {
            let rows = shown["items"].as_array().unwrap();
            rows.iter().find(|row| row["seq"] == seq).unwrap().clone()
        };
        assert_eq!(row(1)["answer"]["delivery"], "sent");
        assert_eq!(row(1)["answerable"], true, "it can be corrected");
        assert_eq!(row(2)["answerable"], false);
        assert_eq!(row(3)["answerable"], true);
    }

    #[test]
    fn one_that_may_have_arrived_or_is_a_day_old_isnt_sent_again() {
        let bench = bench();
        *held(&bench.reach) = Sent::Failed("the connection dropped".into());
        let reply = bench.answers.answer(&ask(1, "yes", None), 2_000).unwrap();
        assert_eq!(reply["delivery"], "unavailable");
        look(&bench.answers, &bench.ledger);
        bench.answers.send_waiting(3_000);
        assert_eq!(held(&bench.sent).len(), 1);

        *held(&bench.reach) = Sent::NotHere("no daemon".into());
        bench.answers.answer(&ask(3, "yes", None), 2_000).unwrap();
        look(&bench.answers, &bench.ledger);
        bench.answers.send_waiting(2_000 + TRY_FOR_MS);
        assert_eq!(held(&bench.sent).len(), 2);
    }
}
