//! What the main screen shows (RAL-282): the open rally's stories, who is on what, what waits on the
//! person, and whether Rally's own parts run. Worked out here, from what the viewer has already
//! read, so that the page only draws. What isn't known is `null`, which the page draws as unknown.

use serde_json::{Value, json};

use crate::last_check::LATE_AFTER_MS;
use crate::launch::{LAMPLIGHTER, WATCHMAN};

/// `local` is what the launcher says is running here (`launch::status`, with `last_check` added), or
/// null for a viewer that wasn't started by it.
pub fn lantern(
    ledger: &Value,
    rally: &Value,
    board: &Value,
    projects: &[Value],
    roster: &Value,
    local: &Value,
    now_ms: i64,
) -> Value {
    if ledger["available"] != json!(true) {
        return json!({"phase": "unknown", "reason": ledger["reason"]});
    }
    let open = rally["opened"] == json!(true);
    let past = &ledger["rallies"]["rallies"][0];
    let (phase, shown) = if open {
        ("open", &ledger["rallies"]["open"])
    } else if past["closed"].is_object() {
        ("closed", past)
    } else if ledger["rallies"]["available"] == json!(false) {
        return json!({"phase": "unknown", "reason": ledger["rallies"]["reason"]});
    } else {
        ("none", &Value::Null)
    };
    let stories = match phase {
        "open" => listed(ledger, &board["stories"]),
        "closed" => in_past(ledger, shown),
        _ => Vec::new(),
    };
    let stories: Vec<Value> = stories
        .into_iter()
        .filter(|(_, row)| row["state"] != json!("dropped"))
        .map(|(id, row)| story(id, row, projects))
        .collect();
    // Beside the count and never in it (RAL-301). Only a closed rally has any.
    let planned: Vec<Value> = shown["planned_not_started"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(|id| {
            let story = story(id, &ledger["stories"][id], projects);
            json!({"id": id, "title": story["title"]})
        })
        .collect();
    let checked = stories.iter().filter(|s| s["state"] == "verified").count();
    let waiting = stories.iter().filter(|s| s["state"] == "in_review").count();
    let asks = asks(&ledger["inbox"]);
    // After a rally closes nobody is on anything.
    let teams = if open {
        teams(shown, &stories, ledger, roster, local)
    } else {
        Vec::new()
    };
    json!({
        "phase": phase,
        "name": shown["name"],
        "opened_at_ms": shown["at_ms"],
        "closed_at_ms": shown["closed"]["at_ms"],
        "read_at_ms": ledger["read_at_ms"],
        "total": stories.len(),
        "checked": checked,
        "planned_not_started": planned,
        "goals": goals(shown, &stories, projects),
        "teams": teams,
        "watchman": {"waiting": waiting, "running": running(WATCHMAN, local, &Value::Null),
                     "not_started": local["not_started"][WATCHMAN]},
        "lamplighter": lamplighter(local, open, now_ms),
        "parts": parts(local),
        "roles": roles(&ledger["roles"], local),
        "asks": asks,
        // The list the page was sent may stop short, so its counts would be too low.
        "incomplete": ledger["truncated"] == json!(true),
    })
}

fn listed<'a>(ledger: &'a Value, ids: &Value) -> Vec<(&'a String, &'a Value)> {
    let ids: Vec<&str> = ids
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let stories = ledger["stories"].as_object();
    stories
        .into_iter()
        .flatten()
        .filter(|(id, _)| ids.contains(&id.as_str()))
        .collect()
}

