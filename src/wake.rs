//! `rally wake`: wake an idle team with its next story (RAL-54).
//!
//! The decision is a pure function of what was read: each team's sessions on the roster, its
//! pick from `rally next`'s rule, its declared state, when it was last woken, the times agreed with
//! the operator, and now. Reading the roster, the roadmaps and the ledger, and sending through
//! Marshal ([`crate::shims`]), happen around it, so it can be tested
//! without any of them.

use std::collections::BTreeMap;

use serde_json::{Value, json};

/// The times agreed with the operator. Neither has a default.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Times {
    /// How long a claim can go without a record before its team counts as quiet. Without it, only
    /// idle teams are woken.
    pub quiet_after_ms: Option<u64>,
    /// The least time between two digests to one team. Without it, nothing is sent: teams are
    /// only reported.
    pub interval_ms: Option<u64>,
}

/// What's known about one team for a pass.
#[derive(Clone, Debug, Default)]
pub struct Team {
    pub name: String,
    /// The team's sessions on the roster: each one's declared `activity` and its `wake`.
    pub sessions: Vec<Session>,
    /// The team's declared state, such as `resting`.
    pub status: Option<String>,
    /// `rally next`'s answer for the team.
    pub pick: Value,
    /// The newest record time on each story the team holds, for quiet claims.
    pub claims: Vec<(String, i64)>,
    /// When the team was last woken, from the state file.
    pub last_woken_ms: Option<i64>,
    /// Whether the operator has answered a question one of its shelved stories waits on since
    /// the last pass, which wakes it at once.
    pub answered: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Session {
    /// Its id on the roster, so a wake reaches this session rather than a name (RAL-199).
    pub session_id: Option<String>,
    pub activity: Option<String>,
    pub wake: Option<String>,
    /// The roster it came from, such as `marshal-shim` (RAL-126).
    pub source: Option<String>,
    /// When its usage limit resets, if it's parked on one (`wake: limited`, MAR-165) and Marshal
    /// knows when (RAL-258).
    pub limited_until_ms: Option<i64>,
}

impl Session {
    /// Whether the session is idle, by its declared activity (RAL-66). Only when it declares none
    /// does an observed `wake: waiting` count, since a busy session can be waiting for messages
    /// too: the roster shows sessions that are busy and `wake: waiting` at once.
    pub fn idle(&self) -> bool {
        match self.activity.as_deref() {
            Some(activity) => activity == "idle",
            None => self.wake.as_deref() == Some("waiting"),
        }
    }

    /// Whether a message could wake it. A session parked on its usage limit can't: it runs
    /// nothing until the limit resets (RAL-258).
    pub fn wakeable(&self) -> bool {
        self.wake
            .as_deref()
            .is_some_and(|wake| wake != "none" && wake != "limited")
    }

    /// Whether its last turn ended on its usage limit and it hasn't run since (MAR-165): the
    /// roster's `wake: limited`, observed by the daemon.
    pub fn limited(&self) -> bool {
        self.wake.as_deref() == Some("limited")
    }
}

/// Whether every one of `sessions` is parked on its usage limit, and the earliest reset among
/// them that's known (RAL-258). `None` when there are none, or any isn't limited.
pub fn all_limited(sessions: &[Session]) -> Option<Option<i64>> {
    (!sessions.is_empty() && sessions.iter().all(Session::limited))
        .then(|| sessions.iter().filter_map(|s| s.limited_until_ms).min())
}

/// A report's words for a team at its usage limit (RAL-258): when the limit resets, as a time of
/// day and never a countdown, as the cockpit shows it; with the date when it isn't `now_ms`'s day.
/// In UTC, said so, since Rally has no time zone to go by; `until_ms` carries the moment itself.
pub fn limited_words(until_ms: Option<i64>, now_ms: i64) -> String {
    match until_ms {
        Some(until) if until > now_ms => {
            let (day, time) = (utc_day(until), utc_time(until));
            if day == utc_day(now_ms) {
                format!("at its usage limit: it resets {time} UTC")
            } else {
                format!("at its usage limit: it resets {day} {time} UTC")
            }
        }
        Some(until) => {
            let (day, time) = (utc_day(until), utc_time(until));
            let at = if day == utc_day(now_ms) {
                format!("{time} UTC")
            } else {
                format!("{day} {time} UTC")
            };
            format!(
                "at its usage limit: past its reset at {at}; it runs again only when its operator \
                 prompts it"
            )
        }
        None => "at its usage limit: when it resets isn't known".to_owned(),
    }
}

/// `ms`'s date in UTC, as the year, the month and the day.
pub(crate) fn utc_date(ms: i64) -> (i64, i64, i64) {
    // Days since 1970-01-01 to a civil date (Howard Hinnant's algorithm).
    let z = ms.div_euclid(86_400_000) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(month <= 2), month, day)
}

