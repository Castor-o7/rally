//! `rally stalls`: prompts for the watchman, from Marshal's roster and Rally's records (RAL-7).
//!
//! Each row of the design's stall table (`docs/design.md`, "Stalls") is one rule here, and the
//! stall of 2026-10-30 is one more: every team waiting at once, each correctly, with nothing
//! recorded for a while. These are prompts, never conclusions. The roster's facts keep their own
//! labels: `wake: waiting` is observed and "probably wakeable", everything else on a roster row is
//! declared, and `wake: none` is no sign that a message would wake a session, not proof it's gone.
//!
//! The decisions are pure functions of what was read, so they're tested without Marshal, the
//! roadmaps or the ledger. How long a check-in lasts hasn't been agreed with the operator; the
//! caller passes `rally wake`'s `--quiet-after`, and without it the rules that need it say so.

use serde_json::{Value, json};

use crate::wake::Session;

/// An open blocker a team raised, as the ledger has it (declared).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Waiting {
    pub seq: u64,
    pub story: Option<String>,
    /// What it waits on: a team's name, such as `operator`, or a story.
    pub on: Option<String>,
    pub note: String,
}

/// What's known about one team.
#[derive(Clone, Debug, Default)]
pub struct Facts {
    pub name: String,
    /// The team's sessions on Marshal's roster.
    pub sessions: Vec<Session>,
    /// The team's declared state, such as `resting` or `blocked`.
    pub status: Option<String>,
    /// Each story the team holds, with its newest record's time.
    pub claims: Vec<(String, i64)>,
    /// The team's next ready story by `rally next`'s rule, if it has one.
    pub ready: Option<String>,
    /// Open blockers the team raised.
    pub blockers: Vec<Waiting>,
    /// Its claims whose story rides a batch the watchman is still gating (RAL-163).
    pub riding: Vec<Riding>,
    /// Stories of its that landed in a batch and have had no submit since (RAL-163): story,
    /// batch, and when it landed.
    pub owed: Vec<(String, u64, i64)>,
}

/// A claim whose story is a car in a batch still gating (RAL-163), as the watchman declared it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Riding {
    pub story: String,
    pub batch: u64,
    pub started_ms: i64,
    pub expect_minutes: Option<u32>,
    /// The batch it's built on, if that one ended without landing.
    pub built_on_unlanded: Option<u64>,
}

impl Riding {
    /// Why the watchman should look at its batch, if it should: past its expected time, or built
    /// on a batch that didn't land.
    fn worry(&self, now_ms: i64) -> Option<String> {
        let open_min = now_ms.saturating_sub(self.started_ms) / 60_000;
        if let Some(expect) = self.expect_minutes
            && open_min > i64::from(expect)
        {
            return Some(format!(
                "batch {} open {open_min} min, past the expected {expect}: is the gate alive?",
                self.batch
            ));
        }
        self.built_on_unlanded.map(|under| {
            format!(
                "batch {} is built on batch {under}, which didn't land",
                self.batch
            )
        })
    }
}

/// Whether a session is idle: by its declared activity, as `rally wake` judges it (RAL-66).
fn idle(session: &Session) -> bool {
    session.idle()
}

impl Facts {
    fn resting(&self) -> bool {
        self.status.as_deref() == Some("resting")
    }

    fn all_idle(&self) -> bool {
        !self.sessions.is_empty() && self.sessions.iter().all(idle)
    }

    fn wakeable(&self) -> bool {
        self.sessions.iter().any(Session::wakeable)
    }

    fn rides(&self, story: &str) -> bool {
        self.riding.iter().any(|r| r.story == story)
    }

