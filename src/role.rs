//! What each role is told and is doing (RAL-353): the person's standing instructions in their own words, and the role's
//! current priorities, read from the ledger. The person and the agent read the same thing with `rally role`, and it's
//! what a new agent for the role is given, since it can't read the old one's conversation.
//!
//! An instruction is a grant with the scope [`INSTRUCTION`], and the priorities are the note of the role's
//! `team-state`, so that 0.1.1 still reads and writes the ledger. An instruction's record approves nothing: it's an
//! agent's note of what was said.

use serde_json::{Value, json};

use crate::ledger::{Answer, Change, Ledger, Standing, StandingKind, same_name};
use crate::views::UNTRUSTED_TEXT;

/// The scope of a grant that is an instruction.
pub const INSTRUCTION: &str = "instruction";

/// The team an instruction for every team names.
pub const TEAMS: &str = "teams";

/// The most things listed as newer than the priorities.
const ROWS: usize = 12;

/// The roles with one agent each. They declare a state as teams do, and aren't counted as teams.
const ALONE: [&str; 2] = ["watchman", "lamplighter"];

/// Between [`INSTRUCTION`] and the project it was given in, in the scope. The operator hasn't decided for good whether an
/// instruction names its project: without it, [`scope`] is [`INSTRUCTION`] again, and what's recorded still reads.
const IN: &str = " in ";

/// The scope of an instruction given in `project`, by its folder's name.
pub fn scope(project: Option<&str>) -> String {
    match project {
        Some(project) => format!("{INSTRUCTION}{IN}{project}"),
        None => INSTRUCTION.to_owned(),
    }
}

/// What follows [`INSTRUCTION`] in the scope of one. `None`: it's no instruction.
fn after_the_word(standing: &Standing) -> Option<&str> {
    let scope = standing.scope.as_deref()?.trim();
    let rest = scope.strip_prefix(INSTRUCTION)?;
    let ours =
        standing.standing == StandingKind::Grant && (rest.is_empty() || rest.starts_with(IN));
    ours.then_some(rest)
}

pub fn is_instruction(standing: &Standing) -> bool {
    after_the_word(standing).is_some()
}

/// The project it was given in, if that was recorded.
fn project_of(standing: &Standing) -> Option<&str> {
    after_the_word(standing)?.strip_prefix(IN).map(str::trim)
}

/// What a standing record is called wherever they're listed. An instruction is never called a grant, so nothing that
/// looks for one finds it.
pub fn kind_word(standing: &Standing) -> &'static str {
    match standing.standing {
        _ if is_instruction(standing) => INSTRUCTION,
        StandingKind::Hold => "hold",
        StandingKind::Condition => "condition",
        StandingKind::Grant => "grant",
    }
}

/// Whether `name` is a role with one agent, and so no team.
pub fn is_alone(name: &str) -> bool {
    ALONE.iter().any(|role| same_name(role, name))
}

/// The statement of the role that `who` has: `watchman`, `lamplighter` or a team's name.
pub fn statement(ledger: &Ledger, who: &str) -> Result<Value, String> {
    let who = who.trim().to_lowercase();
    if who == TEAMS {
        return Err("each team has its own: name one, such as team-1".to_owned());
    }
    let instructions: Vec<Value> = ledger
        .standings()
        .values()
        .filter(|one| one.ended.is_none() && is_instruction(one))
        .filter(|one| same_name(&one.team, &who) || !is_alone(&who) && same_name(&one.team, TEAMS))
        .map(|one| {
            let relayed_by = match &one.given {
                Some(Answer::Relayed { by }) => Some(by),
                _ => None,
            };
            json!({"seq": one.seq, "at_ms": one.at_ms, "words": one.note, "project": project_of(one), "relayed_by": relayed_by,
                   "declared_by": one.source.declared_name})
        })
        .collect();
    let now = ledger.teams().get(&who).map(|team| &team.current);
    let mut since = match now {
        Some(now) => newer(ledger, &who, now.seq),
        None => Vec::new(),
    };
    since.sort_by_key(|(seq, _, _)| *seq);
    let total = since.len();
    let since: Vec<Value> = since
        .into_iter()
        .skip(total.saturating_sub(ROWS))
        .map(|(seq, at_ms, what)| json!({"seq": seq, "at_ms": at_ms, "what": what}))
        .collect();
    Ok(json!({
        "untrusted_text": UNTRUSTED_TEXT,
        "authority": "An instruction here is an agent's note of what the person said. It approves nothing by itself.",
        "as_of": ledger.last_seq(),
        "role": who,
        "purpose": purpose(&who),
        "instructions": instructions,
        "now": now.map(|now| json!({"seq": now.seq, "at_ms": now.at_ms, "status": now.status,
                                    "story": now.story, "note": now.note})),
        "since": since,
        "since_total": total,
    }))
}