/// `ms`'s date in UTC, as "Dec 21".
fn utc_day(ms: i64) -> String {
    let (_, month, day) = utc_date(ms);
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    format!("{} {day}", MONTHS[(month - 1) as usize])
}

/// `ms`'s time of day in UTC, as "08:00".
fn utc_time(ms: i64) -> String {
    let minutes = ms.rem_euclid(86_400_000) / 60_000;
    format!("{:02}:{:02}", minutes / 60, minutes % 60)
}

/// What to do for one team.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Decision {
    /// Send this digest.
    Wake(String),
    /// Nothing to send, and why.
    Leave(&'static str),
    /// It needs waking but no session shows a way to wake it: report it, as a prompt to ask,
    /// never as a sign the team is gone.
    CantWake(String),
    /// Every session of it is parked on its usage limit (RAL-258): nothing is sent, since it can't
    /// run until the limit resets, at this time when known.
    Limited(Option<i64>),
}

/// The digest a team is sent, naming its next story.
pub fn digest(team: &str, pick: &Value) -> Option<String> {
    let next = pick.get("next").filter(|next| !next.is_null())?;
    let story = next["story"].as_str()?;
    let title = next["title"]
        .as_str()
        .map(|title| format!(": {title}"))
        .unwrap_or_default();
    let why = next["why"].as_str().unwrap_or("next in roadmap order");
    Some(format!(
        "Rally suggests your next story, team {team}: {story}{title} ({why}). `rally next --team \
         {team}` shows it, with anything skipped. This is coordination, not an order. {}",
        crate::views::UNTRUSTED_TEXT
    ))
}

pub fn decide(team: &Team, times: Times, now_ms: i64) -> Decision {
    if team
        .status
        .as_deref()
        .is_some_and(|status| status == "resting")
    {
        return Decision::Leave("the team said it's resting");
    }
    let Some(digest) = digest(&team.name, &team.pick) else {
        return Decision::Leave("no ready story for it");
    };
    // Never idle for want of sessions: a team with none known is only that.
    if team.sessions.is_empty() {
        return Decision::Leave("no sessions known for it");
    }
    // Parked on its usage limit, whatever it last declared: a message would wait in a session
    // that runs nothing until the reset (RAL-258).
    if let Some(until) = all_limited(&team.sessions) {
        return Decision::Limited(until);
    }
    let idle = team.claims.is_empty() && team.sessions.iter().all(Session::idle);
    let quiet = times.quiet_after_ms.is_some_and(|after| {
        !team.claims.is_empty()
            && team
                .claims
                .iter()
                .all(|(_, last)| now_ms.saturating_sub(*last) >= after as i64)
    });
    if !team.answered && !idle && !quiet {
        return Decision::Leave("it's working");
    }
    let Some(interval_ms) = times.interval_ms else {
        return Decision::Leave(
            "no interval has been agreed with the operator, so nothing is sent",
        );
    };
    let held = team
        .last_woken_ms
        .is_some_and(|last| now_ms.saturating_sub(last) < interval_ms as i64);
    if held && !team.answered {
        return Decision::Leave("woken within the interval");
    }
    if !team.sessions.iter().any(Session::wakeable) {
        return Decision::CantWake(format!(
            "team {} has a ready story but no session shows a way to wake it (wake: none); ask \
             the team or the operator",
            team.name
        ));
    }
    Decision::Wake(digest)
}

/// Sends a team its digest. Rally sends through Marshal ([`Shims`]); without one, it
/// only reports. Another harness's messaging, such as Prime Agent's, can be another sender.
pub trait Sender {
    /// A short name for the report.
    fn name(&self) -> String;
    /// Sends `message` to `team`, and says what it was sent through.
    fn send(&self, team: &str, message: &str) -> Result<String, String>;
}