    /// Whether every claim has gone without a record for `quiet_after_ms`. A claim riding a batch
    /// isn't quiet: it waits on the watchman (RAL-163).
    fn claims_quiet(&self, quiet_after_ms: u64, now_ms: i64) -> bool {
        let own: Vec<&(String, i64)> = self
            .claims
            .iter()
            .filter(|(story, _)| !self.rides(story))
            .collect();
        !own.is_empty()
            && own
                .iter()
                .all(|(_, last)| now_ms.saturating_sub(*last) >= quiet_after_ms as i64)
    }

    /// How Marshal labels what it says about this team, for the row.
    fn roster_says(&self) -> Value {
        if self.sessions.is_empty() {
            return json!({"sessions": 0, "note": "no session on Marshal's roster for this team"});
        }
        let rows: Vec<Value> = self
            .sessions
            .iter()
            .map(|session| {
                json!({
                    // The roster it came from (RAL-126).
                    "source": session.source,
                    "wake": session.wake,
                    "wake_kind": if session.wake.as_deref() == Some("waiting") { "observed" }
                                 else { "declared" },
                    "activity": session.activity, "activity_kind": "declared",
                })
            })
            .collect();
        json!({"sessions": rows.len(), "rows": rows})
    }
}

fn prompt(team: &Facts, row: &str, meaning: &str, action: &str, rally_says: Value) -> Value {
    json!({
        "team": team.name, "row": row, "likely_meaning": meaning, "action": action,
        "roster_says": team.roster_says(), "rally_says": rally_says,
        "note": "A prompt for the watchman, not a conclusion.",
    })
}

/// The stall table's rows that hold for one team, in the table's order.
pub fn flags(team: &Facts, quiet_after_ms: Option<u64>, now_ms: i64) -> Vec<Value> {
    let mut out = Vec::new();
    let claims: Vec<&str> = team
        .claims
        .iter()
        .map(|(story, _)| story.as_str())
        .collect();
    // Parked on its usage limit (MAR-165, RAL-258): every session of it ended a turn on the limit
    // and hasn't run since. Not stuck and not gone, and no message wakes it before the reset, so
    // it says so in place of "can't be woken".
    let limited = crate::wake::all_limited(&team.sessions);
    if let Some(until) = limited {
        // Nothing clears the limit at its reset, and the harness doesn't resume a session parked
        // on it by itself (seen on Murph, 12-18 and 12-20): past the reset, only its operator's
        // prompt runs it again, and a message waits unread until then. So that's the operator's
        // row. An unknown reset counts as not yet passed.
        let passed = until.is_some_and(|until| until <= now_ms);
        let (row, meaning, action) = if passed {
            (
                "past_limit_reset",
                "Past its usage limit's reset, and still parked",
                "Ask its operator to prompt it: nothing resumes it by itself, and a message waits \
                 unread until it runs",
            )
        } else {
            (
                "usage_limited",
                "At its usage limit",
                "Nothing to do before the reset; after it, it runs again only when its operator \
                 prompts it",
            )
        };
        out.push(prompt(
            team,
            row,
            meaning,
            action,
            json!({"claims": claims, "until_ms": until,
                   "why": crate::wake::limited_words(until, now_ms), "kind": "observed"}),
        ));
    }
    // Can't be woken, with an open claim.
    if !team.claims.is_empty() && !team.wakeable() && limited.is_none() {
        out.push(prompt(
            team,
            "cant_be_woken_with_claim",
            "Agent may be gone",
            "Ask the team or the operator, then reassign the work if it's gone. `wake: none` \
             isn't proof a session is gone.",
            json!({"claims": claims, "kind": "declared"}),
        ));
    }
    // Idle and wakeable, with a claim that missed its check-in.
    if team.all_idle()
        && team.wakeable()
        && quiet_after_ms.is_some_and(|after| team.claims_quiet(after, now_ms))
    {
        let quiet: Vec<Value> = team
            .claims
            .iter()
            .filter(|(story, _)| !team.rides(story))
            .map(|(story, last)| json!({"story": story, "quiet_ms": now_ms.saturating_sub(*last)}))
            .collect();
        out.push(prompt(
            team,
            "missed_check_in",
            "Possibly stuck",
            "Ask the team",
            json!({"claims": quiet, "kind": "declared"}),
        ));
    }
    // Riding a batch the watchman gates (RAL-163): a reason, not the team's stall. It asks the
    // watchman only when the batch is past its time or built on one that didn't land.
    let worries: Vec<Value> = team
        .riding
        .iter()
        .filter_map(|r| {
            r.worry(now_ms)
                .map(|why| json!({"story": r.story, "batch": r.batch, "why": why}))
        })
        .collect();
    if !worries.is_empty() {
        out.push(prompt(
            team,
            "riding_batch",
            "Waiting on the watchman's batch",
            "Watchman: look at the batch's gate; the team is waiting on it, not stuck",
            json!({"batches": worries, "kind": "declared"}),
        ));
    }
    // A story that landed in a batch with no submit since, past the check-in (RAL-163).
    if let Some(after) = quiet_after_ms {
        let owed: Vec<Value> = team
            .owed
            .iter()
            .filter(|(_, _, landed)| now_ms.saturating_sub(*landed) >= after as i64)
            .map(|(story, batch, landed)| {
                json!({"story": story, "batch": batch,
                       "since_landing_ms": now_ms.saturating_sub(*landed)})
            })
            .collect();
        if !owed.is_empty() {
            out.push(prompt(
                team,
                "owes_submit",
                "Landed, not yet submitted",
                "Ask the team to submit, with the landed commit as evidence",
                json!({"landed": owed, "kind": "declared"}),
            ));
        }
    }
    // Any, declared blocked.
    if team.status.as_deref() == Some("blocked") || !team.blockers.is_empty() {
        let on: Vec<Value> = team
            .blockers
            .iter()
            .map(|b| json!({"blocker": b.seq, "story": b.story, "on": b.on, "note": b.note}))
            .collect();
        out.push(prompt(
            team,
            "declared_blocked",
            "Real blocker",
            "Help or escalate",
            json!({"status": team.status, "blockers": on, "kind": "declared"}),
        ));
    }
    // Idle and wakeable, with no claim and a story ready. Resting after a story is normal.
    if team.claims.is_empty()
        && !team.resting()
        && team.all_idle()
        && team.wakeable()
        && let Some(story) = &team.ready
    {
        out.push(prompt(
            team,
            "out_of_work",
            "Out of assigned work",
            "Offer more",
            json!({"ready": story, "kind": "declared"}),
        ));
    }
    out
}

