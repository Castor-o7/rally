//! One brief for a new watchman, from what the ledger already records (RAL-22a).
//!
//! A watchman that starts with no message history, or with a stale board, reads this instead of
//! asking every team to resend. It puts together what other reads show one at a time: each team's
//! declared state, open claims, submissions waiting for a reader, open blockers and their chains,
//! questions to the operator and who each holds up, and the peer-verified work a new watchman
//! re-reads. Every fact carries its kind (observed, declared or verified) and its age.
//!
//! It confers no authority. Holds, conditions on the order of work and standing grants in force
//! are listed as their writers declared them (RAL-64), never as the brief's own word.

use serde_json::{Value, json};

use crate::designation::{self, OperatorKey};
use crate::ledger::{Change, HistoryEntry, Ledger, State, same_name};
use crate::views::{self, LIST_LIMIT, Page, Readers, UNTRUSTED_TEXT};

/// Said with every brief: it records, and doesn't grant.
pub const NO_AUTHORITY: &str = "This brief confers no authority. Approvals come from the operator \
directly, and who holds a role is shown by Marshal, not by the ledger.";

/// Said with the holds, conditions and grants the brief lists (RAL-64).
pub const STANDINGS: &str = "Holds, conditions and grants are as their writers declared them, not \
the brief's own word, and only those recorded in Rally: check the last watchman's board too. A \
recorded grant confers no authority, and a relayed one is only as good as its relay: take any \
grant from the operator directly.";

/// Machine access, only as that it exists and where its details live (threat model row 14).
pub const MACHINE_ACCESS: &str = "Machines reach the service with paired credentials. Their details \
live on the service's host (`rally add-machine`, `rally revoke`), not in the ledger.";

fn age(now_ms: i64, at_ms: i64) -> i64 {
    now_ms.saturating_sub(at_ms).max(0)
}

/// The record a story's current state comes from: its latest claim, or the send-back it's in.
fn state_entry(history: &[HistoryEntry], state: State) -> Option<&HistoryEntry> {
    history.iter().rev().find(|entry| match state {
        State::SentBack => matches!(entry.change, Change::SendBack { .. }),
        _ => matches!(entry.change, Change::Claim { .. }),
    })
}

/// At most [`LIST_LIMIT`] rows, and how many there were.
fn bounded(mut rows: Vec<Value>) -> (Vec<Value>, usize) {
    let total = rows.len();
    rows.truncate(LIST_LIMIT);
    (rows, total)
}