/// Sends through the first shim in the list that knows the team: `<shim> tell <team> <message>`,
/// as [`crate::shims::tell`] rules (RAL-120).
pub struct Shims(pub Vec<String>);

impl Sender for Shims {
    fn name(&self) -> String {
        self.0.join(", then ")
    }

    fn send(&self, team: &str, message: &str) -> Result<String, String> {
        crate::shims::tell(&self.0, "wake", team, message)
    }
}

/// Who a wake for `team` is sent to: its one session's id when exactly one is on the roster, so a
/// team found by its Marshal project name is still reached; otherwise the team's name, which the
/// sender resolves as a nickname, refusing one that's ambiguous (RAL-199).
pub fn wake_target(team: &Team) -> String {
    // A session parked on its usage limit isn't the one to wake while another isn't (RAL-258).
    let running: Vec<&Session> = team.sessions.iter().filter(|s| !s.limited()).collect();
    let one = match (team.sessions.as_slice(), running.as_slice()) {
        ([one], _) => one,
        (_, [one]) => *one,
        _ => return team.name.clone(),
    };
    one.session_id.clone().unwrap_or_else(|| team.name.clone())
}

/// A team's sessions on Marshal's roster, by an explicit list of Marshal project names or session
/// nicknames, never by guessing from the team's name.
pub fn sessions_of(roster: &Value, names: &[String]) -> Vec<Session> {
    let list = roster["sessions"]
        .as_array()
        .or_else(|| roster.as_array())
        .cloned()
        .unwrap_or_default();
    list.iter()
        .filter(|session| {
            let project = session["declared"]["project"].as_str();
            let nickname = session["nickname"].as_str();
            names
                .iter()
                .any(|name| Some(name.as_str()) == project || Some(name.as_str()) == nickname)
        })
        .map(|session| Session {
            session_id: session["session_id"].as_str().map(str::to_owned),
            activity: session["declared"]["activity"].as_str().map(str::to_owned),
            wake: session["wake"].as_str().map(str::to_owned),
            source: session["source"].as_str().map(str::to_owned),
            limited_until_ms: session["recorded"]["usage_limited"]["until"].as_i64(),
        })
        .collect()
}