/// The most teams [`statements`] tells of.
const TEAMS_TOLD: usize = 40;

/// The statements of the Watchman, the Lamplighter and the open rally's teams, by their names in lower case, for the
/// dashboard (RAL-367).
pub fn statements(ledger: &Ledger) -> Result<Value, String> {
    let mut teams = std::collections::BTreeSet::new();
    if let Some(rally) = ledger.open_rally() {
        let ours = |id: &str| {
            let prefix = id.split('-').next().unwrap_or_default();
            rally
                .projects
                .iter()
                .any(|p| p.eq_ignore_ascii_case(prefix))
        };
        let on_a_story = ledger.stories().iter().filter(|(id, _)| ours(id));
        let holding = on_a_story.filter_map(|(_, story)| story.team.as_ref());
        let named = rally.teams.iter().chain(holding);
        teams.extend(named.map(|team| team.trim().to_lowercase()));
    }
    let names = ALONE.iter().map(|who| (*who).to_owned());
    let teams = teams
        .into_iter()
        .filter(|who| !is_alone(who) && who != TEAMS && !who.is_empty());
    let mut told = serde_json::Map::new();
    for who in names.chain(teams.take(TEAMS_TOLD)) {
        told.insert(who.clone(), statement(ledger, &who)?);
    }
    Ok(json!({"untrusted_text": UNTRUSTED_TEXT, "as_of": ledger.last_seq(), "roles": told}))
}

/// What others recorded after `seq` that `who` has to act on or know of.
fn newer(ledger: &Ledger, who: &str, seq: u64) -> Vec<(u64, i64, String)> {
    let mut found = Vec::new();
    let watchman = same_name(who, "watchman");
    for (id, story) in ledger.stories() {
        for entry in story.history.iter().filter(|entry| entry.seq > seq) {
            let by = entry.source.declared_name.as_deref().unwrap_or_default();
            let what = match &entry.change {
                Change::Submit { team, .. } if watchman => format!("{team} handed in {id}"),
                Change::Assign {
                    team, end: false, ..
                } if same_name(team, who) => {
                    format!("{id} was assigned to {team}")
                }
                change if !is_alone(who) && !same_name(by, who) => {
                    let ours = story.submitted_by.iter().chain(&story.team);
                    if !ours.into_iter().any(|team| same_name(team, who)) {
                        continue;
                    }
                    match change {
                        Change::Verify { .. } => format!("{id} was verified"),
                        Change::SendBack { .. } => format!("{id} was sent back"),
                        Change::Merge { .. } => format!("{id} was merged"),
                        _ => continue,
                    }
                }
                _ => continue,
            };
            found.push((entry.seq, entry.at_ms, what));
        }
    }
    for blocker in ledger.blockers().values() {
        let ours = same_name(&blocker.team, who);
        let on_us = blocker
            .on_team
            .as_deref()
            .is_some_and(|on| same_name(on, who));
        let about = blocker.story.as_deref().unwrap_or("its work");
        if blocker.seq > seq && blocker.closed.is_none() && on_us && !ours {
            let what = format!("{} waits for the {who} on {about}", blocker.team);
            found.push((blocker.seq, blocker.at_ms, what));
        }
        if let Some(closed) = blocker.closed.as_ref().filter(|end| ours && end.seq > seq) {
            found.push((
                closed.seq,
                closed.at_ms,
                format!("what stopped {about} was cleared"),
            ));
        }
    }
    for item in ledger
        .operator_items()
        .values()
        .filter(|item| same_name(&item.team, who))
    {
        if let Some(closed) = item.closed.as_ref().filter(|end| end.seq > seq) {
            let what = format!("the person closed inbox item #{}", item.seq);
            found.push((closed.seq, closed.at_ms, what));
        }
    }
    found
}