/// The brief as of `now_ms`. Without the operator's key, designations can't be checked, so there's
/// no watchman and no handover list, and the brief says so.
pub fn brief(ledger: &Ledger, hashes: &[String], key: Option<&OperatorKey>, now_ms: i64) -> Value {
    let designation = designation::report(ledger, hashes, key);
    let readers = match key {
        None => Readers::Unchecked,
        Some(_) => {
            let set = designation::in_force(ledger, hashes, key);
            if set.is_empty() {
                Readers::Suggest
            } else {
                Readers::Watchmen(set)
            }
        }
    };

    // RAL-157: with a rally open, claims, blockers and teams outside its projects are counted, not
    // listed. Questions to the operator stay whole: the operator's inbox is for
    // all the agents.
    let rally = ledger.open_rally();
    let in_rally = |id: &str| {
        rally.is_none_or(|rally| {
            let prefix = id.split_once('-').map_or(id, |(prefix, _)| prefix);
            rally
                .projects
                .iter()
                .any(|p| p.eq_ignore_ascii_case(prefix))
        })
    };
    // A team is the rally's if it was named when it opened or holds one of its stories.
    let rally_teams: std::collections::BTreeSet<String> = match rally {
        None => Default::default(),
        Some(rally) => rally
            .teams
            .iter()
            .cloned()
            .chain(
                ledger
                    .stories()
                    .iter()
                    .filter_map(|(id, story)| in_rally(id).then(|| story.team.clone()).flatten()),
            )
            .collect(),
    };
    let mut outside = json!({"claims": 0, "blockers": 0, "teams": 0});
    let teams: Vec<Value> = ledger
        .teams()
        .iter()
        .filter(|(name, _)| !crate::role::is_alone(name))
        .filter(|(name, _)| {
            let keep = rally.is_none() || rally_teams.contains(*name);
            if !keep {
                outside["teams"] = json!(outside["teams"].as_u64().unwrap_or(0) + 1);
            }
            keep
        })
        .map(|(name, team)| {
            let current = &team.current;
            json!({
                "team": name, "status": current.status, "story": current.story,
                "note": current.note, "kind": current.kind, "seq": current.seq,
                "declared_by": current.source.declared_name, "at_ms": current.at_ms,
                "age_ms": age(now_ms, current.at_ms),
            })
        })
        .collect();
    let (teams, teams_total) = bounded(teams);

    // Open claims: stories a team holds, claimed or sent back to it. Whether the claimant's
    // session is still on Marshal's roster is added by the caller, which can ask Marshal.
    let claims: Vec<Value> = ledger
        .stories()
        .iter()
        .filter(|(_, story)| matches!(story.state, State::Claimed | State::SentBack))
        .filter(|(id, _)| {
            let keep = in_rally(id);
            if !keep {
                outside["claims"] = json!(outside["claims"].as_u64().unwrap_or(0) + 1);
            }
            keep
        })
        .map(|(id, story)| {
            let entry = state_entry(&story.history, story.state);
            let claimant = story
                .history
                .iter()
                .rev()
                .find(|entry| matches!(entry.change, Change::Claim { .. }))
                .and_then(|entry| entry.source.declared_name.clone());
            json!({
                "story": id, "team": story.team, "state": story.state,
                "claimed_by": claimant,
                "kind": entry.map(|entry| entry.kind),
                "seq": entry.map(|entry| entry.seq),
                "at_ms": entry.map(|entry| entry.at_ms),
                "age_ms": entry.map(|entry| age(now_ms, entry.at_ms)),
                "requested_reads": story.requested_reads.len(),
                "leg": story.leg,
            })
        })
        .collect();
    // RAL-212: the open rally's legs, each with the claimed stories that serve it, so a leg with
    // nobody on it shows. Declared, as the legs and the stories' legs are.
    let legs: Vec<Value> = rally
        .map(|rally| {
            rally
                .legs
                .iter()
                .map(|leg| {
                    let serving: Vec<&Value> = claims
                        .iter()
                        .filter(|claim| claim["leg"].as_str() == Some(leg.leg.as_str()))
                        .collect();
                    json!({"leg": leg.leg, "title": leg.title, "kind": "declared",
                           "claimed": serving.iter().map(|c| &c["story"]).collect::<Vec<_>>(),
                           "nobody_on_it": serving.is_empty()})
                })
                .collect()
        })
        .unwrap_or_default();
    let (claims, claims_total) = bounded(claims);

    // Every submission waiting for a reader, whoever is or was the watchman.
    let mut waiting = views::waiting_with(ledger, &readers);
    if let Some(rows) = waiting["waiting"].as_array_mut() {
        for row in rows {
            let at_ms = row["submitted_at_ms"].as_i64().unwrap_or(now_ms);
            row["kind"] = json!("declared");
            row["age_ms"] = json!(age(now_ms, at_ms));
        }
    }

    let mut blockers =
        views::blockers_at(ledger, false, &Page::default(), now_ms).unwrap_or_else(|e| json!(e));
    let mut questions = Vec::new();
    if let Some(rows) = blockers["blockers"].as_array_mut() {
        for row in rows {
            let at_ms = row["at_ms"].as_i64().unwrap_or(now_ms);
            row["age_ms"] = json!(age(now_ms, at_ms));
            if row.get("question").is_some() {
                questions.push(json!({
                    "blocker": row["seq"], "kind": row["kind"], "note": row["note"],
                    "holds_up": {"team": row["team"], "story": row["story"]},
                    "shelved": row["question"]["shelved"],
                    "asked_at_ms": at_ms, "age_ms": row["age_ms"],
                }));
            }
        }
    }
    let (questions, questions_total) = bounded(questions);
    // Blockers outside the rally's stories are counted, not listed; a team's own blocker, with no
    // story, is kept when the team is the rally's.
    if rally.is_some()
        && let Some(rows) = blockers["blockers"].as_array_mut()
    {
        let before = rows.len();
        rows.retain(|row| match row["story"].as_str() {
            Some(story) => in_rally(story),
            None => row["team"]
                .as_str()
                .is_some_and(|team| rally_teams.contains(team) || team == crate::ledger::OPERATOR),
        });
        outside["blockers"] = json!(before - rows.len());
    }
    // The operator's inbox (RAL-146): how much is open, and the urgent items in full.
    let inbox = crate::inbox::inbox(ledger, false, now_ms);
    let urgent: Vec<Value> = inbox["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|item| item["urgent"] == true)
        .cloned()
        .collect();
    let (urgent, urgent_total) = bounded(urgent);

    // Holds, conditions and grants in force, each as the record its writer declared, never as
    // the brief's own word (RAL-64).
    let standings: Vec<Value> = ledger
        .standings()
        .values()
        .filter(|standing| standing.ended.is_none())
        .map(|standing| {
            let mut row = json!(standing);
            row["standing"] = json!(crate::role::kind_word(standing));
            row["declared_by"] = json!(standing.source.declared_name);
            row["age_ms"] = json!(age(now_ms, standing.at_ms));
            row
        })
        .collect();
    let by_kind = |kind: &str| -> Vec<Value> {
        standings
            .iter()
            .filter(|row| row["standing"] == kind)
            .cloned()
            .collect()
    };
    // Ended ones, newest end first, with who ended each beside who declared it. Any session can
    // end any team's record, which is fine for declared records, but one ended by someone other
    // than its writer is flagged so it stands out.
    let mut ended: Vec<(u64, Value)> = ledger
        .standings()
        .values()
        .filter_map(|standing| {
            let end = standing.ended.as_ref()?;
            let declared_by = standing.source.declared_name.as_deref();
            let ended_by = end.source.declared_name.as_deref();
            let by_someone_else = match (declared_by, ended_by) {
                (Some(a), Some(b)) => !same_name(a, b),
                _ => true,
            };
            Some((
                end.seq,
                json!({
                    "seq": standing.seq, "standing": crate::role::kind_word(standing), "team": standing.team,
                    "story": standing.story, "note": standing.note, "kind": standing.kind,
                    "declared_by": declared_by, "ended_by": ended_by,
                    "ended_seq": end.seq, "ended_kind": end.kind, "ended_note": end.note,
                    "ended_at_ms": end.at_ms, "ended_age_ms": age(now_ms, end.at_ms),
                    "ended_by_someone_else": by_someone_else,
                }),
            ))
        })
        .collect();
    ended.sort_by_key(|(seq, _)| std::cmp::Reverse(*seq));
    let (ended, ended_total) = bounded(ended.into_iter().map(|(_, row)| row).collect());
    let (holds, holds_total) = bounded(by_kind("hold"));
    let (conditions, conditions_total) = bounded(by_kind("condition"));
    let (grants, grants_total) = bounded(by_kind("grant"));
    // What the person told a role (RAL-353), apart from the grants, since it allows nothing.
    let (instructions, instructions_total) = bounded(by_kind(crate::role::INSTRUCTION));

    let handover = match key {
        Some(_) => designation::handover(ledger, hashes, key),
        None => json!({"note": "no operator key: designations can't be checked, so there's no \
                                handover list"}),
    };

    let watchmen: Vec<String> = designation["watchmen"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|w| w["name"].as_str().map(str::to_owned))
        .collect();
    let everyone = rally
        .and_then(|_| everyone_waiting(ledger, &rally_teams, &watchmen, &in_rally))
        .unwrap_or(Value::Null);

    json!({
        "untrusted_text": UNTRUSTED_TEXT,
        "authority": NO_AUTHORITY,
        "as_of": ledger.last_seq(),
        "now_ms": now_ms,
        "everyone_waiting": everyone,
        "watchman": designation["watchman"],
        "watchmen": designation["watchmen"],
        "teams": teams, "teams_total": teams_total,
        "claims": claims, "claims_total": claims_total,
        "legs": legs,
        "waiting": waiting["waiting"], "waiting_total": waiting["total"],
        "readers": waiting["readers"],
        "blockers": blockers["blockers"], "blockers_open": blockers["open"],
        "operator": {
            "questions": questions, "questions_total": questions_total,
            "away": blockers["operator_away"], "away_active": blockers["operator_away_active"],
            "unanswered_shelves": blockers["unanswered_shelves"],
            "inbox": {
                "open": inbox["open"], "urgent": urgent, "urgent_total": urgent_total,
                "read_with": "rally inbox",
            },
        },
        "handover": handover,
        "holds": holds, "holds_total": holds_total,
        "conditions": conditions, "conditions_total": conditions_total,
        "grants": grants, "grants_total": grants_total,
        "instructions": instructions, "instructions_total": instructions_total,
        "ended_standings": ended, "ended_standings_total": ended_total,
        "standings_note": STANDINGS,
        "machine_access": MACHINE_ACCESS,
        "outside_rally": if rally.is_some() {
            json!({"counts": outside, "note": "With a rally open, claims, blockers and teams outside \
                    its projects are counted here, not listed: `rally show` and `rally blockers` \
                    list them all. Questions to the operator are listed whole."})
        } else {
            Value::Null
        },
    })
}

/// The project list for the brief's rally section (RAL-78): the operator's file's text, or
/// `Err` saying why it couldn't be read, or `None` with no file. The brief degrades and never fails
/// (RAL-22a), so an unreadable or malformed file falls back to the built-in list, with a note.
/// RAL-225: whether every team of the open rally, but the watchman, waits on the watchman or the
/// operator, so nobody is working; `None` when one team is working (holds a claimed or sent-back
/// story none of its own blockers covers), waits on someone else, or there's no team. Each team
/// gets one reason: an open question to the operator, an open blocker on a watchman, a story in
/// review, or no story at all (it waits for work). Declared, like everything it's read from.
pub fn everyone_waiting(
    ledger: &Ledger,
    teams: &std::collections::BTreeSet<String>,
    watchmen: &[String],
    in_rally: &dyn Fn(&str) -> bool,
) -> Option<Value> {
    let same = |a: &str, b: &str| a.trim().eq_ignore_ascii_case(b.trim());
    let is_watchman = |name: &str| same(name, "watchman") || watchmen.iter().any(|w| same(w, name));
    let mut each = Vec::new();
    for team in teams {
        if is_watchman(team) || same(team, crate::ledger::OPERATOR) {
            continue;
        }
        let blockers: Vec<_> = ledger
            .blockers()
            .values()
            .filter(|b| b.closed.is_none() && same(&b.team, team))
            .collect();
        let held = |states: &[State]| -> Vec<&String> {
            ledger
                .stories()
                .iter()
                .filter(|(id, story)| {
                    in_rally(id)
                        && states.contains(&story.state)
                        && story.team.as_deref().is_some_and(|t| same(t, team))
                })
                .map(|(id, _)| id)
                .collect()
        };
        // Work in hand that no blocker of its own holds up: it's working.
        let working = held(&[State::Claimed, State::SentBack])
            .into_iter()
            .any(|id| {
                !blockers
                    .iter()
                    .any(|b| b.story.as_deref().is_none_or(|s| same(s, id)))
            });
        if working {
            return None;
        }
        let reason = if let Some(b) = blockers.iter().find(|b| {
            b.on_team
                .as_deref()
                .is_some_and(|t| same(t, crate::ledger::OPERATOR))
        }) {
            json!({"team": team, "on": "operator", "why": format!("question #{}", b.seq)})
        } else if let Some(b) = blockers
            .iter()
            .find(|b| b.on_team.as_deref().is_some_and(is_watchman))
        {
            json!({"team": team, "on": "watchman", "why": format!("blocker #{}", b.seq)})
        } else if !blockers.is_empty() {
            // Waiting on another team or story: not the watchman's or the operator's to move.
            return None;
        } else if let Some(id) = held(&[State::InReview]).first() {
            json!({"team": team, "on": "watchman", "why": format!("{id} in review")})
        } else {
            json!({"team": team, "on": "watchman", "why": "no story"})
        };
        each.push(reason);
    }
    (!each.is_empty()).then(|| json!({"kind": "declared", "teams": each}))
}

pub fn brief_projects(
    file: Option<Result<String, String>>,
) -> (Vec<crate::web::Project>, Option<String>) {
    let builtin = || serde_json::from_str(crate::web::DEFAULT_PROJECTS).unwrap_or_default();
    match file {
        None => (builtin(), None),
        Some(Err(why)) => (
            builtin(),
            Some(format!("{why}; using the built-in project list")),
        ),
        Some(Ok(text)) => match crate::web::parse_projects(&text) {
            // Fields this build doesn't know are left out, and said (RAL-164).
            Ok((projects, warnings)) if warnings.is_empty() => (projects, None),
            Ok((projects, warnings)) => (projects, Some(warnings.join("; "))),
            Err(error) => (
                builtin(),
                Some(format!(
                    "the projects list isn't a list of projects ({error}); using the built-in one"
                )),
            ),
        },
    }
}

/// `text` quoted for a POSIX shell, so a suggested command can be pasted as it is.
fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

/// The rally a watchman starts from (RAL-78). With a rally open: the rally, and each session on
/// Marshal's roster marked in it or not. With none open: the rally the roster suggests. A session's
/// project comes only from the project list's `sessions` (its Marshal project or nickname), never
/// guessed from a name. Sessions working in no listed project, such as `src`, are there to assist the
/// project teams, so they're teams of the rally but bring no project. Opening it stays the
/// watchman's or the operator's call: this only says what to run.
pub fn rally_section(
    rallies: Option<&Value>,
    roster: Option<&Value>,
    projects: &[crate::web::Project],
) -> Value {
    let fold = |name: &str| name.trim().to_lowercase();
    let project_of = |session: &Value| -> Option<String> {
        let names = [&session["declared"]["project"], &session["nickname"]]
            .into_iter()
            .filter_map(Value::as_str)
            .map(fold)
            .collect::<Vec<_>>();
        projects
            .iter()
            .find(|p| p.sessions.iter().any(|s| names.contains(&fold(s))))
            .map(|p| p.prefix.clone())
    };
    let sessions: Vec<Value> = roster
        .and_then(|r| r["sessions"].as_array().or_else(|| r.as_array()))
        .cloned()
        .unwrap_or_default();
    let open = rallies.map(|r| r["open"].clone()).filter(Value::is_object);
    // Who is on the roster now, for RAL-108's succession: unknown without a roster.
    let roster_names: Option<std::collections::BTreeSet<String>> = roster.map(|_| {
        sessions
            .iter()
            .filter_map(|s| s["nickname"].as_str())
            .map(fold)
            .collect()
    });
    let rows: Vec<Value> = sessions
        .iter()
        .map(|session| {
            let nickname = session["nickname"].as_str().unwrap_or_default();
            let mut row = json!({
                "session": nickname,
                "directory": session["declared"]["project"],
                "project": project_of(session),
                "activity": session["declared"]["activity"],
                "working_on": session["declared"]["current_task"],
                // The roster it came from, and any other it's also on (RAL-126).
                "source": session["source"],
                "also_on": session["also_on"],
            });
            if let Some(open) = &open {
                let members = crate::web::rally_members(open, roster_names.as_ref()).names;
                row["in_rally"] = json!(members.contains(&fold(nickname)));
            }
            row
        })
        .collect();
    let mut value = json!({"kind": "declared", "sessions": rows.clone()});
    if roster.is_none() {
        value["sessions_note"] =
            json!("Marshal's roster couldn't be read, so no sessions are shown.");
    }
    if rallies.is_none() {
        value["note"] =
            json!("The service doesn't list rallies (older than RAL-76), or couldn't be read.");
        return value;
    }
    if let Some(open) = open {
        value["open"] = open;
        value["how"] = json!(
            "This rally is open. Coordinate its teams on its projects' roadmaps; \
            `rally close-rally --note \"...\"` ends it, and it's kept as a past rally."
        );
        return value;
    }
    let mut prefixes: Vec<String> = Vec::new();
    for row in &rows {
        if let Some(prefix) = row["project"].as_str()
            && !prefixes.iter().any(|p| p == prefix)
        {
            prefixes.push(prefix.to_owned());
        }
    }
    let teams: Vec<&str> = sessions
        .iter()
        .filter_map(|s| s["nickname"].as_str())
        .collect();
    let assisting: Vec<&str> = rows
        .iter()
        .filter(|r| r["project"].is_null())
        .filter_map(|r| r["session"].as_str())
        .collect();
    let mut command = String::from("rally open-rally --name \"<name>\"");
    for prefix in &prefixes {
        command.push_str(&format!(" --project {}", shell_quote(prefix)));
    }
    for team in &teams {
        command.push_str(&format!(" --team {}", shell_quote(team)));
    }
    value["open"] = Value::Null;
    value["suggested"] = json!({
        "projects": prefixes,
        "teams": teams,
        "assisting": assisting,
        "command": if prefixes.is_empty() { Value::Null } else { json!(command) },
        "how": "No rally is open. From the roster: these projects have a team working in their \
                directory, and every session on the roster is a team of the rally; those in no \
                listed project assist the project teams. Check it with the operator, drop any \
                session that isn't part of this rally, and run the command.",
    });
    value
}

/// Marks each open claim with whether a live Marshal session declares the claimant's name, as
/// Marshal's roster shows it (observed). With no roster, says that it couldn't be checked. A name
/// on the roster is a nickname, which proves nothing about who made the claim.
pub fn mark_sessions(brief: &mut Value, roster: Option<&Value>) {
    let nicknames: Option<Vec<String>> = roster.map(|roster| {
        roster["sessions"]
            .as_array()
            .or_else(|| roster.as_array())
            .map(|list| {
                list.iter()
                    .filter_map(|session| session["nickname"].as_str())
                    .map(|name| name.trim().to_lowercase())
                    .collect()
            })
            .unwrap_or_default()
    });
    let Some(claims) = brief["claims"].as_array_mut() else {
        return;
    };
    for claim in claims {
        claim["session"] = match (&nicknames, claim["claimed_by"].as_str()) {
            (None, _) => json!({"kind": "unknown", "note": "Marshal's roster couldn't be read"}),
            (Some(_), None) => json!({"kind": "unknown", "note": "the claim names no one"}),
            (Some(names), Some(by)) => {
                let live = names.contains(&by.trim().to_lowercase());
                let mut value = json!({"kind": "observed", "on_roster": live});
                if !live {
                    value["note"] =
                        json!("no live Marshal session has this name: it may have ended");
                }
                value
            }
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rally_roster() -> Value {
        json!({"sessions": [
            {"nickname": "robust-warbler", "declared": {"project": "muster", "activity": "busy"}},
            {"nickname": "plush-tortoise", "declared": {"project": "rally", "activity": "busy",
                                                         "current_task": "RAL-78"}},
            {"nickname": "wise-leopard", "declared": {"project": "marshal"}},
            {"nickname": "cobalt-glen", "declared": {"project": "src"}},
        ]})
    }

    fn rally_projects() -> Vec<crate::web::Project> {
        serde_json::from_str(include_str!("../tests/fixtures/projects.json")).unwrap()
    }

    #[test]
    fn with_no_rally_open_the_roster_suggests_one_from_the_teams_directories() {
        let rallies = json!({"open": null, "rallies": []});
        let out = rally_section(Some(&rallies), Some(&rally_roster()), &rally_projects());
        assert!(out["open"].is_null());
        let suggested = &out["suggested"];
        assert_eq!(suggested["projects"], json!(["MUS", "RAL", "MAR"]));
        assert_eq!(
            suggested["assisting"],
            json!(["cobalt-glen"]),
            "src is no project"
        );
        assert_eq!(
            suggested["command"],
            "rally open-rally --name \"<name>\" --project 'MUS' --project 'RAL' --project 'MAR' \
             --team 'robust-warbler' --team 'plush-tortoise' --team 'wise-leopard' --team 'cobalt-glen'"
        );
        assert_eq!(out["sessions"][1]["working_on"], "RAL-78");
    }

    #[test]
    fn a_missing_or_malformed_projects_list_falls_back_and_says_so() {
        let (projects, note) = brief_projects(None);
        assert!(projects.is_empty() && note.is_none());
        let (projects, note) = brief_projects(Some(Ok("not json".into())));
        assert!(projects.is_empty());
        assert!(note.unwrap().contains("built-in"));
        let (_, note) = brief_projects(Some(Err("can't read p.json".into())));
        assert!(note.unwrap().starts_with("can't read p.json"));
        assert_eq!(shell_quote("it's"), "'it'\\''s'");
    }

    #[test]
    fn with_a_rally_open_each_session_is_marked_in_it_or_not() {
        let rallies = json!({"open": {"seq": 628, "name": "0x5", "projects": ["MUS"],
                                      "teams": ["Robust-Warbler"]}});
        let out = rally_section(Some(&rallies), Some(&rally_roster()), &rally_projects());
        assert_eq!(out["open"]["name"], "0x5");
        assert!(out.get("suggested").is_none());
        assert_eq!(out["sessions"][0]["in_rally"], true);
        assert_eq!(out["sessions"][3]["in_rally"], false);
        // RAL-108: cobalt-glen recorded for muster after the listed robust-warbler, but
        // robust-warbler is still on the roster, so cobalt-glen isn't its restart.
        let span =
            |first: u64, last: u64| json!({"first": first, "last": last, "credentials": ["m"]});
        let rallies = json!({"open": {"seq": 628, "name": "0x5", "projects": ["MUS"],
        "teams": ["Robust-Warbler", "frank-crocodile"],
        "recorded_as": {
            "muster": {"robust-warbler": span(630, 640), "cobalt-glen": span(650, 651)},
            "watchman": {"frank-crocodile": span(631, 632), "wise-leopard": span(660, 661)},
        }}});
        let out = rally_section(Some(&rallies), Some(&rally_roster()), &rally_projects());
        assert_eq!(out["sessions"][3]["in_rally"], false);
        // frank-crocodile is off the roster, and wise-leopard took up its team after it: a restart.
        assert_eq!(out["sessions"][2]["in_rally"], true);
        // Without the service's rallies or the roster, it says so.
        let older = rally_section(None, None, &rally_projects());
        assert!(older["note"].is_string() && older["sessions_note"].is_string());
    }
    use crate::designation::testing::{Chain, keypair};

    fn submitted(chain: &mut Chain, story: &str) {
        chain.push_as("r", json!({"change": "ready", "story": story}));
        chain.push_as(
            "r",
            json!({"change": "claim", "story": story, "team": "rally"}),
        );
        chain.push_as(
            "r",
            json!({"change": "submit", "story": story, "team": "rally", "evidence": "e"}),
        );
    }

    fn stories(rows: &Value) -> Vec<String> {
        rows.as_array()
            .unwrap()
            .iter()
            .map(|row| row["story"].as_str().unwrap().to_owned())
            .collect()
    }

    /// RAL-157: with a rally open, claims and blockers outside its projects are counted, not
    /// listed; questions to the operator stay whole.
    #[test]
    fn with_a_rally_open_the_brief_counts_what_is_outside_it() {
        let mut chain = Chain::new();
        chain.push(
            json!({"change": "open_rally", "name": "x", "projects": ["RAL"],
                          "teams": ["rally"]}),
        );
        for (story, team) in [("RAL-1", "rally"), ("MAR-1", "marshal")] {
            chain.push_as("r", json!({"change": "ready", "story": story}));
            chain.push_as(
                "r",
                json!({"change": "claim", "story": story, "team": team}),
            );
            chain.push_as(
                "r",
                json!({"change": "block", "team": team, "story": story, "on_team": "operator",
                       "note": format!("may we do {story}?")}),
            );
        }
        chain.push_as(
            "r",
            json!({"change": "block", "team": "marshal", "story": "MAR-1", "on_team": "rally",
                   "note": "waits on rally"}),
        );
        let ledger = Ledger::replay(&chain.records).unwrap();
        let out = brief(&ledger, &chain.hashes, None, 10_000);
        assert_eq!(stories(&out["claims"]), ["RAL-1"]);
        let blocked: Vec<&str> = out["blockers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["story"].as_str().unwrap())
            .collect();
        assert_eq!(blocked, ["RAL-1"], "{out}");
        assert_eq!(out["outside_rally"]["counts"]["claims"], 1);
        assert_eq!(out["outside_rally"]["counts"]["blockers"], 2);
        // Both questions to the operator, the rally's and the other's.
        assert_eq!(out["operator"]["questions_total"], 2);
    }

    #[test]
    fn no_open_submission_is_lost_when_the_watchman_changes() {
        let dir = tempfile::tempdir().unwrap();
        let (private, key) = keypair(dir.path(), "operator");
        let mut chain = Chain::new();
        chain.designate(&private, &key, Some("first"));
        submitted(&mut chain, "RAL-1");
        submitted(&mut chain, "RAL-2");
        let ledger = Ledger::replay(&chain.records).unwrap();
        let before = brief(&ledger, &chain.hashes, Some(&key), 10_000);
        assert_eq!(before["watchman"]["name"], "first");
        assert_eq!(stories(&before["waiting"]), ["RAL-1", "RAL-2"]);

        // The watchman changes, then ends, with both still waiting, and a third submitted between.
        chain.designate(&private, &key, Some("second"));
        submitted(&mut chain, "RAL-3");
        let ledger = Ledger::replay(&chain.records).unwrap();
        let after = brief(&ledger, &chain.hashes, Some(&key), 10_000);
        assert_eq!(after["watchman"]["name"], "second");
        assert_eq!(stories(&after["waiting"]), ["RAL-1", "RAL-2", "RAL-3"]);
        assert_eq!(after["waiting_total"], 3);

        chain.designate(&private, &key, None);
        let ledger = Ledger::replay(&chain.records).unwrap();
        let none = brief(&ledger, &chain.hashes, Some(&key), 10_000);
        assert!(none["watchman"].is_null());
        assert_eq!(stories(&none["waiting"]), ["RAL-1", "RAL-2", "RAL-3"]);
        // With no key at all, still every submission, only without a checked watchman.
        let unchecked = brief(&ledger, &chain.hashes, None, 10_000);
        assert_eq!(stories(&unchecked["waiting"]), ["RAL-1", "RAL-2", "RAL-3"]);
    }

    #[test]
    fn the_brief_gives_each_part_with_its_kind_and_age() {
        let mut chain = Chain::new();
        chain.push_as(
            "turbo",
            json!({"change": "team_state", "team": "rally", "status": "working",
                   "story": "RAL-2"}),
        );
        submitted(&mut chain, "RAL-1");
        chain.push_as("turbo", json!({"change": "ready", "story": "RAL-2"}));
        chain.push_as(
            "turbo",
            json!({"change": "claim", "story": "RAL-2", "team": "rally"}),
        );
        chain.push_as(
            "turbo",
            json!({"change": "block", "team": "rally", "story": "RAL-2", "on_team": "operator",
                   "note": "which design?"}),
        );
        chain.push_as(
            "turbo",
            json!({"change": "block", "team": "muster", "on_story": "RAL-2", "note": "needs it"}),
        );
        chain.push_as(
            "turbo",
            json!({"change": "operator_item", "item": "action", "urgent": true, "team": "rally",
                   "note": "the token was refused", "holds_up": "service"}),
        );
        let ledger = Ledger::replay(&chain.records).unwrap();
        // Records are stamped at 1_000, so everything is 4_000 old.
        let out = brief(&ledger, &chain.hashes, None, 5_000);

        // RAL-146: the inbox counts the question and the item, and gives the urgent one in full.
        assert_eq!(out["operator"]["inbox"]["open"], 2);
        assert_eq!(out["operator"]["inbox"]["urgent_total"], 1);
        assert_eq!(
            out["operator"]["inbox"]["urgent"][0]["note"],
            "the token was refused"
        );

        assert_eq!(out["authority"], NO_AUTHORITY);
        assert_eq!(out["standings_note"], STANDINGS);
        assert_eq!(out["untrusted_text"], UNTRUSTED_TEXT);

        let team = &out["teams"][0];
        assert_eq!(team["team"], "rally");
        assert_eq!(team["status"], "working");
        assert_eq!(team["kind"], "declared");
        assert_eq!(team["age_ms"], 4_000);

        assert_eq!(stories(&out["claims"]), ["RAL-2"], "RAL-1 is in review");
        assert_eq!(out["claims"][0]["claimed_by"], "turbo");
        assert_eq!(out["claims"][0]["kind"], "declared");
        assert_eq!(out["claims"][0]["age_ms"], 4_000);

        assert_eq!(stories(&out["waiting"]), ["RAL-1"]);
        assert_eq!(out["waiting"][0]["age_ms"], 4_000);

        assert_eq!(out["blockers_open"], 2);
        let chained = out["blockers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["team"] == "muster")
            .unwrap();
        assert_eq!(chained["chain"].as_array().unwrap().len(), 1);

        let questions = out["operator"]["questions"].as_array().unwrap();
        assert_eq!(questions.len(), 1, "only the question to the operator");
        assert_eq!(questions[0]["holds_up"]["story"], "RAL-2");
        assert_eq!(questions[0]["holds_up"]["team"], "rally");
        assert_eq!(questions[0]["age_ms"], 4_000);

        assert!(out["watchman"].is_null());
        assert!(
            out["handover"]["note"]
                .as_str()
                .unwrap()
                .contains("no operator key")
        );
    }

    #[test]
    fn holds_conditions_and_grants_in_force_are_listed_as_declared() {
        let mut chain = Chain::new();
        chain.push_as(
            "turbo",
            json!({"change": "standing", "standing": "grant", "team": "rally",
                   "scope": "merge in Castor-o7/rally", "note": "merge as you go",
                   "given": {"from": "relayed", "by": "the watchman"}}),
        );
        chain.push_as(
            "turbo",
            json!({"change": "standing", "standing": "hold", "team": "rally", "story": "RAL-9",
                   "note": "don't merge", "releases": "the operator's read"}),
        );
        chain.push_as(
            "turbo",
            json!({"change": "standing", "standing": "condition", "team": "rally",
                   "note": "RAL-9 before any deploy"}),
        );
        chain.push_as(
            "turbo",
            json!({"change": "standing", "standing": "hold", "team": "muster",
                   "note": "no restarts", "releases": "the rollout"}),
        );
        chain.push_as(
            "someone",
            json!({"change": "end_standing", "standing": 4, "note": "rolled out"}),
        );
        let ledger = Ledger::replay(&chain.records).unwrap();
        let out = brief(&ledger, &chain.hashes, None, 5_000);
        assert_eq!(out["standings_note"], STANDINGS);

        let grant = &out["grants"][0];
        assert_eq!(grant["kind"], "declared");
        assert_eq!(grant["declared_by"], "turbo");
        assert_eq!(
            grant["given"],
            json!({"from": "relayed", "by": "the watchman"})
        );
        assert_eq!(grant["scope"], "merge in Castor-o7/rally");
        assert_eq!(grant["age_ms"], 4_000);

        assert_eq!(out["holds_total"], 1, "the ended hold isn't listed");
        // It's listed as ended instead, flagged because someone other than its writer ended it.
        let gone = &out["ended_standings"][0];
        assert_eq!(gone["seq"], 4);
        assert_eq!(gone["declared_by"], "turbo");
        assert_eq!(gone["ended_by"], "someone");
        assert_eq!(gone["ended_by_someone_else"], true);
        assert_eq!(gone["ended_note"], "rolled out");
        assert_eq!(out["holds"][0]["story"], "RAL-9");
        assert_eq!(out["holds"][0]["releases"], "the operator's read");
        assert_eq!(out["conditions"][0]["note"], "RAL-9 before any deploy");
    }

    #[test]
    fn a_record_ended_by_its_own_writer_isnt_flagged() {
        let mut chain = Chain::new();
        chain.push_as(
            "Turbo",
            json!({"change": "standing", "standing": "condition", "team": "rally",
                   "note": "RAL-9 first"}),
        );
        chain.push_as(
            "turbo",
            json!({"change": "end_standing", "standing": 1, "note": "done"}),
        );
        let ledger = Ledger::replay(&chain.records).unwrap();
        let out = brief(&ledger, &chain.hashes, None, 5_000);
        assert_eq!(out["ended_standings_total"], 1);
        assert_eq!(out["ended_standings"][0]["ended_by_someone_else"], false);
        assert_eq!(out["conditions_total"], 0);
    }

    #[test]
    fn a_claim_whose_session_is_gone_is_flagged() {
        let mut chain = Chain::new();
        for (name, story) in [("live-one", "RAL-1"), ("gone-one", "RAL-2")] {
            chain.push_as(name, json!({"change": "ready", "story": story}));
            chain.push_as(
                name,
                json!({"change": "claim", "story": story, "team": "rally"}),
            );
        }
        let ledger = Ledger::replay(&chain.records).unwrap();
        let mut out = brief(&ledger, &chain.hashes, None, 5_000);
        let roster = json!({"sessions": [{"nickname": "Live-One"}]});
        mark_sessions(&mut out, Some(&roster));
        assert_eq!(out["claims"][0]["session"]["kind"], "observed");
        assert_eq!(out["claims"][0]["session"]["on_roster"], true);
        assert_eq!(out["claims"][1]["session"]["on_roster"], false);
        assert!(
            out["claims"][1]["session"]["note"]
                .as_str()
                .unwrap()
                .contains("ended")
        );

        let mut unknown = brief(&ledger, &chain.hashes, None, 5_000);
        mark_sessions(&mut unknown, None);
        assert_eq!(unknown["claims"][0]["session"]["kind"], "unknown");
    }

    /// RAL-225: every team of the open rally waits on the watchman or the operator, each named
    /// with why; one team working, or waiting on another team, and it's not said.
    #[test]
    fn the_brief_says_when_every_team_waits_on_the_watchman_or_the_operator() {
        fn claim(chain: &mut Chain, story: &str, team: &str) {
            chain.push_as("r", json!({"change": "ready", "story": story}));
            chain.push_as(
                team,
                json!({"change": "claim", "story": story, "team": team}),
            );
        }
        // a has a story in review; b asked the operator; c has nothing.
        let base = || {
            let mut chain = Chain::new();
            chain.push(
                json!({"change": "open_rally", "name": "x", "projects": ["RAL"],
                              "teams": ["a", "b", "c"]}),
            );
            claim(&mut chain, "RAL-1", "a");
            chain.push_as(
                "a",
                json!({"change": "submit", "story": "RAL-1", "team": "a", "evidence": "e"}),
            );
            claim(&mut chain, "RAL-2", "b");
            chain.push_as(
                "b",
                json!({"change": "block", "team": "b", "story": "RAL-2", "on_team": "operator",
                       "note": "which design?"}),
            );
            chain
        };
        let chain = base();
        let ledger = Ledger::replay(&chain.records).unwrap();
        let out = brief(&ledger, &chain.hashes, None, 5_000);
        let everyone = &out["everyone_waiting"];
        assert_eq!(
            everyone["teams"],
            json!([
                {"team": "a", "on": "watchman", "why": "RAL-1 in review"},
                {"team": "b", "on": "operator", "why": "question #7"},
                {"team": "c", "on": "watchman", "why": "no story"},
            ]),
            "{everyone}"
        );

        // c takes a story: it's working, so nothing is said.
        let mut working = base();
        claim(&mut working, "RAL-3", "c");
        let ledger = Ledger::replay(&working.records).unwrap();
        assert!(brief(&ledger, &working.hashes, None, 5_000)["everyone_waiting"].is_null());

        // c waits on another team: not the watchman's or the operator's to move.
        let mut other = base();
        other.push_as(
            "c",
            json!({"change": "block", "team": "c", "on_team": "a", "note": "after a"}),
        );
        let ledger = Ledger::replay(&other.records).unwrap();
        assert!(brief(&ledger, &other.hashes, None, 5_000)["everyone_waiting"].is_null());

        // With no rally open, there's no roster of teams to say it of.
        let mut none = Chain::new();
        none.push_as("r", json!({"change": "ready", "story": "RAL-9"}));
        let ledger = Ledger::replay(&none.records).unwrap();
        assert!(brief(&ledger, &none.hashes, None, 5_000)["everyone_waiting"].is_null());
    }
}