/// A closed rally's stories: its projects' stories recorded on while it was open. Their states are
/// today's.
fn in_past<'a>(ledger: &'a Value, rally: &Value) -> Vec<(&'a String, &'a Value)> {
    let opened = rally["seq"].as_u64().unwrap_or(u64::MAX);
    let prefixes: Vec<&str> = rally["projects"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let stories = ledger["stories"].as_object();
    stories
        .into_iter()
        .flatten()
        .filter(|(id, row)| {
            prefixes.contains(&prefix(id)) && row["last"].as_u64().is_some_and(|last| last > opened)
        })
        .collect()
}

fn prefix(id: &str) -> &str {
    id.rsplit_once('-').map_or(id, |(prefix, _)| prefix)
}

fn number(id: &str) -> u64 {
    id.rsplit_once('-')
        .and_then(|(_, n)| n.parse().ok())
        .unwrap_or(0)
}

fn story(id: &str, row: &Value, projects: &[Value]) -> Value {
    // The ledger's title, or else the roadmap's. Neither: the page shows the ID alone.
    let from_roadmap = || {
        projects
            .iter()
            .filter_map(|project| project["stories"].as_array())
            .flatten()
            .find(|story| story["id"] == json!(id))
            .map_or(Value::Null, |story| story["title"].clone())
    };
    let title = match &row["title"] {
        Value::Null => from_roadmap(),
        title => title.clone(),
    };
    json!({
        "id": id, "title": title, "state": row["state"], "team": row["team"],
        "at_ms": row["state_at_ms"], "leg": row["leg"],
    })
}

/// The stories by the goal they serve: the rally's legs if it has any, or else its projects.
fn goals(rally: &Value, stories: &[Value], projects: &[Value]) -> Vec<Value> {
    let legs: Vec<&Value> = rally["legs"].as_array().into_iter().flatten().collect();
    let mut groups: Vec<(String, Value, Vec<&Value>)> = legs
        .iter()
        .map(|leg| {
            let key = leg["leg"].as_str().unwrap_or_default().to_owned();
            (key, leg["title"].clone(), Vec::new())
        })
        .collect();
    for story in stories {
        let id = story["id"].as_str().unwrap_or_default();
        let key = if legs.is_empty() {
            prefix(id)
        } else {
            story["leg"].as_str().unwrap_or_default()
        };
        if let Some((_, _, list)) = groups.iter_mut().find(|(k, _, _)| k == key) {
            list.push(story);
            continue;
        }
        let name = if legs.is_empty() {
            projects
                .iter()
                .find(|project| project["prefix"] == json!(key))
                .map_or(json!(key), |project| project["name"].clone())
        } else {
            json!("Other work")
        };
        groups.push((key.to_owned(), name, vec![story]));
    }
    let order = |story: &Value| match story["state"].as_str() {
        Some("verified") => 0,
        Some("in_review") => 1,
        Some("sent_back") => 2,
        Some("claimed") => 3,
        _ => 4,
    };
    groups
        .into_iter()
        .filter(|(_, _, list)| !list.is_empty())
        .map(|(_, name, mut list)| {
            list.sort_by_key(|story| {
                let id = story["id"].as_str().unwrap_or_default();
                (order(story), prefix(id).to_owned(), number(id))
            });
            json!({"name": name, "stories": list})
        })
        .collect()
}

/// Every team of the rally, with the story it's on: the one it holds and last took up, or else one it
/// has handed in.
fn teams(
    rally: &Value,
    stories: &[Value],
    ledger: &Value,
    roster: &Value,
    local: &Value,
) -> Vec<Value> {
    let fold = |name: &Value| name.as_str().unwrap_or_default().trim().to_lowercase();
    // By folded name, in the rally's order, then anyone else holding one of its stories.
    let mut names: Vec<(String, Value)> = Vec::new();
    let local_teams = local["agents"].as_array().into_iter().flatten();
    for name in rally["teams"]
        .as_array()
        .into_iter()
        .flatten()
        .chain(
            local_teams
                .map(|agent| &agent["name"])
                .filter(|name| !["", WATCHMAN, LAMPLIGHTER].contains(&fold(name).as_str())),
        )
        .chain(stories.iter().map(|story| &story["team"]))
    {
        let folded = fold(name);
        if !folded.is_empty() && !names.iter().any(|(known, _)| *known == folded) {
            names.push((folded, name.clone()));
        }
    }
    let blockers = ledger["blockers"].as_array();
    names
        .into_iter()
        .map(|(folded, name)| {
            let on = stories
                .iter()
                .filter(|story| fold(&story["team"]) == folded)
                .filter_map(|story| {
                    let rank = match story["state"].as_str()? {
                        "claimed" => 2,
                        "sent_back" => 1,
                        "in_review" => 0,
                        _ => return None,
                    };
                    Some((rank, story["at_ms"].as_i64().unwrap_or(0), story))
                })
                .max_by_key(|(rank, at_ms, _)| (*rank, *at_ms))
                .map(|(_, _, story)| story);
            let id = on.map_or(&Value::Null, |story| &story["id"]);
            // What stops the team, or the story it's on.
            let stopped = blockers.into_iter().flatten().find(|blocker| {
                fold(&blocker["team"]) == folded
                    && (blocker["blocks"] == json!("team")
                        || (!id.is_null() && blocker["story"] == *id))
            });
            json!({
                "name": name,
                "story": id,
                "title": on.map_or(&Value::Null, |story| &story["title"]),
                "state": on.map_or(&Value::Null, |story| &story["state"]),
                "at_ms": on.map_or(&Value::Null, |story| &story["at_ms"]),
                "stopped": stopped.map(|blocker| json!({
                    "at_ms": blocker["at_ms"], "note": blocker["note"], "seq": blocker["seq"],
                    "on_you": blocker["on_team"] == json!("operator"),
                    "on": blocker["on_team"].as_str().or(blocker["on_story"].as_str()),
                })),
                "running": running(&folded, local, roster),
                "not_started": local["not_started"][&folded],
                "waiting_for_you": waiting_for_you(&folded, local)["at_ms"],
                "not_begun": waiting_for_you(&folded, local)["kind"] == crate::prompts::NOT_BEGUN,
            })
        })
        .collect()
}

/// Whether the session called `name` runs: from the launcher when it started the rally, or else from
/// Marshal's roster. `null` when neither can say, and for one that hasn't started yet (RAL-296).
fn running(name: &str, local: &Value, roster: &Value) -> Value {
    if !local["not_started"][name].is_null() {
        return Value::Null;
    }
    if let Some(agents) = local["agents"].as_array() {
        return json!(agents.iter().any(|agent| {
            agent["name"]
                .as_str()
                .is_some_and(|n| n.eq_ignore_ascii_case(name))
                && agent["ok"] == json!(true)
        }));
    }
    let Some(sessions) = roster["sessions"].as_array() else {
        return Value::Null;
    };
    if roster["available"] != json!(true) {
        return Value::Null;
    }
    // A team made by hand can go by another name than its session's, so its absence says nothing.
    let there = sessions.iter().any(|session| {
        session["nickname"]
            .as_str()
            .is_some_and(|n| n.trim().eq_ignore_ascii_case(name))
    });
    if there { json!(true) } else { Value::Null }
}

/// The mark of `name`, stopped at a prompt for the person or not begun, or `null` when it isn't or nobody can say (RAL-330).
fn waiting_for_you(name: &str, local: &Value) -> Value {
    local["agents"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|agent| {
            agent["name"]
                .as_str()
                .is_some_and(|n| n.eq_ignore_ascii_case(name))
        })
        .map_or(Value::Null, |agent| agent["waiting_for_you"].clone())
}

/// What each role is told and is doing (RAL-367), with the program that has it. `here`: the project Rally runs in, which
/// an instruction given in it doesn't name.
fn roles(told: &Value, local: &Value) -> Value {
    let Some(told) = told.as_object() else {
        return Value::Null;
    };
    let here = local["project"]
        .as_str()
        .and_then(|path| path.rsplit('/').next());
    let all = told.iter().map(|(who, statement)| {
        let agents = local["agents"].as_array().into_iter().flatten();
        let agent = agents.filter(|agent| agent["name"] == **who).map(|agent| &agent["agent"]).next();
        let row = json!({
            "purpose": statement["purpose"], "agent": agent, "instructions": statement["instructions"],
            "now": statement["now"], "since": statement["since"], "since_total": statement["since_total"],
        });
        (who.clone(), row)
    });
    json!({"here": here, "all": all.collect::<serde_json::Map<_, _>>()})
}

/// `check`: `fresh`, `late` while a rally is open, or `unknown`. After a rally closes nobody is asked
/// to look, so an old check is only old.
fn lamplighter(local: &Value, open: bool, now_ms: i64) -> Value {
    let at_ms = local["last_check"]["at_ms"].as_i64();
    let check = match at_ms {
        None => "unknown",
        Some(at_ms) if open && now_ms - at_ms > LATE_AFTER_MS => "late",
        Some(at_ms) if now_ms - at_ms > LATE_AFTER_MS => "old",
        Some(_) => "fresh",
    };
    json!({"running": running(LAMPLIGHTER, local, &Value::Null), "check": check, "at_ms": at_ms,
           "not_started": local["not_started"][LAMPLIGHTER],
           "waiting_for_you": waiting_for_you(LAMPLIGHTER, local)["at_ms"],
           "not_begun": waiting_for_you(LAMPLIGHTER, local)["kind"] == crate::prompts::NOT_BEGUN})
}

/// Rally's background parts by their own health now: `ok` is `null` when nobody can say, or when
/// Rally is only starting and some aren't up yet.
fn parts(local: &Value) -> Value {
    let parts = local["parts"].as_array().filter(|parts| !parts.is_empty());
    let Some(parts) = parts else {
        return json!({"ok": null, "stopped": []});
    };
    let stopped: Vec<&Value> = parts
        .iter()
        .filter(|part| part["ok"] != json!(true))
        .map(|part| &part["name"])
        .collect();
    let starting = [WATCHMAN, LAMPLIGHTER]
        .iter()
        .any(|who| local["not_started"][*who] == json!("starting"));
    if starting && !stopped.is_empty() {
        return json!({"ok": null, "stopped": []});
    }
    // It runs, and can't be used: "stopped" would send the person the wrong way.
    let shown = parts.iter().find_map(|part| {
        part["shown"]
            .as_array()
            .filter(|_| part["ok"] != json!(true))
    });
    let unsent = parts
        .iter()
        .filter_map(|part| part["unsent"].as_array())
        // `checks` comes after `digest`, and has the more pressing words.
        .next_back();
    json!({"ok": stopped.is_empty(), "stopped": stopped, "shown": shown, "unsent": unsent})
}

/// What waits on the person, in the inbox's own order: urgent first, then oldest.
fn asks(inbox: &Value) -> Vec<Value> {
    let mut asks: Vec<&Value> = inbox["items"]
        .as_array()
        .into_iter()
        .flatten()
        // An answer is kept a while after its item, so that the person sees whether it was sent.
        .filter(|item| item["closed"].is_null() || item["answer"].is_object())
        .collect();
    // A notice only informs, and an answered item waits on nobody, so both come after the rest.
    asks.sort_by_key(|item| (item["answer"].is_object(), item["item"] == json!("notice")));
    asks.into_iter()
        .map(|item| {
            json!({
                "seq": item["seq"], "from": item["raised_by"]["team"].as_str()
                    .or(item["raised_by"]["name"].as_str()),
                "kind": if item["from"] == json!("question") { &item["from"] } else { &item["item"] },
                "text": item["note"], "ask": item["ask"], "urgent": item["urgent"],
                "at_ms": item["at_ms"], "answerable": item["answerable"] == json!(true),
                "story": item["holds_up"]["story"], "answer": item["answer"],
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINUTE: i64 = 60_000;

    fn ledger() -> Value {
        json!({
            "available": true, "read_at_ms": 5,
            "stories": {
                "APP-1": {"state": "verified", "team": "team-1", "title": "One", "last": 9, "state_at_ms": 1},
                "APP-2": {"state": "claimed", "team": "Team-1", "last": 9, "state_at_ms": 2},
                "APP-10": {"state": "in_review", "team": "team-2", "last": 9, "state_at_ms": 3},
                "APP-9": {"state": "dropped", "last": 9},
                "APP-3": {"state": "ready", "last": 9, "state_at_ms": 4},
                "WEB-1": {"state": "sent_back", "team": "team-3", "last": 1, "state_at_ms": 4},
            },
            "rallies": {"open": {"name": "R", "at_ms": 1, "seq": 2, "projects": ["APP"],
                                 "teams": ["team-1", "team-2", "team-4"]}, "rallies": []},
            "blockers": [{"team": "team-2", "blocks": "team", "on_team": "operator", "at_ms": 7,
                          "note": "Which?", "seq": 8}],
            "inbox": {"items": [
                {"seq": 1, "item": "notice", "from": "item", "note": "n", "closed": null, "raised_by": {"name": "x"}},
                {"seq": 8, "item": "action", "from": "question", "note": "Which?", "closed": null,
                 "answerable": true, "raised_by": {"team": "team-2", "name": "x"}},
                {"seq": 3, "item": "action", "from": "item", "note": "done", "closed": {"seq": 4}}]},
        })
    }

    fn drawn(ledger: &Value, local: &Value, now_ms: i64) -> Value {
        let rally = json!({"opened": ledger["rallies"]["open"].is_object()});
        let board = json!({"stories": ["APP-1", "APP-2", "APP-10", "APP-9", "APP-3"]});
        let projects = [json!({"name": "The app", "prefix": "APP",
                               "stories": [{"id": "APP-2", "title": "Two"}, {"id": "APP-1", "title": "Old"}]})];
        lantern(
            ledger,
            &rally,
            &board,
            &projects,
            &Value::Null,
            local,
            now_ms,
        )
    }

    fn team<'a>(drawn: &'a Value, name: &str) -> &'a Value {
        let teams = drawn["teams"].as_array().unwrap();
        teams.iter().find(|t| t["name"] == json!(name)).unwrap()
    }

    #[test]
    fn an_open_rally_shows_its_stories_teams_and_questions() {
        let got = drawn(&ledger(), &Value::Null, 0);
        assert_eq!((&got["phase"], &got["name"]), (&json!("open"), &json!("R")));
        assert_eq!((&got["total"], &got["checked"]), (&json!(4), &json!(1)));
        assert_eq!(got["goals"][0]["name"], "The app");
        let stories = got["goals"][0]["stories"].as_array().unwrap();
        let ids: Vec<&str> = stories.iter().filter_map(|s| s["id"].as_str()).collect();
        assert_eq!(ids, ["APP-1", "APP-10", "APP-2", "APP-3"]);
        // The ledger's title before the roadmap's, then the roadmap's, then none.
        let titles: Vec<&Value> = stories.iter().map(|s| &s["title"]).collect();
        assert_eq!(
            titles,
            [&json!("One"), &Value::Null, &json!("Two"), &Value::Null]
        );
        assert_eq!(got["teams"].as_array().unwrap().len(), 3, "{got}");
        assert_eq!(team(&got, "team-1")["story"], "APP-2");
        assert_eq!(team(&got, "team-2")["stopped"]["on_you"], true);
        assert_eq!(team(&got, "team-4")["story"], Value::Null);
        let asks = got["asks"].as_array().unwrap();
        assert_eq!(asks.len(), 2, "a closed item is gone");
        assert_eq!(
            (&asks[0]["kind"], &asks[0]["answerable"]),
            (&json!("question"), &json!(true))
        );
        assert_eq!(asks[1]["kind"], "notice");

        let mut answered = ledger();
        answered["inbox"]["items"][1]["answer"] =
            json!({"seq": 9, "text": "This one", "delivery": "waiting"});
        answered["inbox"]["items"][2]["answer"] =
            json!({"seq": 5, "text": "Yes", "delivery": "sent"});
        let got = drawn(&answered, &Value::Null, 0);
        let seqs: Vec<&Value> = got["asks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| &a["seq"])
            .collect();
        assert_eq!(
            seqs,
            [&json!(1), &json!(8), &json!(3)],
            "answered last, a closed one kept"
        );
        assert_eq!(got["asks"][1]["answer"]["text"], "This one");
    }

    #[test]
    fn what_nobody_can_say_is_unknown_never_fine() {
        let got = drawn(&ledger(), &Value::Null, 0);
        assert_eq!(got["parts"]["ok"], Value::Null);
        assert_eq!(got["lamplighter"]["check"], "unknown");
        assert_eq!(got["lamplighter"]["running"], Value::Null);
        assert_eq!(team(&got, "team-1")["running"], Value::Null);
        let local = json!({"agents": [], "parts": [], "last_check": null});
        assert_eq!(drawn(&ledger(), &local, 0)["parts"]["ok"], Value::Null);
        let gone = json!({"available": false, "reason": "no answer"});
        assert_eq!(drawn(&gone, &Value::Null, 0)["phase"], "unknown");
    }

    #[test]
    fn what_a_closed_rally_never_started_is_beside_its_count() {
        let mut ledger = ledger();
        assert_eq!(
            drawn(&ledger, &Value::Null, 0)["planned_not_started"],
            json!([])
        );
        ledger["rallies"] = json!({"open": null, "rallies": [
            {"name": "R", "seq": 20, "projects": ["APP"], "closed": {"seq": 21, "at_ms": 9}}]});
        let before = drawn(&ledger, &Value::Null, 0);
        ledger["rallies"]["rallies"][0]["planned_not_started"] = json!(["APP-1", "APP-2"]);
        let got = drawn(&ledger, &Value::Null, 0);
        assert_eq!(
            got["planned_not_started"],
            json!([{"id": "APP-1", "title": "One"}, {"id": "APP-2", "title": "Two"}])
        );
        for same in ["phase", "total", "checked", "goals"] {
            assert_eq!(got[same], before[same], "{same}");
        }
        assert_eq!(
            (&got["phase"], &got["total"]),
            (&json!("closed"), &json!(0))
        );
    }

    #[test]
    fn what_is_only_starting_isn_t_shown_as_stopped() {
        let local = |not_started: Value| json!({"agents": [], "parts": [{"name": "backups", "ok": false}], "not_started": not_started});
        let starting = local(json!({"watchman": "starting", "lamplighter": "starting"}));
        let got = drawn(&ledger(), &starting, 0);
        for who in ["watchman", "lamplighter"] {
            assert_eq!(got[who]["running"], Value::Null);
            assert_eq!(got[who]["not_started"], "starting");
        }
        assert_eq!(got["parts"], json!({"ok": null, "stopped": []}));
        // Waiting on the person can last, so a part that's down shows.
        let got = drawn(&ledger(), &local(json!({"lamplighter": "waiting"})), 0);
        assert_eq!(got["watchman"]["running"], false);
        assert_eq!(got["lamplighter"]["running"], Value::Null);
        assert_eq!(got["parts"]["stopped"], json!(["backups"]));
    }

    #[test]
    fn a_stopped_part_shows_whatever_the_last_check_said() {
        let local = json!({
            "agents": [{"name": "team-1", "ok": true}, {"name": "team-2", "ok": false},
                       {"name": "lamplighter", "ok": true}],
            "parts": [{"name": "viewer", "ok": true}, {"name": "ledger", "ok": false}],
            "last_check": {"at_ms": 0, "parts": [{"name": "ledger", "ok": true}]},
        });
        let got = drawn(&ledger(), &local, MINUTE);
        assert_eq!(
            got["parts"],
            json!({"ok": false, "stopped": ["ledger"], "shown": null, "unsent": null})
        );
        let words = json!([
            "Rally's key for messages isn't accepted",
            "Type rally stop, then rally, in a terminal"
        ]);
        let refused = json!({"agents": [], "parts": [
            {"name": "messages", "ok": false, "detail": "secret path", "shown": words}]});
        let shown = drawn(&ledger(), &refused, 0);
        assert_eq!(shown["parts"]["shown"], words);
        assert!(!shown.to_string().contains("secret path"));
        // RAL-345: these run, and what they send reaches nobody. The later one's words are the more pressing.
        let unsent = json!({"agents": [], "parts": [
            {"name": "digest", "ok": true, "detail": "long", "unsent": ["a", "b"]},
            {"name": "checks", "ok": true, "detail": "long", "unsent": ["c", "d"]}]});
        let unsent = &drawn(&ledger(), &unsent, 0)["parts"];
        assert_eq!(
            (&unsent["ok"], &unsent["unsent"]),
            (&json!(true), &json!(["c", "d"]))
        );
        assert_eq!(got["lamplighter"]["check"], "fresh");
        assert_eq!(team(&got, "team-1")["running"], true);
        assert_eq!(team(&got, "team-2")["running"], false);
        assert_eq!(team(&got, "team-4")["running"], false);
        assert!(
            got["teams"]
                .as_array()
                .unwrap()
                .iter()
                .all(|t| t["name"] != "lamplighter")
        );
        let late = drawn(&ledger(), &local, 21 * MINUTE);
        assert_eq!(late["lamplighter"]["check"], "late");
        assert_eq!(
            drawn(&ledger(), &local, 20 * MINUTE)["lamplighter"]["check"],
            "fresh"
        );
    }

    #[test]
    fn a_team_the_watchman_hasn_t_started_yet_hasn_t_stopped() {
        let local = json!({"agents": [{"name": "watchman", "ok": true}], "not_started": {"team-1": "waiting"}});
        let got = drawn(&ledger(), &local, 0);
        let one = team(&got, "team-1");
        assert_eq!(
            (&one["running"], &one["not_started"]),
            (&Value::Null, &json!("waiting"))
        );
        let two = team(&got, "team-2");
        assert_eq!(
            (&two["running"], &two["not_started"]),
            (&json!(false), &Value::Null)
        );
    }

    #[test]
    fn a_team_at_a_prompt_waits_for_you() {
        let mark = json!({"kind": "permission_prompt", "at_ms": 5});
        let local = json!({"agents": [{"name": "team-1", "ok": true, "waiting_for_you": mark},
                                      {"name": "team-2", "ok": true, "waiting_for_you": null}]});
        let got = drawn(&ledger(), &local, 0);
        assert_eq!(team(&got, "team-1")["waiting_for_you"], 5);
        assert_eq!(team(&got, "team-1")["not_begun"], false);
        let begins = json!({"agents": [{"name": "team-1", "ok": true,
                                        "waiting_for_you": {"kind": "not_begun", "at_ms": 6}}]});
        let begins = drawn(&ledger(), &begins, 0);
        assert_eq!(team(&begins, "team-1")["not_begun"], true);
        assert_eq!(team(&begins, "team-1")["waiting_for_you"], 6);
        assert_eq!(team(&got, "team-2")["waiting_for_you"], Value::Null);
        assert_eq!(got["lamplighter"]["waiting_for_you"], Value::Null);
    }

    #[test]
    fn before_a_rally_and_after_one() {
        let mut before = ledger();
        before["rallies"] = json!({"open": null, "rallies": []});
        let got = drawn(&before, &Value::Null, 0);
        assert_eq!((&got["phase"], &got["total"]), (&json!("none"), &json!(0)));
        let mut after = ledger();
        after["rallies"] = json!({"open": null, "rallies": [{
            "name": "R", "at_ms": 1, "seq": 2, "projects": ["APP"], "closed": {"at_ms": 6}}]});
        let got = drawn(&after, &Value::Null, 0);
        assert_eq!(
            (&got["phase"], &got["closed_at_ms"]),
            (&json!("closed"), &json!(6))
        );
        assert_eq!(got["total"], 4, "WEB-1 isn't its project's");
        assert_eq!(got["checked"], 1);
    }

    #[test]
    fn stories_are_grouped_by_the_rally_s_legs_when_it_has_them() {
        let mut with = ledger();
        with["rallies"]["open"]["legs"] =
            json!([{"leg": "1", "title": "Why"}, {"leg": "2", "title": "None"}]);
        with["stories"]["APP-1"]["leg"] = json!("1");
        let got = drawn(&with, &Value::Null, 0);
        let goals: Vec<(&Value, usize)> = got["goals"]
            .as_array()
            .unwrap()
            .iter()
            .map(|g| (&g["name"], g["stories"].as_array().unwrap().len()))
            .collect();
        assert_eq!(goals, [(&json!("Why"), 1), (&json!("Other work"), 3)]);
    }
}