/// What the role is for, in a sentence or two.
fn purpose(who: &str) -> &'static str {
    match who {
        "watchman" => {
            "Talks with you, splits the work, starts the teams, checks what they finish and reports."
        }
        "lamplighter" => {
            "Keeps Rally and this computer running well, so the teams don't run out of memory or disk space."
        }
        _ => "Does the stories the Watchman gives it, in its own copy of the project.",
    }
}

/// Words from the ledger on one line, whole: only what can't be seen, or would move a terminal's cursor, is left out.
fn whole(text: &str) -> String {
    let lines: Vec<&str> = text.split_whitespace().collect();
    lines
        .join(" ")
        .chars()
        .filter(|c| !c.is_control() && !crate::record::is_invisible(*c))
        .collect()
}

/// `statement` for a person to read. `agent`: the program that has the role. `date` and `time`: a moment in the
/// person's own words for it. `here`: the project Rally runs in, which goes without saying.
pub fn text(
    statement: &Value,
    agent: Option<&str>,
    here: Option<&str>,
    date: impl Fn(i64) -> String,
    time: impl Fn(i64) -> String,
) -> String {
    let clean = |value: &Value| whole(value.as_str().unwrap_or_default());
    let at = |row: &Value| row["at_ms"].as_i64().unwrap_or(0);
    let who = statement["role"].as_str().unwrap_or_default();
    let name = match who {
        "watchman" => "The Watchman".to_owned(),
        "lamplighter" => "The Lamplighter".to_owned(),
        team => whole(team),
    };
    let agent = agent.map(|agent| format!(" ({agent})")).unwrap_or_default();
    let mut lines = vec![format!("{name}{agent}"), clean(&statement["purpose"])];
    let all = |what: &str| statement[what].as_array().cloned().unwrap_or_default();
    let instructions = all("instructions");
    if instructions.is_empty() {
        lines.push("Your instructions: none on record.".to_owned());
    } else {
        lines.push("Your instructions:".to_owned());
    }
    for one in &instructions {
        let by = match one["relayed_by"].as_str() {
            Some(by) => format!(" (passed on by {})", whole(by)),
            None => String::new(),
        };
        let given_in = match one["project"].as_str() {
            Some(project) if Some(project) != here => format!(", in {}", whole(project)),
            _ => String::new(),
        };
        lines.push(format!(
            "- {}{given_in}: \"{}\"{by}",
            date(at(one)),
            clean(&one["words"])
        ));
    }
    let now = &statement["now"];
    if now.is_null() {
        lines.push("In hand: nothing noted yet.".to_owned());
        return lines.join("\n");
    }
    let status = now["status"].as_str().unwrap_or_default();
    let what = match (now["note"].as_str(), now["story"].as_str()) {
        (Some(_), _) => clean(&now["note"]),
        (None, Some(_)) => format!("{status} on {}", clean(&now["story"])),
        (None, None) => status.to_owned(),
    };
    lines.push(format!("Now, as of {}: {what}", time(at(now))));
    let since = all("since");
    if !since.is_empty() {
        let told: Vec<String> = since
            .iter()
            .map(|row| format!("{} ({})", clean(&row["what"]), time(at(row))))
            .collect();
        let total = statement["since_total"].as_u64().unwrap_or(0) as usize;
        let more = match total.saturating_sub(since.len()) {
            0 => String::new(),
            more => format!("{more} earlier things, then "),
        };
        lines.push(format!("Since then: {more}{}.", told.join("; ")));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::{Kind, Record, Source};

    fn by(name: &str, body: Value) -> Record {
        let source = Source {
            credential: "a1".into(),
            declared_name: Some(name.into()),
            request: None,
        };
        Record::new(Kind::Declared, source, 1, body).unwrap()
    }

    fn told(team: &str, words: &str) -> Value {
        json!({"change": "standing", "standing": "grant", "team": team, "scope": INSTRUCTION, "note": words,
               "given": {"from": "direct"}})
    }

    /// The long case: hours of work, with instructions given, ended and replaced.
    #[test]
    fn a_long_run_is_told_whole_and_only_what_is_in_force() {
        let sha = "a".repeat(40);
        let mut records = vec![
            by(
                "watchman",
                told("watchman", "merge everything once it's checked"),
            ),
            by("watchman", told("watchman", "ask me before a release")),
            by("watchman", told("teams", "never touch the old API")),
            by(
                "watchman",
                json!({"change": "standing", "standing": "grant", "team": "watchman",
                "scope": "deploys to staging", "note": "a real grant", "given": {"from": "direct"}}),
            ),
        ];
        for n in 1..=4 {
            let (story, team) = (format!("APP-{n}"), format!("team-{n}"));
            records.push(by("watchman", json!({"change": "ready", "story": story})));
            records.push(by(
                &team,
                json!({"change": "claim", "story": story, "team": team}),
            ));
        }
        records.push(by(
            "watchman",
            json!({"change": "end_standing", "standing": 1, "note": "changed"}),
        ));
        records.push(by(
            "watchman",
            told("watchman", "merge nothing until Friday"),
        ));
        records.push(by(
            "watchman",
            json!({"change": "team_state", "team": "watchman", "status": "working",
            "note": "an old plan"}),
        ));
        records.push(by(
            "watchman",
            json!({"change": "team_state", "team": "watchman", "status": "working",
            "note": "checking APP-7; then the release notes"}),
        ));
        records.push(by(
            "team-2",
            json!({"change": "submit", "story": "APP-2", "team": "team-2",
            "evidence": format!("o/r@{sha}")}),
        ));
        records.push(by(
            "team-3",
            json!({"change": "block", "team": "team-3", "on_team": "watchman",
            "story": "APP-3", "note": "which port?"}),
        ));
        let ledger = Ledger::replay(&records).unwrap();

        let watchman = statement(&ledger, "Watchman").unwrap();
        let said = text(
            &watchman,
            Some("Codex"),
            None,
            |_| "29 December".into(),
            |_| "14:05".into(),
        );
        assert_eq!(
            said,
            "The Watchman (Codex)\n\
             Talks with you, splits the work, starts the teams, checks what they finish and reports.\n\
             Your instructions:\n\
             - 29 December: \"ask me before a release\"\n\
             - 29 December: \"merge nothing until Friday\"\n\
             Now, as of 14:05: checking APP-7; then the release notes\n\
             Since then: team-2 handed in APP-2 (14:05); team-3 waits for the watchman on APP-3 (14:05)."
        );
        let team = statement(&ledger, "team-1").unwrap();
        assert_eq!(team["instructions"][0]["words"], "never touch the old API");
        assert_eq!(team["instructions"].as_array().unwrap().len(), 1);
        let said = text(&team, None, None, |_| String::new(), |_| String::new());
        assert!(said.ends_with("In hand: nothing noted yet."), "{said}");
        assert!(
            statement(&ledger, "lamplighter").unwrap()["instructions"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        assert!(statement(&ledger, "teams").is_err());
    }

    /// One given in another project says so, and one with no project recorded doesn't.
    #[test]
    fn an_instruction_names_its_project_where_it_differs() {
        let given = |scope: String, words: &str| {
            let mut body = told("watchman", words);
            body["scope"] = json!(scope);
            by("watchman", body)
        };
        let ledger = Ledger::replay(&[
            given(scope(Some("shop")), "one"),
            given(scope(Some("the app")), "two"),
            given(scope(None), "three"),
            given("instructions for deploys".into(), "a real grant"),
        ])
        .unwrap();
        let statement = statement(&ledger, "watchman").unwrap();
        let said = |here| {
            text(
                &statement,
                None,
                here,
                |_| "1 May".into(),
                |_| String::new(),
            )
        };
        let shop = said(Some("shop"));
        assert!(
            shop.contains("- 1 May: \"one\"\n- 1 May, in the app: \"two\"\n- 1 May: \"three\"\n"),
            "{shop}"
        );
        assert!(!shop.contains("a real grant"), "{shop}");
        assert!(said(None).contains("- 1 May, in shop: \"one\""));
    }

    /// The next agent has nothing but these words, so none is cut, escaped or dropped.
    #[test]
    fn the_persons_words_are_shown_whole() {
        let words = format!(
            "keep <Button> & \"Save\" as they are; {}and ask me first",
            "check it twice, ".repeat(60)
        );
        let plan = format!("{}then APP-9", "one more thing; ".repeat(60));
        let state =
            json!({"change": "team_state", "team": "watchman", "status": "working", "note": plan});
        let hidden = "wait\u{202e} for\u{200b} me\u{1b}[2J";
        let ledger = Ledger::replay(&[
            by("watchman", told("watchman", &words)),
            by("watchman", told("watchman", hidden)),
            by("watchman", state),
        ])
        .unwrap();
        let said = text(
            &statement(&ledger, "watchman").unwrap(),
            None,
            None,
            |_| "1 May".into(),
            |_| "14:05".into(),
        );
        assert!(said.contains(&format!("- 1 May: \"{words}\"\n")), "{said}");
        assert!(
            said.contains(&format!("Now, as of 14:05: {plan}")),
            "{said}"
        );
        assert!(said.contains("- 1 May: \"wait for me[2J\""), "{said}");
    }

    /// RAL-367: the dashboard reads them all at once, each the same as `rally role` shows.
    #[test]
    fn the_dashboard_is_told_of_each_role_in_the_open_rally() {
        let mut records = vec![
            by("watchman", told("teams", "never touch the old API")),
            by(
                "old",
                json!({"change": "team_state", "team": "old", "status": "working"}),
            ),
        ];
        let names = |ledger: &Ledger| -> Vec<String> {
            let all = statements(ledger).unwrap();
            all["roles"].as_object().unwrap().keys().cloned().collect()
        };
        let ledger = Ledger::replay(&records).unwrap();
        assert_eq!(names(&ledger), ["lamplighter", "watchman"]);
        records.push(by(
            "watchman",
            json!({"change": "open_rally", "name": "r", "projects": ["APP"], "teams": ["Team-1"]}),
        ));
        records.push(by("watchman", json!({"change": "ready", "story": "APP-1"})));
        records.push(by(
            "team-2",
            json!({"change": "claim", "story": "APP-1", "team": "team-2"}),
        ));
        let ledger = Ledger::replay(&records).unwrap();
        assert_eq!(
            names(&ledger),
            ["lamplighter", "team-1", "team-2", "watchman"]
        );
        let all = statements(&ledger).unwrap();
        assert_eq!(
            all["roles"]["team-1"],
            statement(&ledger, "team-1").unwrap()
        );
        assert_eq!(
            all["roles"]["team-1"]["instructions"][0]["words"],
            "never touch the old API"
        );
    }

    /// An instruction gives no authority: whatever lists grants, or looks for one, doesn't get it as a grant.
    #[test]
    fn an_instruction_is_never_a_grant_to_anything_that_reads_them() {
        let ledger = Ledger::replay(&[by("watchman", told("watchman", "merge it all"))]).unwrap();
        let hashes = vec!["0".repeat(64)];
        let brief = crate::brief::brief(&ledger, &hashes, None, 5);
        assert_eq!(brief["grants_total"], 0, "{brief}");
        assert_eq!(brief["instructions"][0]["note"], "merge it all");
        let short = crate::watchman_brief::brief(&ledger, &hashes, None, 5);
        assert!(!short.to_string().contains("\"grant\""), "{short}");
        let page = crate::views::Page::default();
        let listed = crate::views::standings(&ledger, &page).unwrap();
        assert_eq!(listed["standings"][0]["standing"], INSTRUCTION);
        // Nor is it a condition that a merge has to look at.
        assert!(crate::merge_notes::conditions_naming(&listed, "APP-1").is_empty());
    }

    #[test]
    fn the_watchman_and_the_lamplighter_are_no_teams() {
        let state = |who: &str| json!({"change": "team_state", "team": who, "status": "working", "note": "n"});
        let ledger = Ledger::replay(&[
            by("watchman", state("watchman")),
            by("lamplighter", state("lamplighter")),
            by("team-1", state("team-1")),
        ])
        .unwrap();
        let page = crate::views::Page::default();
        let teams = crate::views::teams(&ledger, None, &page).unwrap();
        assert_eq!(
            teams["teams"]
                .as_object()
                .unwrap()
                .keys()
                .collect::<Vec<_>>(),
            ["team-1"]
        );
        let brief = crate::brief::brief(&ledger, &vec!["0".repeat(64); 3], None, 5);
        assert_eq!(brief["teams_total"], 1, "{brief}");
    }
}