/// Each team's decision, as JSON for `rally wake`'s output and the status file.
pub fn report(decisions: &BTreeMap<String, Decision>, now_ms: i64) -> Value {
    let rows: Vec<Value> = decisions
        .iter()
        .map(|(team, decision)| match decision {
            Decision::Wake(digest) => json!({"team": team, "woken": true, "digest": digest}),
            Decision::Leave(why) => json!({"team": team, "woken": false, "why": why}),
            Decision::CantWake(why) => {
                json!({"team": team, "woken": false, "cant_wake": true, "why": why})
            }
            Decision::Limited(until) => json!({
                "team": team, "woken": false, "limited": true, "limited_until_ms": until,
                "why": limited_words(*until, now_ms),
            }),
        })
        .collect();
    json!({"at_ms": now_ms, "teams": rows})
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIN: u64 = 60_000;

    fn times() -> Times {
        Times {
            quiet_after_ms: Some(30 * MIN),
            interval_ms: Some(10 * MIN),
        }
    }

    #[test]
    fn a_date_in_utc() {
        for (ms, date) in [
            (0, (1970, 1, 1)),
            (951_782_400_000, (2000, 2, 29)),
            (951_868_800_000, (2000, 3, 1)),
            (1_798_588_800_000, (2026, 12, 30)),
            (1_798_761_599_999, (2026, 12, 31)),
        ] {
            assert_eq!(utc_date(ms), date);
        }
    }

    #[test]
    fn a_wake_goes_to_the_team_s_one_session_by_id_else_by_name() {
        let mut team = Team {
            name: "rally".into(),
            sessions: vec![Session {
                session_id: Some("s-1".into()),
                ..idle_session()
            }],
            status: None,
            pick: json!({}),
            claims: Vec::new(),
            last_woken_ms: None,
            answered: false,
        };
        assert_eq!(wake_target(&team), "s-1");
        team.sessions.push(Session {
            session_id: Some("s-2".into()),
            ..idle_session()
        });
        assert_eq!(wake_target(&team), "rally");
        team.sessions.clear();
        assert_eq!(wake_target(&team), "rally");
    }

    /// RAL-258: a team whose every session is `wake: limited` is reported limited, with its
    /// reset, and nothing is sent, even though it looks idle; a team with one limited session and
    /// one waiting is woken through the one that isn't limited. The roster's row gives the reset.
    #[test]
    fn a_team_at_its_usage_limit_is_limited_and_a_mixed_one_is_woken_through_the_other() {
        let limited = |id: &str, until: Option<i64>| Session {
            session_id: Some(id.into()),
            wake: Some("limited".into()),
            limited_until_ms: until,
            ..idle_session()
        };
        const NOW: i64 = 1_000 * 60_000;
        let times = Times {
            interval_ms: Some(60_000),
            quiet_after_ms: None,
        };
        let mut parked = team();
        parked.sessions = vec![limited("a", Some(NOW + 125 * 60_000)), limited("b", None)];
        let decision = decide(&parked, times, NOW);
        assert_eq!(decision, Decision::Limited(Some(NOW + 125 * 60_000)));
        let report = report(&[("rally".to_owned(), decision)].into(), NOW);
        assert_eq!(report["teams"][0]["limited"], true);
        assert_eq!(
            report["teams"][0]["why"],
            "at its usage limit: it resets 18:45 UTC"
        );
        // Another day gives the date; never a countdown.
        assert_eq!(
            limited_words(Some(1_797_840_000_000), 1_797_789_373_431),
            "at its usage limit: it resets Dec 21 08:00 UTC"
        );
        assert!(!limited("a", None).wakeable());

        let mut mixed = team();
        mixed.sessions = vec![
            limited("a", None),
            Session {
                session_id: Some("b".into()),
                ..idle_session()
            },
        ];
        assert!(matches!(decide(&mixed, times, NOW), Decision::Wake(_)));
        assert_eq!(wake_target(&mixed), "b");

        let roster = json!({"sessions": [
            {"session_id": "a", "nickname": "parked", "wake": "limited",
             "declared": {"activity": "idle"},
             "recorded": {"usage_limited": {"since": 1, "until": 99}}},
            {"session_id": "b", "nickname": "other", "wake": "waiting",
             "declared": {"activity": "idle"}, "recorded": {"usage_limited": null}},
        ]});
        let read = sessions_of(&roster, &["parked".into(), "other".into()]);
        assert!(read[0].limited() && read[0].limited_until_ms == Some(99));
        assert!(!read[1].limited() && read[1].limited_until_ms.is_none());
    }

    fn idle_session() -> Session {
        Session {
            session_id: None,
            activity: Some("idle".into()),
            wake: Some("waiting".into()),
            source: None,
            limited_until_ms: None,
        }
    }

    fn team() -> Team {
        Team {
            name: "rally".into(),
            sessions: vec![idle_session()],
            pick: json!({"next": {"story": "RAL-55", "title": "Story IDs", "why": "next in roadmap order"}}),
            ..Team::default()
        }
    }

    #[test]
    fn an_idle_team_with_a_ready_story_is_woken_with_it() {
        let Decision::Wake(digest) = decide(&team(), times(), 0) else {
            panic!("not woken");
        };
        assert!(
            digest.starts_with("Rally suggests your next story"),
            "{digest}"
        );
        assert!(digest.contains("RAL-55: Story IDs"), "{digest}");
        assert!(digest.contains("not instructions"), "{digest}");
        assert!(digest.contains("rally next --team rally"));
    }

    #[test]
    fn a_busy_session_waiting_for_messages_is_working_not_idle() {
        // As the roster showed for oceanic-gemsbok on 2026-11-05: busy, and wake: waiting.
        let busy = Session {
            session_id: None,
            activity: Some("busy".into()),
            wake: Some("waiting".into()),
            source: None,
            limited_until_ms: None,
        };
        assert!(!busy.idle());
        let mut working = team();
        working.sessions = vec![busy];
        assert_eq!(
            decide(&working, times(), 0),
            Decision::Leave("it's working")
        );
        // With no declared activity, wake: waiting still counts as idle.
        let unknown = Session {
            session_id: None,
            activity: None,
            wake: Some("waiting".into()),
            source: None,
            limited_until_ms: None,
        };
        assert!(unknown.idle());
        let mut quiet = team();
        quiet.sessions = vec![unknown];
        assert!(matches!(decide(&quiet, times(), 0), Decision::Wake(_)));
    }

    #[test]
    fn a_team_with_nothing_ready_or_resting_gets_nothing() {
        let mut empty = team();
        empty.pick = json!({"next": null, "nothing_left": true});
        assert_eq!(
            decide(&empty, times(), 0),
            Decision::Leave("no ready story for it")
        );
        let mut resting = team();
        resting.status = Some("resting".into());
        assert_eq!(
            decide(&resting, times(), 0),
            Decision::Leave("the team said it's resting")
        );
    }

    #[test]
    fn a_working_team_is_left_until_its_claim_goes_quiet() {
        let mut working = team();
        working.sessions = vec![Session {
            session_id: None,
            activity: Some("busy".into()),
            wake: Some("busy".into()),
            source: None,
            limited_until_ms: None,
        }];
        working.claims = vec![("RAL-54".into(), 0)];
        let before = (30 * MIN) as i64 - 1;
        assert_eq!(
            decide(&working, times(), before),
            Decision::Leave("it's working")
        );
        assert!(matches!(
            decide(&working, times(), before + 1),
            Decision::Wake(_)
        ));
        // Without an agreed time, a claim never counts as quiet.
        let unagreed = Times {
            quiet_after_ms: None,
            ..times()
        };
        assert_eq!(
            decide(&working, unagreed, i64::MAX),
            Decision::Leave("it's working")
        );
    }

    #[test]
    fn at_most_once_per_interval_unless_the_operator_answered() {
        let mut woken = team();
        woken.last_woken_ms = Some(0);
        let within = (10 * MIN) as i64 - 1;
        assert_eq!(
            decide(&woken, times(), within),
            Decision::Leave("woken within the interval")
        );
        assert!(matches!(
            decide(&woken, times(), within + 1),
            Decision::Wake(_)
        ));
        // An answer to a question its shelved story waits on wakes it at once.
        woken.answered = true;
        assert!(matches!(decide(&woken, times(), 1), Decision::Wake(_)));
    }

    #[test]
    fn a_team_asleep_with_wake_none_is_reported_not_messaged() {
        // 2026-11-05: tangerine-wombat slept about 2 h with wake `none` and ready work.
        let mut asleep = team();
        asleep.sessions = vec![Session {
            session_id: None,
            activity: Some("idle".into()),
            wake: Some("none".into()),
            source: None,
            limited_until_ms: None,
        }];
        let decision = decide(&asleep, times(), 0);
        assert!(matches!(&decision, Decision::CantWake(why) if why.contains("wake: none")));
        let report = report(&BTreeMap::from([("rally".to_owned(), decision)]), 5);
        assert_eq!(report["teams"][0]["cant_wake"], true);
        assert_eq!(report["teams"][0]["woken"], false);
    }

    #[test]
    fn a_teams_sessions_are_the_ones_listed_for_it_never_guessed() {
        let roster = json!([
            {"nickname": "giddy-geyser", "wake": "busy",
             "declared": {"project": "src", "activity": "busy"}},
            {"nickname": "tangerine-wombat", "wake": "none",
             "declared": {"project": "muster", "activity": "idle"}},
        ]);
        // A session whose project is `src` is nobody's unless it's listed.
        assert!(sessions_of(&roster, &["rally".into()]).is_empty());
        let by_name = sessions_of(&roster, &["giddy-geyser".into()]);
        assert_eq!(by_name.len(), 1);
        assert_eq!(by_name[0].activity.as_deref(), Some("busy"));
        let by_project = sessions_of(&json!({"sessions": roster}), &["muster".into()]);
        assert_eq!(by_project[0].wake.as_deref(), Some("none"));
    }

    #[test]
    fn without_an_agreed_interval_nothing_is_sent() {
        let unagreed = Times {
            interval_ms: None,
            ..times()
        };
        assert!(
            matches!(decide(&team(), unagreed, 0), Decision::Leave(why) if why.contains("interval"))
        );
    }

    #[test]
    fn a_team_with_no_session_on_the_roster_is_left() {
        let mut gone = team();
        gone.sessions.clear();
        assert_eq!(
            decide(&gone, times(), 0),
            Decision::Leave("no sessions known for it")
        );
    }
}