/// What a team is waiting on, or `None` if it's working: a session that isn't idle, or a claim
/// with a record inside the check-in.
fn waits_on(team: &Facts, quiet_after_ms: u64, now_ms: i64) -> Option<Value> {
    let busy = team.sessions.iter().any(|session| !idle(session));
    let live_claim = team
        .claims
        .iter()
        .any(|(_, last)| now_ms.saturating_sub(*last) < quiet_after_ms as i64);
    if busy || live_claim {
        return None;
    }
    let mut reasons = Vec::new();
    // Waiting on the watchman's batch, named as such (RAL-163).
    for r in &team.riding {
        reasons.push(json!({"on": "watchman", "story": r.story, "batch": r.batch,
            "why": format!("riding batch {}, open {} min", r.batch,
                           now_ms.saturating_sub(r.started_ms) / 60_000)}));
    }
    for blocker in &team.blockers {
        reasons.push(
            json!({"on": blocker.on, "story": blocker.story, "blocker": blocker.seq,
                            "note": blocker.note}),
        );
    }
    if reasons.is_empty() {
        let why = if team.resting() {
            "resting"
        } else if !team.claims.is_empty() {
            "a claim gone quiet"
        } else if team.ready.is_none() {
            "no ready story"
        } else {
            "a ready story nobody has taken"
        };
        reasons.push(json!({"on": null, "why": why}));
    }
    Some(json!({"team": team.name, "waiting_on": reasons}))
}

/// The stall of 2026-10-30: every team waiting at once, each for a good reason, and nothing
/// recorded for the check-in. No one team is a stall on its own, so this looks at all of them,
/// and names what each waits on. `last_record_ms` is the newest record in the ledger.
pub fn all_waiting(
    teams: &[Facts],
    last_record_ms: i64,
    quiet_after_ms: u64,
    now_ms: i64,
) -> Option<Value> {
    if teams.is_empty() || now_ms.saturating_sub(last_record_ms) < quiet_after_ms as i64 {
        return None;
    }
    let mut each = Vec::new();
    for team in teams {
        each.push(waits_on(team, quiet_after_ms, now_ms)?);
    }
    Some(json!({
        "row": "every_team_waiting",
        "likely_meaning": "Everyone is waiting, each correctly, so nothing moves",
        "action": "Say so to the operator, naming what each team waits on",
        "quiet_ms": now_ms.saturating_sub(last_record_ms),
        "teams": each,
        "note": "A prompt for the watchman, not a conclusion.",
    }))
}

/// The full report: each team's prompts, and the every-team-waiting check if a check-in length
/// was given.
pub fn report(
    teams: &[Facts],
    last_record_ms: i64,
    quiet_after_ms: Option<u64>,
    now_ms: i64,
) -> Value {
    let prompts: Vec<Value> = teams
        .iter()
        .flat_map(|team| flags(team, quiet_after_ms, now_ms))
        .collect();
    let everyone = match quiet_after_ms {
        Some(after) => all_waiting(teams, last_record_ms, after, now_ms).unwrap_or(Value::Null),
        None => Value::Null,
    };
    let check_in = match quiet_after_ms {
        Some(after) => json!({"quiet_after_ms": after}),
        None => json!({
            "quiet_after_ms": null,
            "note": "No check-in length was given (--quiet-after, as for `rally wake`), and none \
                     has been agreed with the operator, so missed check-ins and the \
                     every-team-waiting check aren't looked for.",
        }),
    };
    json!({
        "untrusted_text": crate::views::UNTRUSTED_TEXT,
        "now_ms": now_ms,
        "check_in": check_in,
        "prompts": prompts,
        "every_team_waiting": everyone,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIN: i64 = 60_000;
    const NOW: i64 = 1_000 * MIN;
    const QUIET: u64 = 20 * MIN as u64;

    fn session(activity: &str, wake: &str) -> Session {
        Session {
            session_id: None,
            activity: Some(activity.into()),
            wake: Some(wake.into()),
            source: None,
            limited_until_ms: None,
        }
    }

    fn idle() -> Vec<Session> {
        vec![session("idle", "waiting")]
    }

    fn rows(team: &Facts) -> Vec<String> {
        flags(team, Some(QUIET), NOW)
            .iter()
            .map(|row| row["row"].as_str().unwrap().to_owned())
            .collect()
    }

    fn team(name: &str) -> Facts {
        Facts {
            name: name.into(),
            sessions: idle(),
            ..Facts::default()
        }
    }

    fn riding(story: &str, batch: u64, started: i64, expect: Option<u32>) -> Riding {
        Riding {
            story: story.into(),
            batch,
            started_ms: started,
            expect_minutes: expect,
            built_on_unlanded: None,
        }
    }

    /// RAL-163: a claim riding the watchman's batch isn't a missed check-in; it's a reason, named
    /// in every-team-waiting, and asks the watchman only when the batch is past its time or built
    /// on one that didn't land.
    #[test]
    fn a_claim_riding_a_batch_waits_on_the_watchman_not_the_team() {
        let mut waiting = team("sleek-moth");
        waiting.claims = vec![("DSM-1".into(), NOW - 60 * MIN)];
        // Without a batch, a quiet claim from an idle team is a missed check-in.
        assert_eq!(rows(&waiting), ["missed_check_in"]);
        // Riding batch 54, within its expected time: no prompt at all.
        waiting.riding = vec![riding("DSM-1", 54, NOW - 30 * MIN, Some(50))];
        assert!(rows(&waiting).is_empty(), "{:?}", rows(&waiting));
        // Past its expected time: a prompt for the watchman, not the team.
        waiting.riding = vec![riding("DSM-1", 54, NOW - 60 * MIN, Some(50))];
        assert_eq!(rows(&waiting), ["riding_batch"]);
        let row = &flags(&waiting, Some(QUIET), NOW)[0];
        assert!(row["action"].as_str().unwrap().starts_with("Watchman"));
        assert!(
            row["rally_says"]["batches"][0]["why"]
                .as_str()
                .unwrap()
                .contains("open 60 min, past the expected 50: is the gate alive?")
        );
        // Built on a batch that didn't land.
        let mut under = riding("DSM-1", 55, NOW - 5 * MIN, None);
        under.built_on_unlanded = Some(54);
        waiting.riding = vec![under];
        let row = &flags(&waiting, Some(QUIET), NOW)[0];
        assert!(
            row["rally_says"]
                .to_string()
                .contains("built on batch 54, which didn't land")
        );
        // A second claim of its own, quiet and not riding, is still its own missed check-in.
        waiting.riding = vec![riding("DSM-1", 54, NOW - 30 * MIN, Some(50))];
        waiting.claims.push(("DSM-2".into(), NOW - 60 * MIN));
        let row = &flags(&waiting, Some(QUIET), NOW)[0];
        assert_eq!(row["row"], "missed_check_in");
        assert_eq!(row["rally_says"]["claims"].as_array().unwrap().len(), 1);
        assert_eq!(row["rally_says"]["claims"][0]["story"], "DSM-2");
    }

    /// RAL-163: every-team-waiting names the watchman's batch as what a riding team waits on.
    #[test]
    fn every_team_waiting_names_the_batch_a_team_rides() {
        let mut a = team("deft-pelican");
        a.claims = vec![("DSM-1".into(), NOW - 60 * MIN)];
        a.riding = vec![riding("DSM-1", 54, NOW - 40 * MIN, Some(50))];
        let mut b = team("vibrant-gull");
        b.status = Some("resting".into());
        let all = all_waiting(&[a, b], NOW - 30 * MIN, QUIET, NOW).unwrap();
        let reason = &all["teams"][0]["waiting_on"][0];
        assert_eq!(reason["on"], "watchman");
        assert_eq!(reason["why"], "riding batch 54, open 40 min");
    }

    /// RAL-163: a story landed in a batch with no submit since, past the check-in, asks the team.
    #[test]
    fn a_landed_story_with_no_submit_is_owed_after_the_check_in() {
        let mut owing = team("steely-ridge");
        owing.owed = vec![("DSM-3".into(), 52, NOW - 5 * MIN)];
        assert!(rows(&owing).is_empty(), "within the check-in");
        owing.owed = vec![("DSM-3".into(), 52, NOW - 30 * MIN)];
        assert_eq!(rows(&owing), ["owes_submit"]);
        let row = &flags(&owing, Some(QUIET), NOW)[0];
        assert_eq!(row["rally_says"]["landed"][0]["batch"], 52);
        // Without a check-in length, nothing is owed yet.
        assert!(flags(&owing, None, NOW).is_empty());
    }

    /// RAL-258: a team whose every session is at its usage limit gets `usage_limited`, with its
    /// reset, in place of `cant_be_woken_with_claim`, and isn't out of work; a team with one limited
    /// session and one live is neither.
    #[test]
    fn a_team_at_its_usage_limit_is_limited_not_unwakeable() {
        let limited = |until: Option<i64>| Session {
            limited_until_ms: until,
            ..session("idle", "limited")
        };
        let mut parked = team("rally");
        parked.sessions = vec![limited(Some(NOW + 65 * MIN)), limited(None)];
        parked.claims = vec![("RAL-1".into(), NOW - MIN)];
        assert_eq!(rows(&parked), ["usage_limited"]);
        let row = &flags(&parked, Some(QUIET), NOW)[0];
        assert_eq!(row["rally_says"]["until_ms"], NOW + 65 * MIN);
        assert_eq!(
            row["rally_says"]["why"],
            "at its usage limit: it resets 17:45 UTC"
        );
        parked.claims.clear();
        parked.ready = Some("RAL-2".into());
        assert_eq!(rows(&parked), ["usage_limited"], "not out of work");
        // One minute before the reset: still limited. One minute after, still parked: its
        // operator's row, with the time it passed.
        parked.sessions = vec![limited(Some(NOW + MIN))];
        assert_eq!(rows(&parked), ["usage_limited"]);
        parked.sessions = vec![limited(Some(NOW - MIN))];
        assert_eq!(rows(&parked), ["past_limit_reset"]);
        let row = &flags(&parked, Some(QUIET), NOW)[0];
        assert!(
            row["action"]
                .as_str()
                .unwrap()
                .starts_with("Ask its operator"),
            "{row}"
        );
        assert_eq!(
            row["rally_says"]["why"],
            "at its usage limit: past its reset at 16:39 UTC; it runs again only when its \
             operator prompts it"
        );
        // An unknown reset is limited, never past.
        parked.sessions = vec![limited(None)];
        assert_eq!(rows(&parked), ["usage_limited"]);

        let mut mixed = team("rally");
        mixed.sessions = vec![limited(None), session("idle", "waiting")];
        mixed.claims = vec![("RAL-1".into(), NOW - MIN)];
        assert!(rows(&mixed).is_empty(), "{:?}", rows(&mixed));
    }

    #[test]
    fn row_one_a_claim_no_session_can_be_woken_for() {
        let mut gone = team("rally");
        gone.sessions = vec![session("idle", "none")];
        gone.claims = vec![("RAL-1".into(), NOW - MIN)];
        assert_eq!(rows(&gone), ["cant_be_woken_with_claim"]);
        let row = &flags(&gone, Some(QUIET), NOW)[0];
        assert_eq!(row["roster_says"]["rows"][0]["wake_kind"], "declared");
        assert!(row["action"].as_str().unwrap().contains("isn't proof"));
        // No session on the roster at all is the same prompt.
        gone.sessions.clear();
        assert_eq!(rows(&gone), ["cant_be_woken_with_claim"]);
        // A wakeable session with the same claim isn't.
        gone.sessions = idle();
        assert!(rows(&gone).is_empty());
    }

    #[test]
    fn row_two_an_idle_team_whose_claim_missed_its_check_in() {
        let mut quiet = team("rally");
        quiet.claims = vec![("RAL-1".into(), NOW - 21 * MIN)];
        assert_eq!(rows(&quiet), ["missed_check_in"]);
        let row = &flags(&quiet, Some(QUIET), NOW)[0];
        assert_eq!(row["roster_says"]["rows"][0]["wake_kind"], "observed");
        assert_eq!(row["rally_says"]["claims"][0]["quiet_ms"], 21 * MIN);
        // Inside the check-in, or busy, or with no check-in agreed: nothing.
        quiet.claims = vec![("RAL-1".into(), NOW - 5 * MIN)];
        assert!(rows(&quiet).is_empty());
        quiet.claims = vec![("RAL-1".into(), NOW - 21 * MIN)];
        quiet.sessions = vec![session("busy", "waiting")];
        assert!(rows(&quiet).is_empty());
        quiet.sessions = idle();
        assert!(flags(&quiet, None, NOW).is_empty());
    }

    #[test]
    fn row_three_any_team_declared_blocked() {
        let mut blocked = team("rally");
        blocked.sessions = vec![session("busy", "none")];
        blocked.blockers = vec![Waiting {
            seq: 7,
            story: Some("RAL-1".into()),
            on: Some("operator".into()),
            note: "which design?".into(),
        }];
        assert_eq!(rows(&blocked), ["declared_blocked"]);
        assert_eq!(
            flags(&blocked, Some(QUIET), NOW)[0]["rally_says"]["blockers"][0]["on"],
            "operator"
        );
        // A declared state of blocked is enough on its own.
        let mut said = team("muster");
        said.status = Some("blocked".into());
        assert_eq!(rows(&said), ["declared_blocked"]);
    }

    #[test]
    fn row_four_an_idle_team_with_no_claim_and_a_story_ready() {
        let mut free = team("catapp");
        free.ready = Some("CAT-9".into());
        assert_eq!(rows(&free), ["out_of_work"]);
        // Busy, or nothing ready: nothing.
        free.sessions = vec![session("busy", "waiting")];
        assert!(rows(&free).is_empty());
        free.sessions = idle();
        free.ready = None;
        assert!(rows(&free).is_empty());
    }

    #[test]
    fn a_team_resting_after_a_story_isnt_flagged() {
        let mut resting = team("rally");
        resting.status = Some("resting".into());
        resting.ready = Some("RAL-2".into());
        assert!(rows(&resting).is_empty());
        let report = report(&[resting], NOW - MIN, Some(QUIET), NOW);
        assert_eq!(report["prompts"], json!([]));
    }

    /// Finding 21: three teams idle with no live claim, one blocked on the operator, one on the
    /// watchman, and one with no ready story, and 20 minutes with no record.
    fn october_30() -> Vec<Facts> {
        let mut paradox = team("ParadoxDetector");
        paradox.blockers = vec![Waiting {
            seq: 1,
            story: Some("PD-3".into()),
            on: Some("operator".into()),
            note: "a decision".into(),
        }];
        let mut muster = team("Muster");
        muster.blockers = vec![Waiting {
            seq: 2,
            story: None,
            on: Some("watchman".into()),
            note: "the quiet-point signal".into(),
        }];
        let catapp = team("catapp");
        vec![paradox, muster, catapp]
    }

    #[test]
    fn the_stall_of_2026_10_30_would_have_been_flagged() {
        let teams = october_30();
        let last = NOW - 20 * MIN;
        let report = report(&teams, last, Some(QUIET), NOW);
        let everyone = &report["every_team_waiting"];
        assert_eq!(everyone["row"], "every_team_waiting", "{report}");
        let on: Vec<Value> = everyone["teams"]
            .as_array()
            .unwrap()
            .iter()
            .map(|team| team["waiting_on"][0].clone())
            .collect();
        assert_eq!(on[0]["on"], "operator");
        assert_eq!(on[1]["on"], "watchman");
        assert_eq!(on[2]["why"], "no ready story");

        // One team working, and it isn't.
        let mut working = october_30();
        working[2].sessions = vec![session("busy", "waiting")];
        assert!(all_waiting(&working, last, QUIET, NOW).is_none());
        // A team with a fresh claim counts as working too.
        let mut claimed = october_30();
        claimed[2].claims = vec![("CAT-1".into(), NOW - 2 * MIN)];
        assert!(all_waiting(&claimed, NOW - 21 * MIN, QUIET, NOW).is_none());
        // Before the check-in has passed with no record, it isn't either.
        assert!(all_waiting(&teams, NOW - 10 * MIN, QUIET, NOW).is_none());
        // And with no check-in length agreed, it isn't looked for, and the report says why.
        let unagreed = super::report(&teams, last, None, NOW);
        assert!(unagreed["every_team_waiting"].is_null());
        assert!(
            unagreed["check_in"]["note"]
                .as_str()
                .unwrap()
                .contains("agreed")
        );
    }
}
