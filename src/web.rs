//! The read-only viewer (RAL-25, RAL-27, RAL-29): a page on this machine's loopback address.
//!
//! It holds no write path: it reads the ledger with a read-only credential or from a file, roadmap
//! files through `gh`, and the roster from Marshal's daemon (RAL-199). Those are read by a background
//! thread, so requests never wait on them and a page can always show how old its data is.
//!
//! A web page in the same browser is the threat here. Requests must name this address in `Host`,
//! which stops DNS rebinding, and any `Origin` must be this page's own. A request the browser marks
//! as from another site is refused. Nothing sends CORS headers, and the content security policy
//! allows no inline script. Only a signed-in browser is served (RAL-29). The long-lived key stays
//! in a private file and never goes in a URL: `rally web --login` sends it in a header to ask the
//! running viewer for a one-time code. Opening `/?code=<code>` shows a "Sign in" button, and only
//! the button's POST spends the code, which works once, within a minute (RAL-73). It becomes a
//! random session cookie, HttpOnly and SameSite=Strict. A session holds only while the key it was
//! made under is the one in the file, so `rally web --new-key` signs every browser out. Sessions are
//! kept, as hashes, in a private file beside the key, so a restart signs no one out (RAL-80). See
//! `docs/web.md`.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::net::{SocketAddr, TcpListener};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::extract::{Request, State};
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Json, Response};
use axum::routing::get;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::answers::{Answers, Asked};
use crate::views::UNTRUSTED_TEXT;

const INDEX: &str = include_str!("../web/index.html");
const APP_JS: &str = include_str!("../web/app.js");
const APP_CSS: &str = concat!(
    include_str!("../web/base.css"),
    include_str!("../web/app.css")
);
/// The main screen (RAL-282). The tables above are its details page.
const LANTERN: &str = include_str!("../web/lantern.html");
const LANTERN_JS: &str = include_str!("../web/lantern.js");
const LANTERN_CSS: &str = concat!(
    include_str!("../web/base.css"),
    include_str!("../web/lantern.css")
);
const SIGN_IN: &str = include_str!("../web/sign-in.html");
const PASTE_CODE: &str = include_str!("../web/paste-code.html");
const SIGN_IN_CSS: &str = concat!(
    include_str!("../web/base.css"),
    include_str!("../web/sign-in.css")
);

/// A fingerprint of the page code this viewer serves (RAL-112): the first 16 hex digits of the
/// SHA-256 of its index page, script and stylesheet. The page is stamped with it and every status
/// carries it, so a tab left open across a restart onto new page code sees the change and reloads.
pub fn page_code() -> &'static str {
    static CODE: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
        use sha2::{Digest, Sha256};
        let mut hash = Sha256::new();
        for part in [INDEX, APP_JS, APP_CSS, LANTERN, LANTERN_JS, LANTERN_CSS] {
            hash.update((part.len() as u64).to_le_bytes());
            hash.update(part.as_bytes());
        }
        hex::encode(hash.finalize())[..16].to_owned()
    });
    &CODE
}

/// The index page, stamped with its page code (RAL-112).
fn index_page() -> &'static str {
    static PAGE: std::sync::LazyLock<String> =
        std::sync::LazyLock::new(|| INDEX.replace("PAGE_CODE", page_code()));
    &PAGE
}

/// The main screen, stamped the same way.
fn lantern_page() -> &'static str {
    static PAGE: std::sync::LazyLock<String> =
        std::sync::LazyLock::new(|| LANTERN.replace("PAGE_CODE", page_code()));
    &PAGE
}

/// The projects shown by default.
pub const DEFAULT_PROJECTS: &str = include_str!("../web/projects.json");

const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; \
                   base-uri 'none'; form-action 'none'; frame-ancestors 'none'";
/// The sign-in page's policy: no script at all, and its one form may post back here.
const SIGN_IN_CSP: &str = "default-src 'none'; style-src 'self'; base-uri 'none'; \
                           form-action 'self'; frame-ancestors 'none'";
const LIVE_EVERY: Duration = Duration::from_secs(30);
/// How often the viewer looks at the ledger's change mark, between full reads (RAL-234).
const MARK_EVERY: Duration = Duration::from_secs(3);
/// How often the viewer looks at what the launcher started.
const LOCAL_EVERY: Duration = Duration::from_secs(5);
const ROADMAPS_EVERY: Duration = Duration::from_secs(300);
const COMMAND_LIMIT: Duration = Duration::from_secs(20);

/// A project's roadmap, and what its ticks mean there.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Project {
    pub name: String,
    pub prefix: String,
    pub repo: String,
    pub path: String,
    pub tick_meaning: String,
    /// The Rally team that works this roadmap, for `rally wake` (RAL-54).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team: Option<String>,
    /// Whose gate the project's merges pass, when it isn't CI on GitHub, such as "the
    /// watchman's" (RAL-161): its merges aren't looked for on GitHub, and the digest says so once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate: Option<String>,
    /// That team's sessions on Muster's roster: Muster project names or session nicknames, listed
    /// explicitly, since a session's project doesn't always name its team.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sessions: Vec<String>,
    /// What `rally stalls` checks for this project, as the file's keeper declares it (RAL-164).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stalls: Option<StallsConfig>,
    /// The folder in the repository where the team keeps its day notes, as `YYYY-MM-DD.md`, such
    /// as `docs/notes` (RAL-280). Without it none are looked for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub day_notes: Option<String>,
    /// The folder in the repository where the watchman keeps its writeups of the whole rally, in
    /// the same form (RAL-280). One project at most has it; the first that does is read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub watchman_notes: Option<String>,
}

/// A project's own stall checks (RAL-164): its heavy-run lock files, which may hold `*` or `?` in
/// the file name, and how long a holder may run doing almost nothing before it's possibly hung,
/// such as "5m". Written down by the projects list's keeper, so the windows are agreed config.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StallsConfig {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub locks: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hung_after: Option<String>,
}

/// Every field a projects list's entry may have, for [`parse_projects`].
pub const PROJECT_FIELDS: &[&str] = &[
    "name",
    "prefix",
    "repo",
    "path",
    "tick_meaning",
    "team",
    "gate",
    "sessions",
    "stalls",
    "day_notes",
    "watchman_notes",
];

/// A projects list, tolerating fields this build doesn't know (RAL-164): each is left out, with a
/// warning naming it, rather than the whole file refused. The file is shared by the CLI, the
/// digest loop and the viewer, and a field added for a newer build mustn't stop an older one
/// reading it at all.
pub fn parse_projects(text: &str) -> Result<(Vec<Project>, Vec<String>), String> {
    let mut value: Value = serde_json::from_str(text).map_err(|e| format!("it isn't JSON: {e}"))?;
    let entries = value.as_array_mut().ok_or("it isn't a list of projects")?;
    let mut warnings = Vec::new();
    for (index, entry) in entries.iter_mut().enumerate() {
        let Some(object) = entry.as_object_mut() else {
            continue;
        };
        let name = object
            .get("prefix")
            .and_then(Value::as_str)
            .map_or_else(|| format!("entry {}", index + 1), str::to_owned);
        let unknown: Vec<String> = object
            .keys()
            .filter(|key| !PROJECT_FIELDS.contains(&key.as_str()))
            .cloned()
            .collect();
        for key in unknown {
            object.remove(&key);
            warnings.push(format!(
                "the projects list's {name} has a field this build doesn't know, `{key}`, so \
                 it's left out: a newer rally knows it"
            ));
        }
    }
    let projects: Vec<Project> =
        serde_json::from_value(value).map_err(|e| format!("it isn't a list of projects: {e}"))?;
    Ok((projects, warnings))
}

/// Counts of checkboxes.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Boxes {
    pub ticked: u32,
    pub total: u32,
    pub percent: u32,
}

/// The checkboxes under one heading.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Section {
    pub name: String,
    pub ticked: u32,
    pub total: u32,
}

/// A fence line's character, its length and what follows it: three or more backticks or tildes,
/// indented by at most three spaces. A backtick fence's info string can't hold a backtick.
pub(crate) fn fence_marker(line: &str) -> Option<(char, usize, &str)> {
    let indent = line.len() - line.trim_start_matches(' ').len();
    if indent > 3 {
        return None;
    }
    let rest = &line[indent..];
    let kind = rest.chars().next().filter(|c| *c == '`' || *c == '~')?;
    let length = rest.len() - rest.trim_start_matches(kind).len();
    if length < 3 {
        return None;
    }
    let after = &rest[length..];
    if kind == '`' && after.contains('`') {
        return None;
    }
    Some((kind, length, after))
}

/// Every checkbox line outside code fences: the `##` heading it's under, whether it's ticked, the
/// text after the box, and its line number from 1. The counts and the story list both read lines
/// through this.
fn roadmap_items(text: &str) -> Vec<(String, bool, String, usize)> {
    let mut items = Vec::new();
    let mut current = "Before the first heading".to_owned();
    // The open fence's character and length, as CommonMark has them.
    let mut fence: Option<(char, usize)> = None;
    for (index, line) in text.lines().enumerate() {
        let trimmed = line.trim_start();
        let marker = fence_marker(line);
        match (fence, marker) {
            (None, Some((kind, length, _))) => {
                fence = Some((kind, length));
                continue;
            }
            (Some((open, open_length)), Some((kind, length, rest)))
                if kind == open && length >= open_length && rest.trim().is_empty() =>
            {
                fence = None;
                continue;
            }
            (Some(_), _) => continue,
            (None, None) => {}
        }
        if let Some(heading) = trimmed.strip_prefix("## ") {
            current = heading.trim().to_owned();
            continue;
        }
        let item = trimmed
            .strip_prefix("- [")
            .or_else(|| trimmed.strip_prefix("* ["));
        let ticked = match item.and_then(|rest| rest.get(..2)) {
            Some("x]" | "X]") => true,
            Some(" ]") => false,
            _ => continue,
        };
        let after = item.and_then(|rest| rest.get(2..)).unwrap_or("").trim();
        items.push((current.clone(), ticked, after.to_owned(), index + 1));
    }
    items
}

/// Counts a roadmap's checkboxes overall and by `##` heading, ignoring examples in code fences.
pub fn parse_roadmap(text: &str) -> (Boxes, Vec<Section>) {
    let mut sections: Vec<Section> = Vec::new();
    for (name, ticked, _, _) in roadmap_items(text) {
        if sections.last().is_none_or(|section| section.name != name) {
            sections.push(Section {
                name,
                ticked: 0,
                total: 0,
            });
        }
        let section = sections.last_mut().expect("just added");
        section.total += 1;
        section.ticked += u32::from(ticked);
    }
    let total: u32 = sections.iter().map(|section| section.total).sum();
    let ticked: u32 = sections.iter().map(|section| section.ticked).sum();
    // Round down, so an unfinished roadmap never shows as 100%.
    let percent = (ticked * 100).checked_div(total).unwrap_or(0);
    (
        Boxes {
            ticked,
            total,
            percent,
        },
        sections,
    )
}

/// One story on a roadmap, for a project's page (RAL-43). The title is the roadmap's own words.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Story {
    pub id: Option<String>,
    pub title: String,
    pub ticked: bool,
    pub section: String,
    /// The roadmap line, from 1, for matching to blame. Not shown.
    #[serde(skip)]
    pub line: usize,
    /// For a ticked story, the date (`YYYY-MM-DD`) of the commit that last changed its line: the
    /// tick's date, unless the line was edited after it (RAL-44).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_changed: Option<String>,
}

const MAX_TITLE_CHARS: usize = 200;

/// The stories on a roadmap, the same boxes `parse_roadmap` counts. A line written as
/// `**PFX-1: Title.** …` gives the id and title; anything else keeps its opening words as the title.
pub fn parse_stories(text: &str, prefix: &str) -> Vec<Story> {
    roadmap_items(text)
        .into_iter()
        .map(|(section, ticked, after, line)| {
            let lead = after
                .strip_prefix("**")
                .and_then(|rest| rest.split_once("**"))
                .map_or(after.as_str(), |(bold, _)| bold)
                .trim();
            let (id, title) = match lead.split_once(':') {
                Some((id, title))
                    if id
                        .strip_prefix(prefix)
                        .and_then(|n| n.strip_prefix('-'))
                        .is_some_and(|n| {
                            !n.is_empty() && n.chars().all(|c| c.is_ascii_digit())
                        }) =>
                {
                    (Some(id.to_owned()), title.trim().trim_end_matches('.'))
                }
                _ => (None, lead),
            };
            Story {
                id,
                title: title.chars().take(MAX_TITLE_CHARS).collect(),
                ticked,
                section,
                line,
                last_changed: None,
            }
        })
        .collect()
}

/// GitHub's blame of a roadmap, as `(first line, last line, date)` for each range, from the
/// `ranges` of a GraphQL `blame`. Keeps only the lines and the date of the commit, as `YYYY-MM-DD`;
/// a range whose numbers or date don't parse is dropped, and so is everything else, including the
/// commit message, which an agent wrote.
pub fn shape_blame(value: &Value) -> Vec<(u64, u64, String)> {
    let Some(ranges) = value.as_array() else {
        return Vec::new();
    };
    ranges
        .iter()
        .filter_map(|range| {
            let first = range["startingLine"].as_u64()?;
            let last = range["endingLine"].as_u64()?;
            let date = range["commit"]["committedDate"].as_str()?.get(..10)?;
            let bytes = date.as_bytes();
            let is_date = bytes.len() == 10
                && bytes[4] == b'-'
                && bytes[7] == b'-'
                && [0, 1, 2, 3, 5, 6, 8, 9]
                    .iter()
                    .all(|&i| bytes[i].is_ascii_digit());
            (first >= 1 && first <= last && is_date).then(|| (first, last, date.to_owned()))
        })
        .collect()
}

/// Gives each ticked story the date of the blame range holding its line.
pub fn date_stories(stories: &mut [Story], ranges: &[(u64, u64, String)]) {
    for story in stories.iter_mut().filter(|story| story.ticked) {
        let line = story.line as u64;
        story.last_changed = ranges
            .iter()
            .find(|(first, last, _)| (*first..=*last).contains(&line))
            .map(|(_, _, date)| date.clone());
    }
}

/// Whether a `docs/muster` file name is a day summary: exactly `YYYY-MM-DD.md`.
fn is_day_file(name: &str) -> bool {
    let bytes = name.as_bytes();
    bytes.len() == 13
        && name.ends_with(".md")
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && [0, 1, 2, 3, 5, 6, 8, 9]
            .iter()
            .all(|&i| bytes[i].is_ascii_digit())
}

/// The newest day summary in a `docs/muster` listing, ignoring every other name.
pub fn latest_summary(names: &[String]) -> Option<String> {
    names.iter().filter(|name| is_day_file(name)).max().cloned()
}

const MAX_PR_TITLE_CHARS: usize = 300;

/// A project's recently merged PRs from `gh pr list --json number,title,mergedAt`, newest first,
/// keeping only those three fields. Titles are agent-written, so the page shows them as untrusted text.
pub fn shape_merged(value: &Value) -> Value {
    let mut rows: Vec<Value> = value
        .as_array()
        .map(|list| {
            list.iter()
                .filter_map(|pr| {
                    Some(json!({
                        "number": pr["number"].as_u64()?,
                        "title": pr["title"].as_str()?.chars().take(MAX_PR_TITLE_CHARS).collect::<String>(),
                        "merged_at": pr["mergedAt"].as_str()?,
                    }))
                })
                .collect()
        })
        .unwrap_or_default();
    rows.sort_by(|a, b| b["merged_at"].as_str().cmp(&a["merged_at"].as_str()));
    json!(rows)
}

/// The most blockers [`progress`] lists as holding up a roadmap's stories.
pub const TOP_BLOCKERS: usize = 10;

/// One roadmap's progress for the watchman's planning (RAL-23), from its roadmap reading and the
/// ledger reading. It never compares roadmaps or teams. When the roadmap or the ledger hasn't been
/// read, that part says so and why, rather than showing zeros.
pub fn progress(prefix: &str, roadmap: &Value, ledger: &Value) -> Value {
    let wanted = format!("{prefix}-");
    let mut value = json!({});
    let roadmap_stories = roadmap["stories"].as_array();
    let no_roadmap = roadmap["no_roadmap"].as_str();
    value["roadmap"] = match roadmap_stories {
        None if no_roadmap.is_some() => json!({"available": false, "none": no_roadmap}),
        None => json!({
            "available": false,
            "reason": roadmap["error"].as_str().unwrap_or("still reading it."),
        }),
        Some(_) => {
            let mut part = json!({"available": true, "read_at_ms": roadmap["read_at_ms"]});
            if let Some(error) = roadmap["error"].as_str() {
                // An older reading is kept after a failed one, so its age shows.
                part["last_read_failed"] = json!(error);
            }
            part
        }
    };
    if ledger["available"] != json!(true) || ledger["stories"].as_object().is_none() {
        value["ledger"] = json!({
            "available": false,
            "reason": ledger["reason"].as_str().unwrap_or("the ledger isn't readable, or failed its check."),
        });
        return value;
    }
    value["ledger"] = json!({"available": true, "as_of": ledger["as_of"]});
    let tracked: Vec<(&String, &Value)> = ledger["stories"]
        .as_object()
        .map(|stories| {
            stories
                .iter()
                .filter(|(id, _)| id.starts_with(&wanted))
                .collect()
        })
        .unwrap_or_default();

    let mut states = serde_json::Map::new();
    for state in [
        "ready",
        "claimed",
        "in_review",
        "verified",
        "sent_back",
        "dropped",
    ] {
        states.insert(state.into(), json!(0));
    }
    for (_, story) in &tracked {
        if let Some(state) = story["state"].as_str() {
            let count = states.get(state).and_then(Value::as_u64).unwrap_or(0);
            states.insert(state.into(), json!(count + 1));
        }
    }
    // A roadmap read with no checkboxes, such as DiscoSim's table, has no ticks to count, so its
    // progress comes from the ledger's states instead (RAL-81): Verified of the stories the ledger
    // tracks under this prefix. Ticks and Verified mean different things, so it's labelled as the
    // ledger's, and only stands in where there are no boxes at all, or no roadmap (RAL-267).
    let no_boxes = no_roadmap.is_some()
        || (roadmap_stories.is_some() && roadmap["boxes"]["total"].as_u64() == Some(0));
    if no_boxes && !tracked.is_empty() {
        let of = |state: &str| states.get(state).and_then(Value::as_u64).unwrap_or(0);
        let verified = of("verified");
        let total = tracked.len() as u64;
        value["from_ledger"] = json!({
            "kind": "verified", "as_of": ledger["as_of"],
            "verified": verified, "in_review": of("in_review"), "sent_back": of("sent_back"),
            "tracked": total, "percent": verified * 100 / total,
        });
    }
    value["states"] = Value::Object(states);
    value["tracked"] = json!(tracked.len());

    // Open blockers, with the chains the ledger's view worked out.
    let blockers: Vec<&Value> = ledger["blockers"]
        .as_array()
        .map(|b| b.iter().collect())
        .unwrap_or_default();
    let blocked: std::collections::BTreeSet<&str> = blockers
        .iter()
        .filter_map(|blocker| blocker["story"].as_str())
        .collect();
    let ready_unblocked: Vec<&String> = tracked
        .iter()
        .filter(|(id, story)| story["state"] == "ready" && !blocked.contains(id.as_str()))
        .map(|(id, _)| *id)
        .collect();
    value["ready_unblocked"] = json!(ready_unblocked);

    // A blocker holds up a story when the story is the one it blocks, or the one blocked by any
    // blocker whose chain reaches it.
    let mut holds: std::collections::BTreeMap<u64, std::collections::BTreeSet<String>> =
        std::collections::BTreeMap::new();
    for blocker in &blockers {
        let Some(story) = blocker["story"].as_str().filter(|s| s.starts_with(&wanted)) else {
            continue;
        };
        let chain = blocker["chain"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_u64);
        for seq in blocker["seq"].as_u64().into_iter().chain(chain) {
            holds.entry(seq).or_default().insert(story.to_owned());
        }
    }
    let mut held: Vec<(u64, std::collections::BTreeSet<String>)> = holds.into_iter().collect();
    // Most stories first; ties in record order.
    held.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then(a.0.cmp(&b.0)));
    let top: Vec<Value> = held
        .into_iter()
        .take(TOP_BLOCKERS)
        .map(|(seq, stories)| {
            let blocker = blockers.iter().find(|b| b["seq"].as_u64() == Some(seq));
            json!({
                "blocker": seq, "holds_up": stories,
                "team": blocker.map(|b| b["team"].clone()), "note": blocker.map(|b| b["note"].clone()),
            })
        })
        .collect();
    value["top_blockers"] = json!(top);
    if ledger["blockers_truncated"] == json!(true) {
        value["blockers_truncated"] = json!(true);
    }

    // Ticks the ledger hasn't verified: absent from the ledger, or there but not Verified.
    if let Some(stories) = roadmap_stories {
        let unverified: Vec<Value> = stories
            .iter()
            .filter(|story| story["ticked"] == json!(true))
            .filter_map(|story| {
                let id = story["id"].as_str()?;
                let state = ledger["stories"][id]["state"].as_str();
                (state != Some("verified")).then(|| {
                    json!({
                        "id": id, "title": story["title"], "last_changed": story["last_changed"],
                        "ledger_state": state,
                    })
                })
            })
            .collect();
        value["ticks_without_verified"] = json!(unverified);
    }
    value
}

/// The verified figure for a project's stories. It comes only from the ledger, never from ticks.
pub fn verified_for(prefix: &str, ledger: &Value) -> Value {
    let wanted = format!("{prefix}-");
    let stories = ledger["stories"].as_object();
    let matching: Vec<&Value> = stories
        .map(|stories| {
            stories
                .iter()
                .filter(|(id, _)| id.starts_with(&wanted))
                .map(|(_, story)| story)
                .collect()
        })
        .unwrap_or_default();
    if matching.is_empty() {
        return json!({"available": false});
    }
    // Beside Verified, the two states a story passes through on its way there, so the viewer's bar
    // shows each in its own colour and green only ever means Verified (RAL-91).
    let count = |state: &str| {
        matching
            .iter()
            .filter(|story| story["state"] == state)
            .count()
    };
    json!({
        "available": true,
        "verified": count("verified"),
        "in_review": count("in_review"),
        "sent_back": count("sent_back"),
        "tracked": matching.len(),
    })
}

/// The story states in which a team still holds a story: it claimed it and hasn't been verified.
const HELD_STATES: [&str; 3] = ["claimed", "in_review", "sent_back"];

/// Whether a story row counts as held on the board: its state, or a part still in review (RAL-79),
/// which keeps a multi-part story visible while its parts are read.
fn held(story: &Value) -> bool {
    HELD_STATES.contains(&story["state"].as_str().unwrap_or(""))
        || story["parts_in_review"]
            .as_array()
            .is_some_and(|parts| !parts.is_empty())
}

/// Which projects are in the current rally (RAL-69): those with a story held by a team that's on
/// Muster's roster now. A team is on the roster when a session's nickname is the team's name, or a
/// session matches the team's `sessions` in the project list, as `rally wake` matches them; a team's
/// name is never guessed from a session's project. Nothing is hidden from the ledger itself: this
/// only decides what the overview shows. Without a roster or a ledger it can't tell, and says so,
/// and then the viewer shows everything.
pub fn current_rally(projects: &[Project], ledger: &Value, roster: &Value) -> Value {
    let mut value = match ledger["rallies"]["open"].as_object() {
        Some(_) => opened_rally(&ledger["rallies"]["open"], roster),
        None => derived_rally(projects, ledger, roster),
    };
    // Past rallies, newest first, each kept whole and shown as the ledger stood when it closed.
    value["past"] = json!(
        ledger["rallies"]["rallies"]
            .as_array()
            .map(|all| all
                .iter()
                .filter(|rally| rally["closed"].is_object())
                .map(|rally| json!({
                    "name": rally["name"], "projects": rally["projects"],
                    "opened_seq": rally["seq"], "opened_at_ms": rally["at_ms"],
                    "closed_seq": rally["closed"]["seq"], "closed_at_ms": rally["closed"]["at_ms"],
                    "note": rally["closed"]["note"],
                }))
                .collect::<Vec<_>>())
            .unwrap_or_default()
    );
    // An older service is said plainly; any other failure is a warning, since an open rally may
    // be missing from the board (RAL-77).
    if ledger["rallies"]["available"] == json!(false) {
        let reason = ledger["rallies"]["reason"].clone();
        if ledger["rallies"]["older_service"] == json!(true) {
            value["rallies_unavailable"] = reason;
        } else {
            value["rallies_error"] = reason;
        }
    }
    value
}

/// A session that continues another in an open rally (RAL-108, RAL-110): confirmed when the
/// operator or watchman recorded it with `rally rally-session add --succeeds`, otherwise read
/// from the ledger and the roster, and shown as unconfirmed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Succession {
    pub name: String,
    pub succeeds: String,
    pub team: Option<String>,
    pub confirmed: bool,
}

/// Who is in an open rally (RAL-108, RAL-110), by nickname, folded.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Members {
    pub names: BTreeSet<String>,
    pub successions: Vec<Succession>,
    /// Nicknames removed by `rally rally-session remove`, out whatever else would take them in.
    pub removed: BTreeSet<String>,
}

/// Who is in an open rally, by nickname, folded. It's the sessions the operator listed when the
/// rally opened, and nobody else unless specified (RAL-108).
///
/// Specified, by `rally rally-session` (RAL-110): a session added is in, and a session removed is
/// out, whether listed, added or detected. The latest record for a name decides. An add with
/// `--succeeds` confirms that session as a restart of another.
///
/// Detected: a listed or added session restarted under a new nickname continues as its
/// successor, shown unconfirmed, when all of these hold:
/// - the earlier name is no longer on Muster's roster, and has no confirmed successor;
/// - the new name recorded for a team the earlier name recorded for during the rally;
/// - its first record for that team came after the earlier name's last;
/// - it used one of the same pairing credentials (the operator's machine).
///
/// Each name has at most one detected successor, the earliest, and a successor can have its own
/// when it restarts in turn. With no roster to read, nobody is known to have stopped, so nothing
/// is detected.
pub fn rally_members(open: &Value, on_roster: Option<&BTreeSet<String>>) -> Members {
    let fold = |name: &str| name.trim().to_lowercase();
    let listed: Vec<String> = open["teams"]
        .as_array()
        .map(|teams| teams.iter().filter_map(Value::as_str).map(fold).collect())
        .unwrap_or_default();
    let mut members: BTreeSet<String> = listed.iter().cloned().collect();
    let mut removed: BTreeSet<String> = BTreeSet::new();
    let mut confirmed: BTreeMap<String, String> = BTreeMap::new();
    for entry in open["sessions"].as_array().into_iter().flatten() {
        let Some(name) = entry["session"].as_str().map(fold) else {
            continue;
        };
        if entry["remove"] == json!(true) {
            members.remove(&name);
            confirmed.remove(&name);
            removed.insert(name);
        } else {
            removed.remove(&name);
            if let Some(of) = entry["succeeds"].as_str() {
                confirmed.insert(name.clone(), fold(of));
            }
            members.insert(name);
        }
    }
    let mut successions: Vec<Succession> = confirmed
        .iter()
        .map(|(name, of)| Succession {
            name: name.clone(),
            succeeds: of.clone(),
            team: None,
            confirmed: true,
        })
        .collect();
    let (Some(on_roster), Some(recorded)) = (on_roster, open["recorded_as"].as_object()) else {
        return Members {
            names: members,
            successions,
            removed,
        };
    };
    fn span<'a>(team: &'a Value, name: &str) -> Option<(u64, u64, BTreeSet<&'a str>)> {
        let span = &team[name];
        let credentials = span["credentials"]
            .as_array()
            .map(|c| c.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        Some((span["first"].as_u64()?, span["last"].as_u64()?, credentials))
    }
    let mut heads: Vec<String> = members.iter().cloned().collect();
    while let Some(head) = heads.pop() {
        if on_roster.contains(&head) || confirmed.values().any(|of| *of == head) {
            continue;
        }
        let mut best: Option<(u64, String, String)> = None;
        for (team_name, team) in recorded {
            let Some((_, last, credentials)) = span(team, &head) else {
                continue;
            };
            let Some(names) = team.as_object() else {
                continue;
            };
            for name in names.keys() {
                if members.contains(name) || removed.contains(name) {
                    continue;
                }
                let Some((first, _, theirs)) = span(team, name) else {
                    continue;
                };
                if first > last
                    && !credentials.is_disjoint(&theirs)
                    && best
                        .as_ref()
                        .is_none_or(|(b, n, _)| (first, name) < (*b, n))
                {
                    best = Some((first, name.clone(), fold(team_name)));
                }
            }
        }
        if let Some((_, name, team)) = best {
            members.insert(name.clone());
            successions.push(Succession {
                name: name.clone(),
                succeeds: head,
                team: Some(team),
                confirmed: false,
            });
            heads.push(name);
        }
    }
    Members {
        names: members,
        successions,
        removed,
    }
}

/// The nicknames on a roster the viewer shaped, or `None` when it couldn't be read.
fn roster_names(roster: &Value) -> Option<BTreeSet<String>> {
    if roster["available"] != json!(true) {
        return None;
    }
    let sessions = roster["sessions"].as_array()?;
    Some(
        sessions
            .iter()
            .filter_map(|s| s["nickname"].as_str())
            .map(|n| n.trim().to_lowercase())
            .collect(),
    )
}

/// The board of a rally someone opened (RAL-76): its projects and teams as declared, and only what
/// was recorded since it opened. A listed team also takes in the ledger team of each listed
/// session's Muster project, so `rally` comes with the session working on it.
fn opened_rally(open: &Value, roster: &Value) -> Value {
    let fold = |name: &str| name.trim().to_lowercase();
    let listed: Vec<String> = open["teams"]
        .as_array()
        .map(|teams| teams.iter().filter_map(Value::as_str).map(fold).collect())
        .unwrap_or_default();
    let Members {
        names: members,
        successions,
        removed,
    } = rally_members(open, roster_names(roster).as_ref());
    let mut teams: BTreeSet<String> = listed.iter().cloned().collect();
    // A successor's team is the listed session's, so it comes onto the board too.
    teams.extend(successions.iter().filter_map(|s| s.team.clone()));
    if let Some(sessions) = roster["sessions"].as_array() {
        for session in sessions {
            let nickname = session["nickname"].as_str().map(fold);
            if nickname.is_some_and(|n| members.contains(&n))
                && let Some(project) = session["project"].as_str()
            {
                teams.insert(fold(project));
            }
        }
    }
    json!({
        "known": true,
        "kind": "declared",
        "opened": true,
        "name": open["name"],
        "since_seq": open["seq"],
        "opened_at_ms": open["at_ms"],
        "opened_by": open["source"]["declared_name"],
        "prefixes": open["projects"],
        "teams": open["teams"],
        // Listed when it opened, or specified since (RAL-110).
        "teams_listed": !listed.is_empty() || open["sessions"].as_array().is_some_and(|s| !s.is_empty()),
        "active_teams": teams,
        "events": rally_events(open),
        "members": members,
        "removed": removed,
        "successors": successions
            .iter()
            .map(|s| json!({"name": s.name, "succeeds": s.succeeds, "team": s.team,
                            "confirmed": s.confirmed}))
            .collect::<Vec<_>>(),
        "sessions_changed": open["sessions"].as_array().cloned().unwrap_or_default(),
        // Projects added or removed since it opened (RAL-135), each with who and when.
        "projects_changed": open["project_changes"].as_array().cloned().unwrap_or_default(),
        "opened_with": open["opened_with"],
        "rule": "This rally's board: its projects and teams as declared when it opened or since, \
                 and only what was recorded since it opened, or planned for it since the project's \
                 previous rally. Earlier work is kept in the ledger and under past rallies.",
    })
}

/// A rally's events, newest first (RAL-104), each with who declared it.
fn rally_events(rally: &Value) -> Vec<Value> {
    let mut events: Vec<Value> = rally["events"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|event| {
            json!({
                "seq": event["seq"], "at_ms": event["at_ms"], "kind": event["kind"],
                "headline": event["headline"], "severity": event["severity"],
                "backing": event["backing"].as_array().cloned().unwrap_or_default(),
                "by": event["source"]["declared_name"],
            })
        })
        .collect();
    events.reverse();
    events
}

/// What an opened rally's board shows (RAL-76): in its projects, each story recorded since it
/// opened, and each story still held (claimed, in review or sent back) whenever that was, so work
/// in flight when the rally opens stays on it; and each declared team the rally takes in, whatever
/// the age of its last record.
pub fn board(rally: &Value, ledger: &Value) -> Value {
    let since = rally["since_seq"].as_u64().unwrap_or(0);
    let prefixes: Vec<&str> = rally["prefixes"]
        .as_array()
        .map(|list| list.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let stories: Vec<&String> = ledger["stories"]
        .as_object()
        .map(|stories| {
            stories
                .iter()
                .filter(|(id, story)| {
                    let prefix = id.split_once('-').map(|(p, _)| p).unwrap_or("");
                    let held = held(story);
                    prefixes.contains(&prefix)
                        && (held || story["last"].as_u64().is_some_and(|last| last > since))
                })
                .map(|(id, _)| id)
                .collect()
        })
        .unwrap_or_default();
    let active = rally["active_teams"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let teams: Vec<&String> = ledger["teams"]
        .as_object()
        .map(|teams| {
            teams
                .keys()
                .filter(|name| {
                    active
                        .iter()
                        .any(|a| a.as_str() == Some(&name.trim().to_lowercase()))
                })
                .collect()
        })
        .unwrap_or_default();
    json!({"stories": stories, "teams": teams})
}

/// The open rally's board: [`board`], and the ready stories planned for it before it opened
/// (RAL-299), which are those first recorded after their project's previous rally closed, or at any
/// time if it never had one. An older backlog stays off until it's assigned.
fn open_board(rally: &Value, ledger: &Value) -> Value {
    let mut board = board(rally, ledger);
    let listed: BTreeSet<&str> = board["stories"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let past = ledger["rallies"]["rallies"].as_array();
    // The record each project's previous rally closed at: 0 when it never had one.
    let closed_at: BTreeMap<&str, u64> = rally["prefixes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(|prefix| {
            let closed = past
                .into_iter()
                .flatten()
                .filter(|rally| {
                    rally["projects"]
                        .as_array()
                        .is_some_and(|list| list.iter().any(|p| p == prefix))
                })
                .filter_map(|rally| rally["closed"]["seq"].as_u64())
                .max();
            (prefix, closed.unwrap_or(0))
        })
        .collect();
    let stories: Vec<&String> = ledger["stories"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(id, story)| {
            let prefix = id.split_once('-').map_or("", |(p, _)| p);
            listed.contains(id.as_str())
                || story["state"] == "ready"
                    && closed_at.get(prefix).is_some_and(|closed| {
                        story["first"].as_u64().is_some_and(|first| first > *closed)
                    })
        })
        .map(|(id, _)| id)
        .collect();
    let stories = json!(stories);
    board["stories"] = stories;
    board
}

/// With no rally open, RAL-69's reading of what's in play from Muster's roster.
fn derived_rally(projects: &[Project], ledger: &Value, roster: &Value) -> Value {
    if roster["available"] != json!(true) {
        return json!({"known": false, "reason": "The roster couldn't be read, so every project is shown."});
    }
    let Some(stories) = ledger["stories"]
        .as_object()
        .filter(|_| ledger["available"] == json!(true))
    else {
        return json!({"known": false, "reason": "the ledger couldn't be read, so every project is shown."});
    };
    let fold = |name: &str| name.trim().to_lowercase();
    let sessions = roster["sessions"].as_array().cloned().unwrap_or_default();
    let on_roster = |team: &str| {
        let team = fold(team);
        sessions.iter().any(|session| {
            let nickname = session["nickname"].as_str().map(fold);
            let project = session["project"].as_str().map(fold);
            nickname.as_deref() == Some(team.as_str())
                || projects
                    .iter()
                    .filter(|p| p.team.as_deref().map(fold).as_deref() == Some(team.as_str()))
                    .flat_map(|p| p.sessions.iter().map(|name| fold(name)))
                    .any(|name| Some(&name) == nickname.as_ref() || Some(&name) == project.as_ref())
        })
    };
    let mut active: BTreeSet<String> = BTreeSet::new();
    let mut prefixes: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    let teams = ledger["teams"]
        .as_object()
        .into_iter()
        .flat_map(|t| t.keys());
    let holders = stories.values().filter_map(|story| story["team"].as_str());
    for team in teams.map(String::as_str).chain(holders) {
        if on_roster(team) {
            active.insert(fold(team));
        }
    }
    for (id, story) in stories {
        let held = held(story);
        let Some(team) = story["team"].as_str().filter(|_| held) else {
            continue;
        };
        let Some((prefix, _)) = id.split_once('-') else {
            continue;
        };
        if active.contains(&fold(team)) {
            prefixes
                .entry(prefix.to_owned())
                .or_default()
                .push(json!({"story": id, "team": team, "state": story["state"]}));
        }
    }
    json!({
        "known": true,
        "kind": "observed",
        "prefixes": prefixes.keys().collect::<Vec<_>>(),
        "held": prefixes,
        "active_teams": active,
        "rule": "A project is in this rally when a team on the roster now holds one of its stories \
                 (claimed, in review or sent back). Other projects keep their records and pages.",
    })
}

/// Whether the project with `prefix` is in the current rally, by [`current_rally`]'s reading. When
/// that couldn't be told, every project is.
pub fn in_rally(rally: &Value, prefix: &str) -> bool {
    rally["known"] != json!(true)
        || rally["prefixes"]
            .as_array()
            .is_some_and(|list| list.iter().any(|p| p == prefix))
}

/// The projects the ledger knows and the list doesn't (RAL-280): the open rally's, and any with a
/// story recorded, in order. Without this a project nobody has listed would show nowhere.
fn unlisted_prefixes(listed: &[Project], rally: &Value, ledger: &Value) -> Vec<String> {
    let named = rally["prefixes"].as_array().into_iter().flatten();
    let recorded = ledger["stories"].as_object().into_iter().flatten();
    named
        .filter_map(Value::as_str)
        .chain(recorded.filter_map(|(id, _)| Some(id.rsplit_once('-')?.0)))
        .filter(|prefix| !prefix.is_empty() && listed.iter().all(|p| p.prefix != *prefix))
        .map(str::to_owned)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// Where the viewer reads the ledger.
pub type LedgerReader = Box<dyn Fn() -> Result<Value, String> + Send>;

/// A cheap mark that moves when the ledger changes (RAL-234): the viewer reads the ledger again
/// when it moves, rather than waiting for its next poll.
pub type MarkReader = Box<dyn Fn() -> Result<String, String> + Send>;

/// How the viewer ticks an item in the operator's inbox off (RAL-146): the item's record number in,
/// the service's answer out. Present only when the viewer has a pairing that can write.
pub type Ticker = Box<dyn Fn(u64) -> Result<Value, String> + Send + Sync>;

/// Where a tick is posted (RAL-146), the viewer's one write.
pub const TICK_PATH: &str = "/api/tick";

/// The header a tick carries its token in (RAL-146).
const TICK_HEADER: &str = "x-rally-tick";

/// Where an answer is posted (RAL-284), the viewer's other write.
pub const ANSWER_PATH: &str = "/api/answer";

/// The most an answer's body may be: its characters, each escaped as JSON can, and the rest.
const ANSWER_BODY_LIMIT: usize = 32 * 1024;

/// The most a tick's body may be: `{"item": <record number>}`.
const TICK_BODY_LIMIT: usize = 256;

/// How the viewer reaches the ledger now: its read, and its one write, ticking an item in the
/// operator's inbox off, when it has a pairing that can (RAL-146).
pub struct LedgerAccess {
    pub read: LedgerReader,
    pub tick: Option<Ticker>,
    /// Whether ticking needs this viewer's own pairing to be the dashboard's (RAL-284), as there's
    /// no other that can write.
    pub tick_as_viewer: bool,
    /// The person's answers (RAL-284), when the viewer reads through the service.
    pub answers: Option<Arc<Answers>>,
    /// Looked at every few seconds, when given, so a change shows within seconds (RAL-234).
    pub mark: Option<MarkReader>,
    /// Reads one story whole, for its own page (RAL-312).
    pub story: StoryReader,
}

/// Where the viewer reads one story with a page of its history: the newest entries, or those before
/// a record. `None` when the ledger has no such story.
pub type StoryReader =
    Arc<dyn Fn(&str, Option<u64>) -> Result<Option<Value>, String> + Send + Sync>;

/// Where the viewer reads the ledger as it stood at a past record, with the corrections made to
/// it since (RAL-28).
pub type PastReader = Box<dyn Fn(u64) -> Result<Value, String> + Send>;

#[derive(Default)]
struct Snapshot {
    /// Each project's latest roadmap reading, kept after a failed read so that its age shows.
    roadmaps: Vec<Value>,
    /// The watchman's day writeup for the whole swarm/flock/fleet etc of agents, from Rally's own repository (RAL-43).
    muster_summary: Option<Value>,
    ledger: Option<Value>,
    roster: Option<Value>,
    backup: Option<Value>,
    /// What the launcher says is running here (RAL-282), or `None` without `--home`.
    local: Option<Value>,
    /// Counts the ledger's reads, so the page can ask cheaply whether to fetch the status again
    /// (RAL-234).
    generation: u64,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as u64)
}

/// Runs a command, giving up after `limit`, so that a hung program can't freeze the page's data.
/// Returns its standard output if it succeeded.
/// The most output a command may give: a roadmap or the roster, with plenty of room.
const MAX_COMMAND_OUTPUT: u64 = 8 * 1024 * 1024;

pub(crate) fn run_with_timeout(mut command: Command, limit: Duration) -> Result<Vec<u8>, String> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("can't run it: {e}"))?;
    let mut stdout = child.stdout.take().ok_or("no output")?;
    // Read on another thread, so that a full pipe can't block the child while we wait for it.
    let (sender, output) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        // One byte past the limit says it was exceeded; the rest is never read, and the child
        // is killed below if that leaves it blocked.
        let read = (&mut stdout)
            .take(MAX_COMMAND_OUTPUT + 1)
            .read_to_end(&mut bytes);
        let _ = sender.send(read.map(|_| bytes));
    });
    let started = Instant::now();
    // Output the reader finished with before the child was seen to exit.
    let mut early: Option<std::io::Result<Vec<u8>>> = None;
    let collect = |early: &mut Option<std::io::Result<Vec<u8>>>, wait: Duration| {
        let read = match early.take() {
            Some(read) => read,
            None => output
                .recv_timeout(wait)
                .map_err(|_| "its output didn't finish".to_owned())?,
        };
        read.map_err(|e| e.to_string()).and_then(too_much)
    };
    loop {
        match child.try_wait().map_err(|e| e.to_string())? {
            Some(status) if status.success() => {
                // Something it left running could hold its output open, so this needs a limit too.
                let left = limit.saturating_sub(started.elapsed());
                return collect(&mut early, left.max(Duration::from_millis(100)));
            }
            Some(_) => {
                // Stopping at the limit ends a command still writing with a broken pipe, which it
                // reports as a failure; say what really happened.
                collect(&mut early, Duration::from_millis(100))?;
                return Err("it reported a failure".to_owned());
            }
            None if started.elapsed() >= limit => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("it didn't finish within {}s", limit.as_secs()));
            }
            None => {
                if early.is_none()
                    && let Ok(read) = output.try_recv()
                {
                    early = Some(read);
                }
                // Past the limit the reader stops, and a child still writing would block on a
                // full pipe until its time ran out, so end it now.
                if early.as_ref().is_some_and(|read| {
                    read.as_ref()
                        .is_ok_and(|bytes| bytes.len() as u64 > MAX_COMMAND_OUTPUT)
                }) {
                    let _ = child.kill();
                    let _ = child.wait();
                    return collect(&mut early, Duration::ZERO);
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
}

/// Refuses output over [`MAX_COMMAND_OUTPUT`].
fn too_much(bytes: Vec<u8>) -> Result<Vec<u8>, String> {
    if bytes.len() as u64 > MAX_COMMAND_OUTPUT {
        Err(format!(
            "it printed too much, over {} MiB",
            MAX_COMMAND_OUTPUT / 1024 / 1024
        ))
    } else {
        Ok(bytes)
    }
}

pub(crate) fn run_gh(args: &[&str]) -> Result<String, String> {
    let mut command = Command::new("gh");
    command.args(args);
    let output = run_with_timeout(command, COMMAND_LIMIT).map_err(|e| format!("gh: {e}"))?;
    String::from_utf8(output).map_err(|_| "gh returned something unreadable".to_owned())
}

/// The merged pull request that contains `commit` in `repo`, as its head at merge time and its
/// merge or squash commit (RAL-8, RAL-67, for RAL-31's comparison), read-only through `gh`. `None`
/// when no merged pull request contains it. `repo` must already be checked as `owner/repo`
/// (`evidence::parse`); `commit` must be hex.
pub fn pr_head(repo: &str, commit: &str) -> Result<Option<(String, String)>, String> {
    if commit.is_empty() || !commit.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("the merged commit isn't a hash".into());
    }
    let out = run_gh(&[
        "api",
        &format!("repos/{repo}/commits/{commit}/pulls"),
        "--jq",
        "[.[] | select(.merged_at != null)][0] | select(. != null) | .head.sha + \" \" + .merge_commit_sha",
    ])?;
    let line = out.trim();
    if line.is_empty() {
        return Ok(None);
    }
    let hex = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_hexdigit());
    match line.split_once(' ') {
        Some((head, merge)) if hex(head) && hex(merge) => {
            Ok(Some((head.to_owned(), merge.to_owned())))
        }
        _ => Err("gh returned something that isn't two commits".into()),
    }
}

/// GitHub's compare of `base`…`head` in `repo` (RAL-167), read-only through `gh api`: its status,
/// how far `head` is ahead, and each commit between with its sha, message and committer date. Both
/// must be commits or branch names `gh` can pass on.
pub fn compare(repo: &str, base: &str, head: &str) -> Result<Value, String> {
    let ok = |s: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'/' | b'.'))
    };
    if !ok(base) || !ok(head) {
        return Err("a compare names commits or branches only".into());
    }
    let out = run_gh(&[
        "api",
        &format!("repos/{repo}/compare/{base}...{head}"),
        "--jq",
        "{status, ahead_by, commits: [.commits[] | {sha, message: .commit.message, \
         date: .commit.committer.date, parents: [.parents[].sha]}]}",
    ])?;
    serde_json::from_str(out.trim()).map_err(|_| "gh returned a compare that can't be read".into())
}

/// The files GitHub's compare of `base...head` changes, each `{filename, patch}`, for `rally
/// rebased` (RAL-170), and `truncated` when the compare can't be whole: more than the 250 commits it
/// lists, or the 300 files it shows. Read-only through `gh api`.
pub fn compare_files(repo: &str, base: &str, head: &str) -> Result<Value, String> {
    let ok = |s: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'/' | b'.'))
    };
    if !ok(base) || !ok(head) {
        return Err("a compare names commits or branches only".into());
    }
    let out = run_gh(&[
        "api",
        &format!("repos/{repo}/compare/{base}...{head}"),
        "--jq",
        "{truncated: ((.total_commits > (.commits | length)) or ((.files | length) >= 300)), \
         files: [.files[] | {filename, patch, status, previous_filename}]}",
    ])?;
    serde_json::from_str(out.trim()).map_err(|_| "gh returned a compare that can't be read".into())
}

/// The files one commit changes, each `{filename, patch}` (RAL-195): for a merge, against its
/// first parent, so a pull request's merge lists what the pull request changed. Only `src/lib.rs`
/// keeps its patch, which is the one `builds` reads. Read-only through `gh api`.
pub fn commit_files(repo: &str, commit: &str) -> Result<Value, String> {
    if commit.is_empty() || !commit.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("the commit isn't a hash".into());
    }
    let out = run_gh(&[
        "api",
        &format!("repos/{repo}/commits/{commit}"),
        "--jq",
        "[.files[] | {filename, patch: (if .filename == \"src/lib.rs\" then .patch else null end)}]",
    ])?;
    serde_json::from_str(out.trim()).map_err(|_| "gh returned files that can't be read".into())
}

/// The tip of `branch` in `repo` (RAL-167), read-only through `gh api`.
pub fn branch_tip(repo: &str, branch: &str) -> Result<String, String> {
    let out = run_gh(&[
        "api",
        &format!("repos/{repo}/commits/{branch}"),
        "--jq",
        ".sha",
    ])?;
    let sha = out.trim().to_owned();
    if crate::ledger::is_full_commit(&sha) {
        Ok(sha)
    } else {
        Err("gh returned something that isn't a commit".into())
    }
}

/// The CI on `commit` in `repo` (RAL-102), read-only through `gh run list`, for the digest to say
/// when a merge left the base red. `repo` must already be checked as `owner/repo`; `commit` must
/// be hex.
pub fn ci_state(repo: &str, commit: &str) -> Result<crate::digest::Ci, String> {
    if commit.is_empty() || !commit.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("the commit isn't a hash".into());
    }
    let out = run_gh(&[
        "run",
        "list",
        "--repo",
        repo,
        "--commit",
        commit,
        "--limit",
        "20",
        "--json",
        "status,conclusion,url,workflowName,event",
    ])?;
    let runs: Value =
        serde_json::from_str(out.trim()).map_err(|_| "gh returned runs that can't be read")?;
    Ok(crate::digest::ci_from_runs(&runs))
}

/// The checks on `commit` in `repo` (RAL-185): its check runs and its commit statuses, read-only
/// through `gh api`. `repo` must already be checked as `owner/repo`; `commit` must be hex.
pub fn commit_checks(repo: &str, commit: &str) -> Result<Vec<crate::wait_green::Check>, String> {
    if commit.is_empty() || !commit.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("the commit isn't a hash".into());
    }
    let read = |path: String| -> Result<Value, String> {
        let out = run_gh(&["api", &path])?;
        serde_json::from_str(out.trim())
            .map_err(|_| format!("gh returned something unreadable for {path}"))
    };
    let runs = read(format!(
        "repos/{repo}/commits/{commit}/check-runs?per_page=100"
    ))?;
    let status = read(format!("repos/{repo}/commits/{commit}/status?per_page=100"))?;
    Ok(crate::wait_green::checks(&runs, &status))
}

/// `commit`'s first parent in `repo` (RAL-185), read-only through `gh api`; `None` for a root.
pub fn first_parent(repo: &str, commit: &str) -> Result<Option<String>, String> {
    let out = run_gh(&[
        "api",
        &format!("repos/{repo}/commits/{commit}"),
        "--jq",
        ".parents[0].sha // empty",
    ])?;
    let sha = out.trim();
    if sha.is_empty() {
        return Ok(None);
    }
    if crate::ledger::is_full_commit(sha) {
        Ok(Some(sha.to_owned()))
    } else {
        Err("gh returned a parent that isn't a commit".into())
    }
}

/// Whether a pull request is open (RAL-238): `None` if it is, else its state (`MERGED` or
/// `CLOSED`), read-only through `gh pr view`.
pub fn pr_closed_state(repo: &str, pr: u64) -> Result<Option<String>, String> {
    let out = run_gh(&[
        "pr",
        "view",
        &pr.to_string(),
        "--repo",
        repo,
        "--json",
        "state",
    ])?;
    let value: Value = serde_json::from_str(out.trim())
        .map_err(|_| "gh returned a pull request that can't be read")?;
    // No state said: treat it as open, as before RAL-238, rather than refuse to wait.
    match value["state"].as_str() {
        None | Some("OPEN") => Ok(None),
        Some(state) => Ok(Some(state.to_owned())),
    }
}

/// A pull request's head and, if it's no longer open, its state, lowercased (RAL-240): what a
/// wait reads each poll, in one `gh pr view`.
pub fn pr_now(repo: &str, pr: u64) -> Result<crate::wait_green::PrNow, String> {
    let out = run_gh(&[
        "pr",
        "view",
        &pr.to_string(),
        "--repo",
        repo,
        "--json",
        "headRefOid,state",
    ])?;
    let value: Value = serde_json::from_str(out.trim())
        .map_err(|_| "gh returned a pull request that can't be read")?;
    let head = value["headRefOid"].as_str().unwrap_or_default();
    if !crate::ledger::is_full_commit(head) {
        return Err(format!("gh gave no head for pull request {pr}"));
    }
    let closed = match value["state"].as_str() {
        None | Some("OPEN") => None,
        Some(state) => Some(state.to_lowercase()),
    };
    Ok(crate::wait_green::PrNow {
        head: head.to_owned(),
        closed,
    })
}

/// A pull request's head commit and base branch (RAL-185), read-only through `gh pr view`.
pub fn pr_head_and_base(repo: &str, pr: u64) -> Result<(String, String), String> {
    let out = run_gh(&[
        "pr",
        "view",
        &pr.to_string(),
        "--repo",
        repo,
        "--json",
        "headRefOid,baseRefName",
    ])?;
    let value: Value = serde_json::from_str(out.trim())
        .map_err(|_| "gh returned a pull request that can't be read")?;
    let head = value["headRefOid"].as_str().unwrap_or_default();
    let base = value["baseRefName"].as_str().unwrap_or_default();
    if !crate::ledger::is_full_commit(head) || base.is_empty() {
        return Err(format!("gh gave no head or base for pull request {pr}"));
    }
    Ok((head.to_owned(), base.to_owned()))
}

/// The open pull requests in `repo` (RAL-105), read-only through `gh pr list`. `repo` must already
/// be checked as `owner/repo`.
pub fn open_prs(repo: &str) -> Result<Vec<crate::digest::OpenPr>, String> {
    let out = run_gh(&[
        "pr",
        "list",
        "--repo",
        repo,
        "--state",
        "open",
        "--limit",
        "100",
        "--json",
        "number,headRefOid,baseRefName,url",
    ])?;
    let prs: Value = serde_json::from_str(out.trim())
        .map_err(|_| "gh returned pull requests that can't be read")?;
    Ok(prs
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|pr| {
            Some(crate::digest::OpenPr {
                number: pr["number"].as_u64()?,
                head: pr["headRefOid"].as_str()?.to_owned(),
                base: pr["baseRefName"].as_str()?.to_owned(),
                url: pr["url"].as_str().unwrap_or("").to_owned(),
            })
        })
        .collect())
}

/// How many commits of branch `base` commit `head` lacks in `repo` (RAL-105), read-only through
/// GitHub's compare API. `head` must be hex, and `base` a plain branch name.
pub fn behind_by(repo: &str, base: &str, head: &str) -> Result<u64, String> {
    if head.is_empty() || !head.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("the head isn't a hash".into());
    }
    let plain = |b: u8| b.is_ascii_alphanumeric() || b"._/-".contains(&b);
    if base.is_empty() || base.starts_with('-') || !base.bytes().all(plain) {
        return Err("the base isn't a plain branch name".into());
    }
    let out = run_gh(&[
        "api",
        &format!("repos/{repo}/compare/{base}...{head}"),
        "--jq",
        ".behind_by",
    ])?;
    out.trim()
        .parse()
        .map_err(|_| "gh returned a count that can't be read".into())
}

/// A project's roadmap from GitHub, as `(commit, text)`: the file, then its story files
/// (RAL-251, [`crate::roadmap_d`]), read at the same commit. A repository without the file is an
/// error here that says so; [`find_roadmap`] tells the two apart.
pub fn read_roadmap(project: &Project) -> Result<(String, String), String> {
    match find_roadmap(project)? {
        (commit, Some(text)) => Ok((commit, text)),
        (commit, None) => Err(no_roadmap_at(project, &commit)),
    }
}

/// What's said of a project whose repository has no roadmap file at `commit` (RAL-267).
fn no_roadmap_at(project: &Project, commit: &str) -> String {
    let short = commit.get(..7).unwrap_or(commit);
    format!("{} has no {} at {short}", project.repo, project.path)
}

/// Whether a file is in a repository at a commit, in one GraphQL request: `there`, `missing` only
/// when the commit itself was found, and otherwise `unknown`.
const FIND_FILE: &str = "query($owner:String!,$name:String!,$commit:String!,$file:String!)\
{repository(owner:$owner,name:$name){commit:object(expression:$commit){oid} \
file:object(expression:$file){oid}}}";

/// Whether GitHub says `path` isn't in `repo` at `commit`. A question it couldn't answer is no.
fn file_is_missing(repo: &str, commit: &str, path: &str) -> bool {
    let Some((owner, name)) = repo.split_once('/') else {
        return false;
    };
    run_gh(&[
        "api",
        "graphql",
        "-f",
        &format!("owner={owner}"),
        "-f",
        &format!("name={name}"),
        "-f",
        &format!("commit={commit}"),
        "-f",
        &format!("file={commit}:{path}"),
        "-f",
        &format!("query={FIND_FILE}"),
        "--jq",
        ".data.repository | if .commit == null then \"unknown\" elif .file == null then \"missing\" \
         else \"there\" end",
    ])
    .is_ok_and(|answer| answer.trim() == "missing")
}

/// A project's roadmap as [`read_roadmap`] reads it, or no text when the repository was read and
/// has no such file (RAL-267). Any other failure is an error.
fn find_roadmap(project: &Project) -> Result<(String, Option<String>), String> {
    let commit = run_gh(&[
        "api",
        &format!("repos/{}/commits/HEAD", project.repo),
        "--jq",
        ".sha",
    ])?;
    let commit = commit.trim().to_owned();
    let contents = format!(
        "repos/{}/contents/{}?ref={commit}",
        project.repo, project.path
    );
    let text = match run_gh(&["api", &contents, "-H", "Accept: application/vnd.github.raw"]) {
        Ok(text) => text,
        Err(_) if file_is_missing(&project.repo, &commit, &project.path) => {
            return Ok((commit, None));
        }
        Err(error) => return Err(error),
    };
    let stories = read_story_files(
        &project.repo,
        &commit,
        &crate::roadmap_d::dir_of(&project.path),
    )?;
    let text = crate::roadmap_d::assemble(&text, stories);
    Ok((commit, Some(text)))
}

/// The files of a folder with their text, through GraphQL in one request; a missing folder is
/// none (RAL-251).
const READ_FOLDER: &str = "query($owner:String!,$name:String!,$expr:String!){repository(owner:$owner,name:$name)\
{object(expression:$expr){... on Tree{entries{name object{... on Blob{text}}}}}}}";

/// The story files of a roadmap's folder at `commit`, as `(name, text)`, or none when there's no
/// folder.
fn read_story_files(repo: &str, commit: &str, dir: &str) -> Result<Vec<(String, String)>, String> {
    let (owner, name) = repo
        .split_once('/')
        .ok_or("the repository isn't owner/name")?;
    let out = run_gh(&[
        "api",
        "graphql",
        "-F",
        &format!("owner={owner}"),
        "-F",
        &format!("name={name}"),
        "-F",
        &format!("expr={commit}:{dir}"),
        "-f",
        &format!("query={READ_FOLDER}"),
    ])?;
    story_files_from(&out)
}

/// The `(name, text)` of each story file in [`READ_FOLDER`]'s answer.
fn story_files_from(answer: &str) -> Result<Vec<(String, String)>, String> {
    let value: Value = serde_json::from_str(answer)
        .map_err(|_| "gh returned something unreadable for the roadmap's folder".to_owned())?;
    let entries = value["data"]["repository"]["object"]["entries"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    Ok(entries
        .iter()
        .filter_map(|entry| {
            let name = entry["name"].as_str()?;
            crate::roadmap_d::id_of_file(name)?;
            Some((
                name.to_owned(),
                entry["object"]["text"].as_str()?.to_owned(),
            ))
        })
        .collect())
}

/// Lists a folder at `commit` through GraphQL, which answers a missing folder with nothing rather than
/// an error, so "no summaries yet" isn't mistaken for a failed read.
const LIST_FOLDER: &str = "query($owner:String!,$name:String!,$expr:String!){repository(owner:$owner,name:$name)\
{object(expression:$expr){... on Tree{entries{name}}}}}";

/// The newest `<folder>/YYYY-MM-DD.md` in a repository at `commit`, as text with its file and
/// commit, or `{"missing": true}` when there's none. Read with the same caps as a roadmap.
fn read_summary(repo: &str, commit: &str, folder: &str) -> Result<Value, String> {
    let (owner, name) = repo
        .split_once('/')
        .ok_or("the repository isn't owner/name")?;
    let names = run_gh(&[
        "api",
        "graphql",
        "-F",
        &format!("owner={owner}"),
        "-F",
        &format!("name={name}"),
        "-F",
        &format!("expr={commit}:{folder}"),
        "-f",
        &format!("query={LIST_FOLDER}"),
        "--jq",
        ".data.repository.object.entries[]?.name",
    ])?;
    let names: Vec<String> = names.lines().map(str::to_owned).collect();
    let Some(name) = latest_summary(&names) else {
        return Ok(json!({"missing": true, "folder": folder, "read_at_ms": now_ms()}));
    };
    let file = format!("{folder}/{name}");
    let contents = format!("repos/{repo}/contents/{file}?ref={commit}");
    let text = run_gh(&["api", &contents, "-H", "Accept: application/vnd.github.raw"])?;
    Ok(json!({"file": file, "commit": commit, "text": text, "read_at_ms": now_ms()}))
}

/// When `file` was last written, as of `commit` (RAL-104): its latest commit's committer time, in
/// milliseconds, read through `gh`.
fn written_at(repo: &str, commit: &str, file: &str) -> Result<i64, String> {
    if commit.is_empty() || !commit.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("the commit isn't a hash".into());
    }
    let out = run_gh(&[
        "api",
        &format!(
            "repos/{repo}/commits?path={}&sha={commit}&per_page=1",
            query_value(file)
        ),
        "--jq",
        ".[0].commit.committer.date | fromdateiso8601 * 1000",
    ])?;
    out.trim()
        .parse::<f64>()
        .ok()
        .filter(|ms| ms.is_finite() && *ms > 0.0)
        .map(|ms| ms as i64)
        .ok_or_else(|| "GitHub gave no time for its last commit".to_owned())
}

/// `text` as a URL query value (RAL-109): RFC 3986's unreserved characters and `/` as they are,
/// and every other byte percent-encoded, so a file name can't end the value or add a parameter.
fn query_value(text: &str) -> String {
    text.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => {
                char::from(b).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// Adds to a writeup read when it was written (RAL-104), or why that couldn't be read, so whether
/// it belongs to the open rally is decided, never guessed from its file's date.
fn with_written_at(mut summary: Value, written: impl FnOnce(&str) -> Result<i64, String>) -> Value {
    let Some(file) = summary["file"].as_str().map(str::to_owned) else {
        return summary;
    };
    match written(&file) {
        Ok(ms) => summary["written_at_ms"] = json!(ms),
        Err(error) => summary["written_at_error"] = json!(error),
    }
    summary
}

/// Whether the watchman's writeup belongs to `rally`, the open one (RAL-104): only if it was
/// written after the rally opened, not merely dated the same day. `None` with no open rally.
pub fn writeup_for_rally(summary: &Value, rally: &Value) -> Option<&'static str> {
    if rally["opened"] != json!(true) {
        return None;
    }
    if summary["text"].is_null() {
        return Some("none");
    }
    let opened = rally["opened_at_ms"].as_i64()?;
    Some(match summary["written_at_ms"].as_i64() {
        Some(written) if written >= opened => "this_rally",
        Some(_) => "before_it_opened",
        None => "time_unknown",
    })
}

/// Blame of a file at `commit`, the commit the roadmap was read at, so its lines match.
const BLAME: &str = "query($owner:String!,$name:String!,$expr:String!,$path:String!){repository(owner:$owner,name:$name)\
{object(expression:$expr){... on Commit{blame(path:$path){ranges{startingLine endingLine commit{committedDate}}}}}}}";

/// A roadmap's blame at `commit`, shaped by `shape_blame`: one call per project (RAL-44).
fn read_blame(repo: &str, commit: &str, path: &str) -> Result<Value, String> {
    let (owner, name) = repo
        .split_once('/')
        .ok_or("the repository isn't owner/name")?;
    let output = run_gh(&[
        "api",
        "graphql",
        "-F",
        &format!("owner={owner}"),
        "-F",
        &format!("name={name}"),
        "-F",
        &format!("expr={commit}"),
        "-F",
        &format!("path={path}"),
        "-f",
        &format!("query={BLAME}"),
        "--jq",
        ".data.repository.object.blame.ranges",
    ])?;
    let value: Value =
        serde_json::from_str(&output).map_err(|_| "gh returned something unreadable".to_owned())?;
    let ranges: Vec<Value> = shape_blame(&value)
        .into_iter()
        .map(|(first, last, date)| json!([first, last, date]))
        .collect();
    Ok(json!({"commit": commit, "ranges": ranges, "read_at_ms": now_ms()}))
}

/// A blame value's ranges, back in `shape_blame`'s form.
fn blame_ranges(blame: &Value) -> Vec<(u64, u64, String)> {
    blame["ranges"]
        .as_array()
        .map(|ranges| {
            ranges
                .iter()
                .filter_map(|range| {
                    Some((
                        range[0].as_u64()?,
                        range[1].as_u64()?,
                        range[2].as_str()?.to_owned(),
                    ))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// A project's last 20 merged PRs, shaped by `shape_merged`.
fn read_merged(repo: &str) -> Result<Value, String> {
    let output = run_gh(&[
        "pr",
        "list",
        "-R",
        repo,
        "--state",
        "merged",
        "--limit",
        "20",
        "--json",
        "number,title,mergedAt",
    ])?;
    let value: Value =
        serde_json::from_str(&output).map_err(|_| "gh returned something unreadable".to_owned())?;
    Ok(json!({"prs": shape_merged(&value), "read_at_ms": now_ms()}))
}

/// The watchman's writeup, from the first listed project with `watchman_notes`, so the viewer makes
/// no GitHub call that isn't for a listed project. It's never that project's own day notes. With
/// no such project there's nothing to show, and `unset` says so (RAL-280).
fn muster_summary(projects: &[Project], roadmaps: &[Value]) -> Value {
    let Some(index) = projects
        .iter()
        .position(|project| project.watchman_notes.is_some())
    else {
        return json!({"unset": true, "reason": "no listed project has `watchman_notes`."});
    };
    roadmaps
        .get(index)
        .and_then(|row| row.get("watchman_summary"))
        .cloned()
        .unwrap_or_else(|| json!({"reason": "The watchman's writeup hasn't been read yet."}))
}

/// Whether a project's last reading holds a roadmap.
fn was_read(previous: Option<&Value>) -> bool {
    previous.is_some_and(|row| row["stories"].is_array())
}

/// The reading of a roadmap that was read before and isn't there now (RAL-267). It may have been
/// moved or deleted by mistake, so the last reading is kept with a warning, as after any failed
/// read; a roadmap never read is only absent.
fn gone(previous: &Value, reason: String) -> Value {
    let mut kept = previous.clone();
    kept["error"] = json!(reason);
    kept
}

/// Reads every project's roadmap, day summary and merged PRs one after another, each `gh` call with its
/// own 20-second limit. With a handful of projects that fits the five-minute cadence easily; if gh
/// is slow for many projects at once, one refresh can run longer than that, and the page shows the age.
fn refresh_roadmaps(projects: &[Project], previous: &[Value]) -> Vec<Value> {
    projects
        .iter()
        .enumerate()
        .map(|(index, project)| match find_roadmap(project) {
            Ok((commit, None)) if was_read(previous.get(index)) => {
                gone(&previous[index], no_roadmap_at(project, &commit))
            }
            Ok((commit, text)) => {
                let kept = |field: &str, error: String| {
                    let mut value = previous
                        .get(index)
                        .and_then(|row| row.get(field))
                        .cloned()
                        .unwrap_or_else(|| json!({}));
                    value["error"] = json!(error);
                    value
                };
                let summary = project.day_notes.as_ref().map(|folder| {
                    read_summary(&project.repo, &commit, folder)
                        .unwrap_or_else(|error| kept("summary", error))
                });
                let watchman_summary = project.watchman_notes.as_ref().map(|folder| {
                    match read_summary(&project.repo, &commit, folder) {
                        Ok(summary) => with_written_at(summary, |file| {
                            written_at(&project.repo, &commit, file)
                        }),
                        Err(error) => kept("watchman_summary", error),
                    }
                });
                let merged =
                    read_merged(&project.repo).unwrap_or_else(|error| kept("merged", error));
                let mut row = json!({
                    "merged": merged,
                    "commit": commit,
                    "read_at_ms": now_ms(),
                });
                if let Some(text) = text {
                    let (boxes, sections) = parse_roadmap(&text);
                    let blame = read_blame(&project.repo, &commit, &project.path)
                        .unwrap_or_else(|error| kept("blame", error));
                    let mut stories = parse_stories(&text, &project.prefix);
                    // A kept blame from another commit would date the wrong lines.
                    if blame["commit"].as_str() == Some(commit.as_str()) {
                        date_stories(&mut stories, &blame_ranges(&blame));
                    }
                    row["boxes"] = json!(boxes);
                    row["sections"] = json!(sections);
                    row["stories"] = json!(stories);
                    row["blame"] = blame;
                } else {
                    row["no_roadmap"] = json!(no_roadmap_at(project, &commit));
                }
                if let Some(summary) = summary {
                    row["summary"] = summary;
                }
                if let Some(watchman_summary) = watchman_summary {
                    row["watchman_summary"] = watchman_summary;
                }
                row
            }
            Err(error) => {
                let mut kept = previous.get(index).cloned().unwrap_or_else(|| json!({}));
                kept["error"] = json!(error);
                kept
            }
        })
        .collect()
}

/// What the roster is read from by default: Marshal's daemon, read by Rally itself (RAL-199).
pub const DEFAULT_ROSTER_FROM: [&str; 1] = crate::shims::DEFAULT;

/// How often a roster command that failed is asked again (RAL-117, RAL-126). Between those it isn't
/// asked, since a failing one can take its whole limit; one that answers is asked every refresh.
pub const ROSTER_RETRY_EARLIER: Duration = Duration::from_secs(5 * 60);

/// When each roster command that failed last failed (RAL-126).
#[derive(Clone, Debug, Default)]
pub struct RosterMemory {
    /// By command, in milliseconds.
    pub failed_at_ms: BTreeMap<String, u64>,
}

/// Reads the roster with every one of `from`, each run as `<command> roster`, and shows their union
/// (RAL-126): while sessions move from Muster's daemon to Marshal's, both have some. Each row keeps
/// its source's own labels and names the source; a session on both is shown once. The result says
/// which commands were read, and why any weren't. A command that failed is asked again only every
/// [`ROSTER_RETRY_EARLIER`], unless none of the others answers.
fn read_roster(from: &[String], memory: &mut RosterMemory) -> Value {
    read_roster_with(from, memory, now_ms(), ROSTER_RETRY_EARLIER, |command| {
        // Marshal's daemon is read in this process, not through a command (RAL-199).
        if command == crate::marshal::SOURCE {
            return crate::marshal::roster().map(|roster| roster.to_string().into_bytes());
        }
        let mut run = Command::new(command);
        run.arg("roster");
        run_with_timeout(run, COMMAND_LIMIT)
    })
}

/// [`read_roster`] with the time, the retry interval and the command runner given, so a test can
/// stand in for the clock and the shims.
pub fn read_roster_with(
    from: &[String],
    memory: &mut RosterMemory,
    now_ms: u64,
    retry: Duration,
    mut run: impl FnMut(&str) -> Result<Vec<u8>, String>,
) -> Value {
    let retry_ms = retry.as_millis() as u64;
    let resting = |command: &String, memory: &RosterMemory| {
        memory
            .failed_at_ms
            .get(command)
            .is_some_and(|at| now_ms.saturating_sub(*at) < retry_ms)
    };
    let mut ask = |command: &String, memory: &mut RosterMemory| -> Result<Value, String> {
        let result = match run(command) {
            Err(error) => Err(format!("couldn't be read ({error})")),
            Ok(output) => match serde_json::from_slice::<Value>(&output) {
                Err(_) => Err("couldn't be read: it wasn't JSON".to_owned()),
                Ok(value) if shape_roster(&value, now_ms)["available"] == json!(true) => Ok(value),
                Ok(_) => Err("has an unknown format".to_owned()),
            },
        };
        match &result {
            Ok(_) => memory.failed_at_ms.remove(command),
            Err(_) => memory.failed_at_ms.insert(command.clone(), now_ms),
        };
        result
    };
    let mut rosters = Vec::new();
    let mut passed_over = Vec::new();
    let mut rested = Vec::new();
    for command in from {
        if resting(command, memory) {
            rested.push(command);
            continue;
        }
        match ask(command, memory) {
            Ok(value) => rosters.push((command.clone(), value)),
            Err(reason) => passed_over.push(json!({"command": command, "reason": reason})),
        }
    }
    // With nothing else answering, the resting ones are asked after all.
    let minutes = retry.as_secs().div_ceil(60);
    for command in rested {
        if rosters.is_empty() {
            match ask(command, memory) {
                Ok(value) => rosters.push((command.clone(), value)),
                Err(reason) => passed_over.push(json!({"command": command, "reason": reason})),
            }
        } else {
            passed_over.push(json!({"command": command, "reason": format!(
                "wasn't asked: it failed lately, and is asked again every {minutes} minutes"
            )}));
        }
    }
    if rosters.is_empty() {
        let tried: Vec<String> = passed_over
            .iter()
            .map(|p| {
                format!(
                    "{}'s roster {}",
                    p["command"].as_str().unwrap_or(""),
                    p["reason"].as_str().unwrap_or("")
                )
            })
            .collect();
        return json!({
            "available": false,
            "reason": if tried.is_empty() {
                "no roster command is set.".to_owned()
            } else {
                format!("{}.", tried.join("; "))
            },
            "passed_over": passed_over,
        });
    }
    let sources: Vec<&String> = rosters.iter().map(|(command, _)| command).collect();
    let mut shaped = shape_roster(&json!({"sessions": crate::shims::merge(&rosters)}), now_ms);
    shaped["sources"] = json!(sources);
    shaped["passed_over"] = json!(passed_over);
    shaped
}

/// Keeps only the fields the page shows, under the source's own labels (RAL-116). Muster's
/// `muster-shim roster` splits each session into `attested`, `declared` and `observed`; Marshal's
/// `marshal-shim roster` into `declared` and `recorded`, with the machine declared. Each shaped
/// session says which label each of its facts came under. A later format that drops a field
/// leaves it blank rather than guessed.
pub fn shape_roster(value: &Value, read_at_ms: u64) -> Value {
    let list = value["sessions"].as_array().or_else(|| value.as_array());
    let Some(list) = list else {
        return json!({"available": false, "reason": "has an unknown format"});
    };
    let sessions: Vec<Value> = list
        .iter()
        .map(|session| {
            let declared = &session["declared"];
            // The machine is attested on Muster's roster, and declared on Marshal's.
            let (machine, machine_label) = if session["attested"].is_object() {
                (&session["attested"]["machine"], "attested")
            } else {
                (&declared["machine"], "declared")
            };
            // What the daemon itself holds about the session's connection and wait: Muster calls
            // it observed, Marshal recorded.
            let (connection, connection_label) = if session["observed"].is_object() {
                (&session["observed"], "observed")
            } else {
                (&session["recorded"], "recorded")
            };
            let connection = connection.is_object().then(|| {
                let mut shown = json!({
                    "label": connection_label,
                    "bound_to_connection": connection["bound_to_connection"],
                    "waiting": connection["waiting"],
                    "waiting_until": connection["waiting_until"],
                });
                // Parked on its usage limit, and when it resets if known (MAR-165, RAL-258);
                // left out for a session that isn't.
                if connection["usage_limited"].is_object() {
                    shown["usage_limited"] = connection["usage_limited"].clone();
                }
                shown
            });
            // Only `waiting` and `limited` (RAL-258) come from the daemon, from that same block.
            // The other wake values are worked out from what the session declared.
            let wake_label = if session["wake"] == "waiting" || session["wake"] == "limited" {
                connection_label
            } else {
                "declared"
            };
            json!({
                "session_id": session["session_id"],
                // Which roster it came from, and any other it's also on (RAL-126).
                "source": session["source"],
                "also_on": session["also_on"],
                "project": declared["project"],
                "nickname": session["nickname"],
                "machine": machine,
                "machine_label": machine_label,
                "wake": session["wake"],
                "wake_label": wake_label,
                "connection": connection,
                "current_task": declared["current_task"],
                // When the task was set, from a shim that reports it (MUS-101).
                "current_task_at": declared["current_task_at"],
                "activity": declared["activity"],
                // When the session declared its activity last changed, from a shim that says
                // (MAR-58); without it, the page says "since unknown" rather than guess (RAL-124).
                "activity_at": declared["activity_at"],
                "last_activity_at": declared["last_activity_at"],
                "last_tool": declared["last_tool"],
                "last_tool_at": declared["last_tool_at"],
                "connected_at": declared["connected_at"],
                // Where the session was started, and its checkout's branch (RAL-99): the operator
                // asked to see which directory each team is in. The page is the operator's own,
                // behind sign-in, so a path is shown to no one else. The operator's address isn't.
                "cwd": declared["cwd"],
                "git_branch": declared["git_branch"],
                "pid": declared["pid"],
                // Why no live shim backs it, with the fact's label, or null when it's live (RAL-202).
                "stale": crate::shims::stale(session),
            })
        })
        .collect();
    json!({"available": true, "sessions": sessions, "read_at_ms": read_at_ms})
}

struct App {
    /// The projects shown, re-read when their file changes (RAL-133).
    projects: Mutex<Vec<Project>>,
    projects_file: Option<std::path::PathBuf>,
    /// When the projects file was last read, and what went wrong reading a newer version.
    projects_seen: Mutex<ProjectsSeen>,
    /// Local folders of day summaries to read instead of GitHub's (RAL-45).
    local: LocalSummaries,
    snapshot: Mutex<Snapshot>,
    allowed_hosts: Vec<String>,
    /// The file holding the long-lived viewer key, read on each use, so a new key takes effect at
    /// once (RAL-29).
    key_file: std::path::PathBuf,
    /// One-time codes and when each stops working.
    codes: Mutex<Vec<(String, Instant)>>,
    /// Signed-in sessions, oldest first, kept in `sessions_file` too (RAL-80).
    sessions: Mutex<Vec<Session>>,
    sessions_file: std::path::PathBuf,
    /// How long a one-time code works.
    code_ttl: Duration,
    /// The backup directory on this machine to report on, if any (RAL-15).
    backup: Option<BackupWatch>,
    /// Reads a past state. Held by one read at a time, since each is a replay (RAL-28).
    past: Mutex<PastReader>,
    story: StoryReader,
    /// The commands the roster is read with, first that gives one (RAL-116).
    roster_from: Vec<String>,
    /// How an item in the operator's inbox is ticked off, when this viewer can write (RAL-146).
    tick: Option<Ticker>,
    tick_as_viewer: bool,
    /// How the person answers an item in it (RAL-284).
    answers: Option<Arc<Answers>>,
    /// Set after a tick, so the ledger is read again at once rather than at the next poll.
    reread: (Mutex<bool>, std::sync::Condvar),
}

/// What the viewer reads on this machine rather than from the service or GitHub.
#[derive(Clone, Debug, Default)]
pub struct LocalReads {
    /// Day summaries from local folders (RAL-45).
    pub local: LocalSummaries,
    /// The projects file the viewer was started with, watched for changes (RAL-133), or `None`
    /// for the built-in list.
    pub projects_file: Option<std::path::PathBuf>,
    /// Rally's home, when the launcher started this viewer: it says which sessions and parts run.
    pub home: Option<crate::home::Home>,
    /// The commands the roster is read with, the first that gives one (RAL-116).
    pub roster_from: Vec<String>,
}

/// Folders on this machine holding day summaries, which the operator's rule keeps out of git, so
/// GitHub never has them (RAL-45). Each is read for its newest `YYYY-MM-DD.md`, read-only.
#[derive(Clone, Debug, Default)]
pub struct LocalSummaries {
    /// A team's summaries, by its project's prefix.
    pub by_prefix: std::collections::BTreeMap<String, std::path::PathBuf>,
    /// The watchman's writeups for the whole swarm/flock/fleet etc of agents.
    pub watchman: Option<std::path::PathBuf>,
}

/// The newest day summary in a local folder, as a summary panel shows it, saying it was read from a
/// local file and naming it. A missing or unreadable folder, or a file over the same cap as a
/// GitHub read, gives an `error` instead.
pub fn read_local_summary(folder: &std::path::Path) -> Value {
    let mut value =
        json!({"local": true, "folder": folder.display().to_string(), "read_at_ms": now_ms()});
    let entries = match std::fs::read_dir(folder) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            value["error"] = json!(format!("the folder {} doesn't exist", folder.display()));
            return value;
        }
        Err(error) => {
            value["error"] = json!(format!(
                "the folder {} can't be read: {error}",
                folder.display()
            ));
            return value;
        }
    };
    let names: Vec<String> = entries
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect();
    let Some(name) = latest_summary(&names) else {
        value["missing"] = json!(true);
        return value;
    };
    let path = folder.join(&name);
    value["file"] = json!(path.display().to_string());
    let read = std::fs::File::open(&path).and_then(|file| {
        use std::io::Read;
        let mut bytes = Vec::new();
        file.take(MAX_COMMAND_OUTPUT + 1).read_to_end(&mut bytes)?;
        Ok(bytes)
    });
    match read.map_err(|error| error.to_string()).and_then(|bytes| {
        let bytes = too_much(bytes)
            .map_err(|_| format!("it's over {} MiB", MAX_COMMAND_OUTPUT / 1024 / 1024))?;
        String::from_utf8(bytes).map_err(|_| "it isn't UTF-8 text".to_owned())
    }) {
        Ok(text) => value["text"] = json!(text),
        Err(reason) => value["error"] = json!(format!("{name} can't be read: {reason}")),
    }
    value
}

/// Replaces the summaries read from GitHub with local ones where a folder is set (RAL-45), so a
/// failed GitHub read doesn't hide a local summary either.
fn apply_local_summaries(projects: &[Project], roadmaps: &mut [Value], local: &LocalSummaries) {
    for (project, row) in projects.iter().zip(roadmaps.iter_mut()) {
        if !row.is_object() {
            *row = json!({});
        }
        if let Some(folder) = local.by_prefix.get(&project.prefix) {
            row["summary"] = read_local_summary(folder);
        }
    }
}

/// The watchman's writeup from a folder on this machine, whatever projects are listed (RAL-280).
fn local_writeup(folder: &std::path::Path) -> Value {
    with_written_at(read_local_summary(folder), |file| {
        let modified = std::fs::metadata(file)
            .and_then(|meta| meta.modified())
            .map_err(|error| format!("its modified time can't be read: {error}"))?;
        modified
            .duration_since(std::time::UNIX_EPOCH)
            .map(|since| since.as_millis() as i64)
            .map_err(|_| "its modified time is before 1970".to_owned())
    })
}

/// A backup directory the viewer reports on: the head it reached, how old it is, and whether that's
/// overdue (RAL-15).
#[derive(Clone, Debug)]
pub struct BackupWatch {
    pub dir: std::path::PathBuf,
    pub max_age_hours: f64,
}

/// What the viewer says about this machine's backup. `watched` is false when there's none to report
/// on; otherwise `overdue` is true when the last backup is older than allowed, or there is none, or
/// its head can't be read.
pub fn backup_status(
    saved: Result<Option<crate::backup::Saved>, String>,
    now_ms: i64,
    max_age_hours: f64,
) -> Value {
    match saved {
        Err(reason) => json!({
            "watched": true, "available": false, "overdue": true,
            "reason": format!("the backup's head can't be read: {reason}"),
        }),
        Ok(None) => json!({
            "watched": true, "available": false, "overdue": true,
            "reason": "no backup has been made yet",
        }),
        Ok(Some(saved)) => {
            let age_hours = (now_ms - saved.at_ms).max(0) as f64 / 3_600_000.0;
            json!({
                "watched": true, "available": true, "seq": saved.seq, "saved_at_ms": saved.at_ms,
                "age_hours": age_hours, "max_age_hours": max_age_hours,
                "overdue": age_hours > max_age_hours,
            })
        }
    }
}

/// Runs the viewer until the process ends. Refuses anything but a loopback address.
/// How browsers sign in to the viewer (RAL-29).
#[derive(Clone, Debug)]
pub struct SignIn {
    /// The private file holding the long-lived viewer key.
    pub key_file: std::path::PathBuf,
    /// How long a one-time code works.
    pub code_ttl: Duration,
}

pub async fn serve(
    listener: TcpListener,
    sign_in: SignIn,
    projects: Vec<Project>,
    ledger: LedgerAccess,
    past: PastReader,
    backup: Option<BackupWatch>,
    reads: LocalReads,
) -> Result<(), Box<dyn std::error::Error>> {
    let LedgerAccess {
        read: ledger,
        tick,
        tick_as_viewer,
        answers,
        mark,
        story,
    } = ledger;
    let LocalReads {
        local,
        roster_from,
        projects_file,
        home,
    } = reads;
    let projects_seen = ProjectsSeen {
        modified: projects_file.as_deref().and_then(modified_at),
        read_at_ms: now_ms(),
        problem: None,
    };
    let address = listener.local_addr()?;
    let sessions_file = sessions_file(&sign_in.key_file);
    let sessions = load_sessions(&sessions_file, &sign_in.key_file);
    let app = Arc::new(App {
        projects: Mutex::new(projects),
        projects_file,
        projects_seen: Mutex::new(projects_seen),
        local,
        snapshot: Mutex::new(Snapshot::default()),
        allowed_hosts: allowed_hosts(address)?,
        key_file: sign_in.key_file,
        codes: Mutex::new(Vec::new()),
        sessions: Mutex::new(sessions),
        sessions_file,
        code_ttl: sign_in.code_ttl,
        backup,
        past: Mutex::new(past),
        story,
        roster_from,
        tick,
        tick_as_viewer,
        answers,
        reread: (Mutex::new(false), std::sync::Condvar::new()),
    });
    let refresher = app.clone();
    std::thread::spawn(move || refresh_forever(&refresher, &ledger));
    if let Some(home) = home {
        let watcher = app.clone();
        std::thread::spawn(move || watch_local(&watcher, &home));
    }
    if let Some(answers) = app.answers.clone() {
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(crate::answers::TRY_EVERY);
                answers.send_waiting(now_ms() as i64);
            }
        });
    }
    if let Some(mark) = mark {
        let watcher = app.clone();
        std::thread::spawn(move || watch_mark(&watcher, &mark));
    }

    let router = Router::new()
        .route(
            "/",
            get(|| async { page("text/html; charset=utf-8", lantern_page()) }),
        )
        // The same page: it draws every story by name there (RAL-283).
        .route(
            "/board",
            get(|| async { page("text/html; charset=utf-8", lantern_page()) }),
        )
        .route(
            "/details",
            get(|| async { page("text/html; charset=utf-8", index_page()) }),
        )
        .route(
            "/lantern.js",
            get(|| async { page("text/javascript", LANTERN_JS) }),
        )
        .route(
            "/lantern.css",
            get(|| async { page("text/css", LANTERN_CSS) }),
        )
        .route("/app.js", get(|| async { page("text/javascript", APP_JS) }))
        .route("/app.css", get(|| async { page("text/css", APP_CSS) }))
        .route("/api/status", get(status))
        .route("/api/fresh", get(fresh))
        .route("/api/past", get(past_view))
        .route("/api/story", get(story_view))
        .layer(middleware::from_fn_with_state(app.clone(), guard))
        .with_state(app);
    listener.set_nonblocking(true)?;
    let listener = tokio::net::TcpListener::from_std(listener)?;
    axum::serve(crate::own_account::OwnOnly(listener), router).await?;
    Ok(())
}

fn allowed_hosts(address: SocketAddr) -> Result<Vec<String>, String> {
    if !address.ip().is_loopback() {
        return Err(format!(
            "the viewer only runs on a loopback address, not {address}: remote viewing needs its \
             own review (RAL-34)"
        ));
    }
    // The address it listens on, and `localhost` only for the addresses that name usually means.
    let mut hosts = vec![address.to_string()];
    let usual = address.ip() == std::net::Ipv4Addr::LOCALHOST
        || address.ip() == std::net::Ipv6Addr::LOCALHOST;
    if usual {
        hosts.push(format!("localhost:{}", address.port()));
    }
    Ok(hosts)
}

/// When the projects file was last read (RAL-133).
#[derive(Clone, Debug, Default)]
struct ProjectsSeen {
    /// The file's modification time when it was last looked at.
    modified: Option<SystemTime>,
    /// When the list in use was read.
    read_at_ms: u64,
    /// Why a newer version of the file couldn't be used, which keeps the list read before.
    problem: Option<String>,
}

fn modified_at(path: &std::path::Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// What a look at the projects file found (RAL-133).
#[derive(Debug)]
enum Reload {
    Unchanged,
    Changed(Vec<Project>),
    Unreadable(String),
}

/// Looks at the projects file, and reads it again if it changed since `seen`.
fn reload_projects(
    path: &std::path::Path,
    seen: Option<SystemTime>,
) -> (Reload, Option<SystemTime>) {
    let modified = modified_at(path);
    if modified.is_some() && modified == seen {
        return (Reload::Unchanged, modified);
    }
    let read = std::fs::read_to_string(path)
        .map_err(|e| format!("can't read {}: {e}", path.display()))
        .and_then(|text| {
            // Fields this build doesn't know are left out, and said (RAL-164).
            parse_projects(&text)
                .map(|(projects, warnings)| {
                    for warning in warnings {
                        eprintln!("rally web: {warning}");
                    }
                    projects
                })
                .map_err(|e| format!("{} isn't a projects list: {e}", path.display()))
        });
    match read {
        Ok(projects) => (Reload::Changed(projects), modified),
        Err(problem) => (Reload::Unreadable(problem), modified),
    }
}

/// The roadmap rows read for `old`, put in the order of `new` by prefix, so a reload keeps each
/// project's last reading and a new project starts empty until it's read.
fn remap_rows(old: &[Project], new: &[Project], rows: &[Value]) -> Vec<Value> {
    new.iter()
        .map(|project| {
            old.iter()
                .position(|o| o.prefix == project.prefix)
                .and_then(|i| rows.get(i))
                .cloned()
                .unwrap_or_else(|| json!({}))
        })
        .collect()
}

/// Reads the projects file again if it changed, and says whether the list did (RAL-133).
///
/// Lock order, everywhere: `projects_seen`, released before `projects`, then `snapshot`. Nothing
/// takes `projects` while holding `snapshot`.
fn check_projects_file(app: &App) -> bool {
    let Some(path) = &app.projects_file else {
        return false;
    };
    let seen = app.projects_seen.lock().expect("no panics").modified;
    let (reload, modified) = reload_projects(path, seen);
    let mut status = app.projects_seen.lock().expect("no panics");
    status.modified = modified;
    match reload {
        Reload::Unchanged => false,
        Reload::Unreadable(problem) => {
            status.problem = Some(problem);
            false
        }
        Reload::Changed(new) => {
            status.problem = None;
            status.read_at_ms = now_ms();
            drop(status);
            let mut projects = app.projects.lock().expect("no panics");
            let mut snapshot = app.snapshot.lock().expect("no panics");
            snapshot.roadmaps = remap_rows(&projects, &new, &snapshot.roadmaps);
            *projects = new;
            true
        }
    }
}

fn refresh_forever(app: &App, ledger: &LedgerReader) {
    let mut roadmaps_due = Instant::now();
    let mut roster_memory = RosterMemory::default();
    loop {
        // A changed projects file is read again, and its roadmaps read now (RAL-133).
        if check_projects_file(app) {
            roadmaps_due = Instant::now();
        }
        if Instant::now() >= roadmaps_due {
            let projects = app.projects.lock().expect("no panics").clone();
            let previous = app.snapshot.lock().expect("no panics").roadmaps.clone();
            let mut roadmaps = refresh_roadmaps(&projects, &previous);
            apply_local_summaries(&projects, &mut roadmaps, &app.local);
            let summary = match &app.local.watchman {
                Some(folder) => local_writeup(folder),
                None => muster_summary(&projects, &roadmaps),
            };
            let mut snapshot = app.snapshot.lock().expect("no panics");
            snapshot.roadmaps = roadmaps;
            snapshot.muster_summary = Some(summary);
            drop(snapshot);
            roadmaps_due = Instant::now() + ROADMAPS_EVERY;
        }
        let ledger_value = match ledger() {
            Ok(mut value) => {
                value["available"] = json!(true);
                value["read_at_ms"] = json!(now_ms());
                value
            }
            Err(reason) => json!({"available": false, "reason": reason}),
        };
        let backup = app.backup.as_ref().map(|watch| {
            let saved = crate::backup::saved(&watch.dir).map_err(|e| e.to_string());
            backup_status(saved, now_ms() as i64, watch.max_age_hours)
        });
        {
            let mut snapshot = app.snapshot.lock().expect("no panics");
            snapshot.ledger = Some(ledger_value);
            snapshot.backup = backup;
            snapshot.generation += 1;
        }
        // Read after the ledger is shown, since a roster command can take its whole limit to fail
        // before the next is tried (RAL-116).
        let roster = read_roster(&app.roster_from, &mut roster_memory);
        app.snapshot.lock().expect("no panics").roster = Some(roster);
        // Until the next poll, or a tick asks for the ledger again (RAL-146).
        let (asked, ready) = &app.reread;
        let asked = asked.lock().unwrap_or_else(|e| e.into_inner());
        let (mut asked, _) = ready
            .wait_timeout_while(asked, LIVE_EVERY, |asked| !*asked)
            .unwrap_or_else(|e| e.into_inner());
        *asked = false;
    }
}

/// Asks for the ledger again whenever its change mark moves (RAL-234). The first mark read is
/// only remembered; a mark that can't be read is let be until the next look, as the full read
/// every [`LIVE_EVERY`] still comes.
fn watch_mark(app: &App, mark: &MarkReader) {
    let mut last: Option<String> = None;
    loop {
        if let Ok(now) = mark() {
            if last.as_ref().is_some_and(|last| *last != now) {
                ask_reread(app);
            }
            last = Some(now);
        }
        std::thread::sleep(MARK_EVERY);
    }
}

/// Looks at what runs here every [`LOCAL_EVERY`], so that a part that stops shows at once. When it
/// can't be read, it's unknown.
fn watch_local(app: &App, home: &crate::home::Home) {
    loop {
        let local = crate::launch::status(home).ok().map(|mut status| {
            status["last_check"] = json!(crate::last_check::read(home));
            status
        });
        {
            let mut snapshot = app.snapshot.lock().expect("no panics");
            if snapshot.local != local {
                snapshot.local = local;
                snapshot.generation += 1;
            }
        }
        std::thread::sleep(LOCAL_EVERY);
    }
}

/// Wakes the refresher to read the ledger now.
fn ask_reread(app: &App) {
    let (asked, ready) = &app.reread;
    *asked.lock().unwrap_or_else(|e| e.into_inner()) = true;
    ready.notify_all();
}

/// How many times the ledger has been read (RAL-234): the page polls this, a few bytes, and
/// fetches the whole status only when it moved.
async fn fresh(State(app): State<Arc<App>>) -> Response {
    let generation = app.snapshot.lock().expect("no panics").generation;
    Json(json!({"generation": generation})).into_response()
}

fn page(content_type: &'static str, body: &'static str) -> Response {
    ([(header::CONTENT_TYPE, content_type)], body).into_response()
}

/// Which past moment to show: a record number (RAL-28), or a closed rally by the record that
/// opened it, shown as its own board as it stood when it closed (RAL-77).
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PastQuery {
    as_of: Option<u64>,
    rally: Option<u64>,
}

/// The closed rally opened at record `opened`, from the rallies the viewer last read.
pub fn closed_rally(ledger: &Value, opened: u64) -> Result<Value, String> {
    let rally = ledger["rallies"]["rallies"]
        .as_array()
        .and_then(|all| all.iter().find(|r| r["seq"].as_u64() == Some(opened)))
        .ok_or_else(|| format!("no rally was opened at record {opened}"))?;
    if !rally["closed"].is_object() {
        return Err(format!(
            "the rally opened at record {opened} is still open; it's the board now"
        ));
    }
    Ok(rally.clone())
}

/// A closed rally's own board (RAL-77): what `board` shows for it, on the ledger as it stood at
/// its close. The roster then isn't kept, so its teams are those it named and those holding its
/// stories then.
pub fn past_board(record: &Value, past: &Value) -> Value {
    let mut rally = opened_rally(record, &json!({}));
    let held: BTreeSet<String> = board(&rally, past)["stories"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|id| past["stories"][id.as_str()?]["team"].as_str())
        .map(|team| team.trim().to_lowercase())
        .collect();
    let mut teams: BTreeSet<String> = rally["active_teams"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|team| team.as_str().map(str::to_owned))
        .collect();
    teams.extend(held);
    rally["active_teams"] = json!(teams);
    rally["board"] = board(&rally, past);
    rally["opened"] = json!(false);
    rally["closed"] = json!(true);
    rally["closed_seq"] = record["closed"]["seq"].clone();
    rally["closed_at_ms"] = record["closed"]["at_ms"].clone();
    rally["planned_not_started"] = record["planned_not_started"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(|id| json!({"id": id, "title": past["stories"][id]["title"]}))
        .collect();
    rally["note"] = record["closed"]["note"].clone();
    rally["closed_by"] = record["closed"]["source"]["declared_name"].clone();
    rally["rule"] = json!(
        "This rally's board as it stood when it closed: its projects, the stories recorded for \
         them while it was open or still held then, and the teams it named or that held them. \
         The roster of the time isn't kept."
    );
    rally
}

/// Whether a past moment can be shown, given the newest record the viewer has read: a record
/// that exists, from the first one on. `Err` says why not.
pub fn past_moment(as_of: u64, newest: Option<u64>) -> Result<u64, String> {
    if as_of == 0 {
        return Err("as_of is a record number, from 1".into());
    }
    match newest {
        Some(newest) if as_of > newest => Err(format!(
            "the ledger has {newest} records, so there's no record {as_of} yet"
        )),
        _ => Ok(as_of),
    }
}

/// The ledger as it stood at a past record, and the corrections made since to what it held then,
/// labelled as later (RAL-28).
async fn past_view(
    State(app): State<Arc<App>>,
    query: Result<axum::extract::Query<PastQuery>, axum::extract::rejection::QueryRejection>,
) -> Response {
    let Ok(axum::extract::Query(query)) = query else {
        return (
            StatusCode::BAD_REQUEST,
            "as_of and rally are record numbers: as_of a moment, rally the record that opened one",
        )
            .into_response();
    };
    if query.rally.is_some() == query.as_of.is_some() {
        return (
            StatusCode::BAD_REQUEST,
            "ask for one of as_of, a record number, or rally, the record that opened one",
        )
            .into_response();
    }
    let (newest, rally) = {
        let snapshot = app.snapshot.lock().expect("no panics");
        let ledger = snapshot.ledger.as_ref();
        let newest = ledger.and_then(|ledger| ledger["as_of"].as_u64());
        let rally = match (query.rally, ledger) {
            (None, _) => None,
            (Some(_), None) => {
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "the rallies haven't been read yet",
                )
                    .into_response();
            }
            (Some(opened), Some(ledger)) => match closed_rally(ledger, opened) {
                Ok(rally) => Some(rally),
                Err(reason) => return (StatusCode::NOT_FOUND, reason).into_response(),
            },
        };
        (newest, rally)
    };
    let as_of = match &rally {
        Some(rally) => rally["closed"]["seq"].as_u64().unwrap_or(0),
        None => query.as_of.unwrap_or(0),
    };
    let seq = match past_moment(as_of, newest) {
        Ok(seq) => seq,
        Err(reason) => return (StatusCode::BAD_REQUEST, reason).into_response(),
    };
    let read = tokio::task::spawn_blocking(move || {
        let Ok(reader) = app.past.try_lock() else {
            return Err(None);
        };
        reader(seq).map_err(Some)
    })
    .await;
    match read {
        Ok(Ok(mut value)) => {
            if let Some(rally) = rally {
                value["rally"] = past_board(&rally, &value);
            }
            Json(value).into_response()
        }
        Ok(Err(None)) => (
            StatusCode::TOO_MANY_REQUESTS,
            "another past moment is being read; try again in a moment",
        )
            .into_response(),
        Ok(Err(Some(reason))) => (StatusCode::BAD_GATEWAY, reason).into_response(),
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "the read failed").into_response(),
    }
}

#[derive(serde::Deserialize)]
struct StoryQuery {
    id: String,
    before: Option<u64>,
}

/// One story as `rally show <ID>` gives it, whether or not its project is listed (RAL-312).
async fn story_view(
    State(app): State<Arc<App>>,
    query: Result<axum::extract::Query<StoryQuery>, axum::extract::rejection::QueryRejection>,
) -> Response {
    let query = match query {
        Ok(axum::extract::Query(query)) if is_story_id(&query.id) => query,
        _ => {
            return (
                StatusCode::BAD_REQUEST,
                "id is a story's, such as APP-1, and before a record number",
            )
                .into_response();
        }
    };
    let read = app.story.clone();
    let id = query.id.clone();
    match tokio::task::spawn_blocking(move || read(&query.id, query.before)).await {
        Ok(Ok(Some(value))) => Json(value).into_response(),
        Ok(Ok(None)) => {
            (StatusCode::NOT_FOUND, format!("{id} isn't in the ledger")).into_response()
        }
        Ok(Err(reason)) => (StatusCode::BAD_GATEWAY, reason).into_response(),
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "the read failed").into_response(),
    }
}

fn is_story_id(id: &str) -> bool {
    id.len() <= 64
        && id.split_once('-').is_some_and(|(prefix, number)| {
            !prefix.is_empty()
                && !number.is_empty()
                && prefix.bytes().all(|b| b.is_ascii_alphanumeric())
                && number.bytes().all(|b| b.is_ascii_digit())
        })
}

async fn status(State(app): State<Arc<App>>, headers: axum::http::HeaderMap) -> Response {
    // Projects before the snapshot, the order `check_projects_file` takes them in, so a reload
    // and a request can't wait on each other (the watchman's read of RAL-133).
    let app_projects = app.projects.lock().expect("no panics").clone();
    let snapshot = app.snapshot.lock().expect("no panics");
    let mut ledger = snapshot
        .ledger
        .clone()
        .unwrap_or_else(|| json!({"available": false, "reason": "still reading it."}));
    if let Some(answers) = &app.answers
        && ledger["inbox"].is_object()
    {
        answers.decorate(&mut ledger["inbox"], now_ms() as i64);
    }
    let tick = tick_status(&app, &headers, &ledger);
    let roster = snapshot
        .roster
        .clone()
        .unwrap_or_else(|| json!({"available": false, "reason": "still reading it."}));
    let mut rally = current_rally(&app_projects, &ledger, &roster);
    if rally["opened"] == json!(true) {
        rally["board"] = open_board(&rally, &ledger);
    }
    let projects: Vec<Value> = app_projects
        .iter()
        .enumerate()
        .map(|(index, project)| {
            let mut row = snapshot
                .roadmaps
                .get(index)
                .cloned()
                .unwrap_or_else(|| json!({}));
            row["name"] = json!(project.name);
            row["prefix"] = json!(project.prefix);
            row["repo"] = json!(project.repo);
            row["path"] = json!(project.path);
            row["tick_meaning"] = json!(project.tick_meaning);
            row["verified"] = verified_for(&project.prefix, &ledger);
            row["progress"] = progress(&project.prefix, &row, &ledger);
            row["in_rally"] = json!(in_rally(&rally, &project.prefix));
            row
        })
        .chain(
            unlisted_prefixes(&app_projects, &rally, &ledger)
                .into_iter()
                .map(|prefix| {
                    let mut row = json!({
                        "name": prefix, "prefix": prefix, "listed": false,
                        "no_roadmap": "it isn't in the projects list",
                    });
                    row["verified"] = verified_for(&prefix, &ledger);
                    row["progress"] = progress(&prefix, &row, &ledger);
                    row["in_rally"] = json!(in_rally(&rally, &prefix));
                    row
                }),
        )
        .collect();
    let mut muster_summary = snapshot
        .muster_summary
        .clone()
        .unwrap_or_else(|| json!({"reason": "still reading it."}));
    if let Some(fit) = writeup_for_rally(&muster_summary, &rally) {
        muster_summary["for_rally"] = json!(fit);
    }
    let backup = snapshot
        .backup
        .clone()
        .unwrap_or_else(|| json!({"watched": false}));
    let lantern = crate::lantern::lantern(
        &ledger,
        &rally,
        &rally["board"],
        &projects,
        &roster,
        snapshot.local.as_ref().unwrap_or(&Value::Null),
        now_ms() as i64,
    );
    Json(json!({
        "lantern": lantern,
        "untrusted_text": UNTRUSTED_TEXT,
        "page_code": page_code(),
        "ledger": ledger,
        "roster": roster,
        "backup": backup,
        "projects": projects,
        "projects_file": projects_file_status(&app),
        "rally": rally,
        "muster_summary": muster_summary,
        "tick": tick,
        "answers": app.answers.as_ref().map_or_else(
            || json!({"available": false,
                "reason": "this viewer reads the ledger itself, and answers go through the service"}),
            |answers| answers.status(),
        ),
    }))
    .into_response()
}

/// Whether this viewer can tick inbox items off, and the token a tick from this session carries
/// (RAL-146). Only this page reads it: the status is served same-origin to a signed-in session.
fn tick_status(app: &App, headers: &axum::http::HeaderMap, ledger: &Value) -> Value {
    let tick = app.tick.as_ref();
    let tick = tick.filter(|_| !app.tick_as_viewer || ledger["viewer"] == true);
    match (tick, cookie_key(headers)) {
        (Some(_), Some(session)) => json!({"available": true, "token": tick_token(session)}),
        (Some(_), None) => json!({"available": false, "reason": "not signed in"}),
        (None, _) => json!({"available": false,
            "reason": "this viewer has no pairing that can write, so it can't tick items off"}),
    }
}

/// A tick's token: tied to the session, so another site that can't read this page can't make
/// one, even if a browser sent the cookie (RAL-146).
fn tick_token(session: &str) -> String {
    sha256_hex(&format!("rally-tick v1\n{session}"))
}

/// A tick from a signed-in session of this page (RAL-146): the token must be its session's, and
/// the body names one record. The guard has already checked the host, origin and fetch site.
async fn ticked(app: Arc<App>, request: Request) -> Response {
    let refused = |status: StatusCode, message: &str| (status, message.to_owned()).into_response();
    if app.tick.is_none() {
        return refused(StatusCode::NOT_FOUND, "this viewer can't tick items off");
    }
    if !from_this_page(request.headers()) {
        return refused(StatusCode::FORBIDDEN, "that tick isn't from this page");
    }
    let Ok(body) = axum::body::to_bytes(request.into_body(), TICK_BODY_LIMIT).await else {
        return refused(StatusCode::PAYLOAD_TOO_LARGE, "a tick names one record");
    };
    let Some(item) = serde_json::from_slice::<Value>(&body)
        .ok()
        .and_then(|body| body["item"].as_u64())
    else {
        return refused(
            StatusCode::BAD_REQUEST,
            "a tick is {\"item\": <record number>}",
        );
    };
    let worker = app.clone();
    let answer =
        tokio::task::spawn_blocking(move || worker.tick.as_ref().map(|tick| tick(item))).await;
    match answer {
        Ok(Some(Ok(answer))) => {
            ask_reread(&app);
            Json(answer).into_response()
        }
        Ok(Some(Err(reason))) => refused(StatusCode::BAD_GATEWAY, &reason),
        _ => refused(
            StatusCode::INTERNAL_SERVER_ERROR,
            "the tick couldn't be sent",
        ),
    }
}

/// Whether a write carries the token of its session of this page (RAL-146).
fn from_this_page(headers: &axum::http::HeaderMap) -> bool {
    match (cookie_key(headers), headers.get(TICK_HEADER)) {
        (Some(session), Some(offered)) => offered
            .to_str()
            .is_ok_and(|offered| same_key(offered, &tick_token(session))),
        _ => false,
    }
}

/// The person's answer to an inbox item (RAL-284), under a tick's own protections: a signed-in
/// session of this page, with its token. Its body is an [`Asked`].
async fn answered(app: Arc<App>, request: Request) -> Response {
    let refused = |status: u16, body: Value| {
        let status = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
        (status, Json(body)).into_response()
    };
    let Some(answers) = app.answers.clone() else {
        return refused(404, json!({"error": "this viewer can't answer"}));
    };
    if !from_this_page(request.headers()) {
        return refused(403, json!({"error": "that answer isn't from this page"}));
    }
    let Ok(body) = axum::body::to_bytes(request.into_body(), ANSWER_BODY_LIMIT).await else {
        return refused(413, json!({"error": "that answer is too long"}));
    };
    let Ok(asked) = serde_json::from_slice::<Asked>(&body) else {
        return refused(
            400,
            json!({"error": "an answer is {\"item\", \"answer\", \"key\", \"replaces\"}"}),
        );
    };
    let done = tokio::task::spawn_blocking(move || answers.answer(&asked, now_ms() as i64)).await;
    ask_reread(&app);
    match done {
        Ok(Ok(answer)) => Json(answer).into_response(),
        Ok(Err(no)) => refused(no.status, no.body),
        Err(_) => refused(500, json!({"error": "the answer couldn't be sent"})),
    }
}

/// Where the projects came from and when they were read (RAL-133), observed by the viewer.
fn projects_file_status(app: &App) -> Value {
    let seen = app.projects_seen.lock().expect("no panics").clone();
    let mut out = json!({
        "kind": "observed",
        "from": app.projects_file.as_ref().map_or_else(|| json!("built-in"), |p| json!(p)),
        "read_at_ms": seen.read_at_ms,
        "watched": app.projects_file.is_some(),
    });
    if let Some(problem) = seen.problem {
        out["problem"] = json!(format!("{problem}; still showing the list read before"));
    }
    out
}

/// The refusal of a request a browser marks as from another site (RAL-88).
const CROSS_SITE_REFUSAL: &str = "other sites can't read this page. To sign in, run `rally web \
     --login` in a terminal and open the address it prints from the terminal, or paste it into the \
     address bar, not from another page or a browser extension";

async fn guard(State(app): State<Arc<App>>, request: Request, next: Next) -> Response {
    let refused = |status: StatusCode, message: &'static str| (status, message).into_response();
    let host = request
        .headers()
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    let mut response = if !app.allowed_hosts.iter().any(|allowed| allowed == host) {
        refused(
            StatusCode::FORBIDDEN,
            "this page is only served to its own address",
        )
    } else if !origin_allowed(request.headers().get(header::ORIGIN), host)
        || !fetched_from_here(request.headers().get("sec-fetch-site"))
    {
        // Refused as before; the text also says how to get in (RAL-88, issues log §3.2), since a
        // link opened from another page or an extension is marked as from another site.
        refused(StatusCode::FORBIDDEN, CROSS_SITE_REFUSAL)
    } else if *request.method() == Method::POST && request.uri().path() == CODE_PATH {
        mint_code(&app, request.headers())
    } else if *request.method() == Method::POST && request.uri().path() == "/" {
        sign_in_posted(&app, request).await
    } else if *request.method() == Method::POST
        && matches!(request.uri().path(), TICK_PATH | ANSWER_PATH)
    {
        // The viewer's two writes (RAL-146, RAL-284), only from a signed-in session of this page.
        if signed_in(&app, request.headers()) {
            if request.uri().path() == TICK_PATH {
                ticked(app.clone(), request).await
            } else {
                answered(app.clone(), request).await
            }
        } else {
            refused(
                StatusCode::UNAUTHORIZED,
                "sign in: type `rally view` in a terminal",
            )
        }
    } else if !matches!(*request.method(), Method::GET | Method::HEAD) {
        refused(StatusCode::METHOD_NOT_ALLOWED, "this page is read-only")
    } else if request.uri().path() == "/"
        && let Some(offered) = query_code(request.uri().query())
    {
        sign_in_page(offered)
    } else if request.uri().path() == "/sign-in.css" {
        // The one file served before signing in, since that page needs it. It's the same for everyone.
        page("text/css", SIGN_IN_CSS)
    } else if matches!(request.uri().path(), "/" | "/board" | "/details")
        && !signed_in(&app, request.headers())
    {
        paste_page("")
    } else if !signed_in(&app, request.headers()) {
        refused(
            StatusCode::UNAUTHORIZED,
            "sign in: type `rally view` in a terminal",
        )
    } else {
        next.run(request).await
    };
    // Only the sign-in page has a form; every other answer gets the policy that allows none. Its
    // referrer policy is same-origin, not no-referrer: under no-referrer a browser sends
    // `Origin: null` with the form's POST, which `origin_allowed` rightly refuses (RAL-83).
    let (policy, referrer) = if response.extensions().get::<SignInPage>().is_some() {
        (SIGN_IN_CSP, SIGN_IN_REFERRER)
    } else {
        (CSP, "no-referrer")
    };
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(policy),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(header::REFERRER_POLICY, HeaderValue::from_static(referrer));
    response
}

/// The sign-in page's referrer policy, in its header and its `<meta>`. A form POST under
/// `no-referrer` carries `Origin: null`, which is refused, so the button never worked in Chrome
/// (RAL-83). `same-origin` sends the real origin to this page only, and nothing to other sites.
const SIGN_IN_REFERRER: &str = "same-origin";

/// The cookie that carries a session.
const COOKIE: &str = "rally_view";

/// Where `rally web --login` asks for a one-time code.
pub const CODE_PATH: &str = "/api/code";

/// The header that asks for a code to paste. A viewer that knows it says `to_paste`, and has the box.
pub const TO_PASTE: &str = "x-rally-to-paste";

/// How many times longer a code to paste works: 10 minutes, for someone's first start.
const PASTED_LASTS: u32 = 10;

/// The most codes held at once; the oldest go first.
const MAX_HELD: usize = 64;

/// The most sessions kept at once; the oldest go first (RAL-80).
const MAX_SESSIONS: usize = 32;

/// How long a session lasts from its sign-in, across restarts: 14 days (RAL-80).
const SESSION_MAX_AGE_MS: u64 = 14 * 24 * 60 * 60 * 1000;

/// A signed-in session: the SHA-256 of the session and of the key it was made under, and when it
/// was made, by the wall clock, so its age holds across restarts (RAL-80).
#[derive(Clone, Debug, PartialEq, Eq)]
struct Session {
    sha256: String,
    key_sha256: String,
    made_at_ms: u64,
}

impl Session {
    /// Whether it's still good at `now_ms` under the key whose hash is `key_sha256`. A clock set
    /// back before it was made doesn't make it last longer.
    fn live(&self, key_sha256: &str, now_ms: u64) -> bool {
        self.key_sha256 == key_sha256
            && now_ms >= self.made_at_ms
            && now_ms - self.made_at_ms < SESSION_MAX_AGE_MS
    }
}

/// The key now in the key file, or `None` if it can't be read.
fn current_key(app: &App) -> Option<String> {
    std::fs::read_to_string(&app.key_file)
        .ok()
        .map(|text| text.trim().to_owned())
        .filter(|key| is_key(key))
}

/// A one-time code, for a client that isn't a browser and shows the key in a header. A browser
/// always says where a request came from, so a page can't ask for one.
fn mint_code(app: &App, headers: &axum::http::HeaderMap) -> Response {
    let refused = |status: StatusCode, message: &'static str| (status, message).into_response();
    if headers.contains_key(header::ORIGIN) || headers.contains_key("sec-fetch-site") {
        return refused(
            StatusCode::FORBIDDEN,
            "codes are only for rally web --login",
        );
    }
    let offered = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "));
    let Some(key) = current_key(app) else {
        return refused(
            StatusCode::SERVICE_UNAVAILABLE,
            "the viewer key can't be read",
        );
    };
    if !offered.is_some_and(|offered| same_key(offered, &key)) {
        return refused(StatusCode::UNAUTHORIZED, "that isn't this viewer's key");
    }
    let Ok(code) = new_key() else {
        return refused(StatusCode::INTERNAL_SERVER_ERROR, "no code could be made");
    };
    let now = Instant::now();
    let mut codes = app.codes.lock().unwrap_or_else(|e| e.into_inner());
    codes.retain(|(_, until)| *until > now);
    if codes.len() >= MAX_HELD {
        codes.remove(0);
    }
    // One in an address can be on a command line, so it's kept short.
    let to_paste = headers.contains_key(TO_PASTE);
    let ttl = app.code_ttl * if to_paste { PASTED_LASTS } else { 1 };
    codes.push((code.clone(), now + ttl));
    let (key, at_ms) = (sha256_hex(&key), now_ms());
    let sessions = app.sessions.lock().unwrap_or_else(|e| e.into_inner());
    let signed_in = sessions.iter().any(|session| session.live(&key, at_ms));
    Json(
        json!({"code": code, "expires_in_seconds": ttl.as_secs(), "to_paste": to_paste,
                "signed_in": signed_in}),
    )
    .into_response()
}

/// Marks the sign-in page's response, so `guard` gives it its own policy.
#[derive(Clone, Copy)]
struct SignInPage;

/// The most a sign-in form's body can be: `code=` and a code, with room to spare.
const SIGN_IN_BODY_LIMIT: usize = 1024;

/// Opening a code's address shows a "Sign in" button and spends nothing (RAL-73). Browsers fetch
/// addresses ahead of a visit (Chrome preloads what's typed or pasted into the address bar), and
/// such a fetch used to spend the code before the operator's own visit arrived. Only the button's
/// POST spends it. The code is shown again only if it has a code's form, so nothing else offered
/// in the address can reach the page's markup.
fn sign_in_page(offered: &str) -> Response {
    if !is_key(offered) {
        return code_refused();
    }
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/html; charset=utf-8"),
        )],
        axum::Extension(SignInPage),
        SIGN_IN.replace("{{CODE}}", offered),
    )
        .into_response()
}

/// For a browser that isn't signed in: a box for the code in the person's terminal, under why the last one failed.
/// The code is pasted and never opened as an address, since any account on this computer can read the browser's
/// command line.
fn paste_page(refused: &str) -> Response {
    (
        StatusCode::UNAUTHORIZED,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/html; charset=utf-8"),
        )],
        axum::Extension(SignInPage),
        PASTE_CODE.replace("{{REFUSED}}", refused),
    )
        .into_response()
}

/// For a code that was used, has expired or is wrong.
fn code_refused() -> Response {
    paste_page(
        "<p role=\"alert\">That code didn't work. It was used already, is too old, or isn't whole.</p>\n",
    )
}

/// The sign-in button's POST: a form body of `code=<code>`.
async fn sign_in_posted(app: &App, request: Request) -> Response {
    let Ok(body) = axum::body::to_bytes(request.into_body(), SIGN_IN_BODY_LIMIT).await else {
        return (StatusCode::PAYLOAD_TOO_LARGE, "that isn't a sign-in form").into_response();
    };
    let body = String::from_utf8_lossy(&body);
    // A POST with no code in it isn't a sign-in, and nothing else here takes a write.
    let Some(offered) = body
        .split('&')
        .find_map(|pair| pair.trim().strip_prefix("code="))
    else {
        return (StatusCode::METHOD_NOT_ALLOWED, "this page is read-only").into_response();
    };
    // White space picked up with it, as a form sends it: a copy from a terminal can bring a line's end.
    let mut code = offered.to_owned();
    for space in ["%20", "%09", "%0A", "%0D", "%0a", "%0d"] {
        code = code.replace(space, "+");
    }
    sign_in(app, code.trim_matches('+'))
}

/// Exchanges a one-time code for a session cookie, once, before it expires.
fn sign_in(app: &App, offered: &str) -> Response {
    let refused = |status: StatusCode, message: &'static str| (status, message).into_response();
    let now = Instant::now();
    let found = {
        let mut codes = app.codes.lock().unwrap_or_else(|e| e.into_inner());
        let index = codes.iter().position(|(code, _)| same_key(offered, code));
        // Used or not, it's spent: a code works once.
        index
            .map(|index| codes.remove(index))
            .filter(|(_, until)| *until > now)
    };
    let (Some(_), Some(key)) = (found, current_key(app)) else {
        return code_refused();
    };
    let Ok(session) = new_key() else {
        return refused(
            StatusCode::INTERNAL_SERVER_ERROR,
            "no session could be made",
        );
    };
    {
        let key = sha256_hex(&key);
        let now = now_ms();
        let mut sessions = app.sessions.lock().unwrap_or_else(|e| e.into_inner());
        sessions.retain(|kept| kept.live(&key, now));
        sessions.push(Session {
            sha256: sha256_hex(&session),
            key_sha256: key,
            made_at_ms: now,
        });
        let extra = sessions.len().saturating_sub(MAX_SESSIONS);
        sessions.drain(..extra);
        // Saved under the lock, so two sign-ins can't save out of order. A failed save leaves
        // this session good until the viewer restarts.
        if let Err(error) = save_sessions(&app.sessions_file, &sessions) {
            eprintln!(
                "rally web: couldn't keep the sessions in {}: {error}",
                app.sessions_file.display()
            );
        }
    }
    // With its age, so that closing the browser doesn't end it.
    let age = SESSION_MAX_AGE_MS / 1000;
    let cookie = format!("{COOKIE}={session}; HttpOnly; SameSite=Strict; Path=/; Max-Age={age}");
    match HeaderValue::from_str(&cookie) {
        Ok(cookie) => (
            StatusCode::SEE_OTHER,
            [
                (header::SET_COOKIE, cookie),
                (header::LOCATION, HeaderValue::from_static("/")),
            ],
        )
            .into_response(),
        Err(_) => refused(
            StatusCode::INTERNAL_SERVER_ERROR,
            "the session can't be set",
        ),
    }
}

/// Whether the request's cookie is a session made under the key now in the file.
fn signed_in(app: &App, headers: &axum::http::HeaderMap) -> bool {
    let (Some(held), Some(key)) = (cookie_key(headers), current_key(app)) else {
        return false;
    };
    let (held, key, now) = (sha256_hex(held), sha256_hex(&key), now_ms());
    app.sessions
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .any(|session| session.live(&key, now) && same_key(&held, &session.sha256))
}

fn sha256_hex(text: &str) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(text.as_bytes()))
}

/// Where the sessions are kept: beside the key file, named after it (RAL-80).
pub fn sessions_file(key_file: &std::path::Path) -> std::path::PathBuf {
    let mut name = key_file.file_name().unwrap_or_default().to_os_string();
    name.push(".sessions");
    key_file.with_file_name(name)
}

/// The kept sessions made under the key now in `key_file` and younger than the most a session
/// lasts, the newest [`MAX_SESSIONS`]. Anything unreadable, older, or made under another key, as
/// after `--new-key`, is left out, so it signs no one in.
fn load_sessions(file: &std::path::Path, key_file: &std::path::Path) -> Vec<Session> {
    let Some(key) = std::fs::read_to_string(key_file)
        .ok()
        .map(|text| text.trim().to_owned())
        .filter(|key| is_key(key))
    else {
        return Vec::new();
    };
    let key = sha256_hex(&key);
    let Ok(text) = std::fs::read_to_string(file) else {
        return Vec::new();
    };
    let Ok(kept) = serde_json::from_str::<Value>(&text) else {
        eprintln!(
            "rally web: {} isn't a sessions file, so no one is signed in",
            file.display()
        );
        return Vec::new();
    };
    let now = now_ms();
    // 0.1.0 kept its own under `sessions`. Another account could have seen those sign-ins' codes, so they end.
    let mut sessions: Vec<Session> = kept["signed_in"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| {
            let session = Session {
                sha256: row["session_sha256"]
                    .as_str()
                    .filter(|s| is_key(s))?
                    .to_owned(),
                key_sha256: row["key_sha256"].as_str()?.to_owned(),
                made_at_ms: row["made_at_ms"].as_u64()?,
            };
            session.live(&key, now).then_some(session)
        })
        .collect();
    sessions.sort_by_key(|session| session.made_at_ms);
    let extra = sessions.len().saturating_sub(MAX_SESSIONS);
    sessions.drain(..extra);
    sessions
}

/// Writes the sessions to a private file, replacing the old one whole, so a crash mid-write leaves
/// the old file or the new one, never part of one.
fn save_sessions(file: &std::path::Path, sessions: &[Session]) -> Result<(), String> {
    let rows: Vec<Value> = sessions
        .iter()
        .map(|session| {
            json!({"session_sha256": session.sha256, "key_sha256": session.key_sha256,
                   "made_at_ms": session.made_at_ms})
        })
        .collect();
    let text = serde_json::to_vec(&json!({"signed_in": rows})).map_err(|e| e.to_string())?;
    let mut temporary = file.as_os_str().to_os_string();
    temporary.push(".new");
    let temporary = std::path::PathBuf::from(temporary);
    crate::access::write_private(&temporary, &text).map_err(|e| e.to_string())?;
    std::fs::rename(&temporary, file).map_err(|e| e.to_string())
}

/// A browser says where a request came from in `Sec-Fetch-Site`: only this page itself, or the
/// operator typing the address, is served. A client that doesn't send it is judged by the rest.
fn fetched_from_here(site: Option<&HeaderValue>) -> bool {
    site.is_none_or(|site| matches!(site.as_bytes(), b"same-origin" | b"none"))
}

fn query_code(query: Option<&str>) -> Option<&str> {
    query?
        .split('&')
        .find_map(|pair| pair.strip_prefix("code="))
}

fn cookie_key(headers: &axum::http::HeaderMap) -> Option<&str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .find_map(|pair| pair.trim().strip_prefix(&format!("{COOKIE}=")))
}

/// Compares keys in time that doesn't depend on where they differ.
fn same_key(offered: &str, key: &str) -> bool {
    offered.len() == key.len()
        && offered
            .bytes()
            .zip(key.bytes())
            .fold(0u8, |diff, (a, b)| diff | (a ^ b))
            == 0
}

/// A new viewer key: 32 random bytes, as hex.
pub fn new_key() -> Result<String, String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|e| e.to_string())?;
    Ok(hex::encode(bytes))
}

/// Whether `text` is a key `new_key` could have made.
pub fn is_key(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| b.is_ascii_hexdigit())
}

fn origin_allowed(origin: Option<&HeaderValue>, host: &str) -> bool {
    origin.is_none_or(|origin| origin.as_bytes() == format!("http://{host}").as_bytes())
}

#[cfg(test)]
mod tests {
    /// A list as someone keeps it beside their pairing.
    const OUR_PROJECTS: &str = include_str!("../tests/fixtures/projects.json");

    use super::*;

    /// RAL-251: the viewer reads a roadmap's story files from GitHub's answer for its folder; a
    /// missing folder (GitHub's `object: null`) is none, and a file not named for an ID is left out.
    #[test]
    fn a_roadmaps_story_files_come_from_the_folder_answer() {
        let answer = r#"{"data":{"repository":{"object":{"entries":[
            {"name":"RAL-252.md","object":{"text":"- [ ] **RAL-252: x.**\n"}},
            {"name":"README.md","object":{"text":"not a story"}},
            {"name":"sub","object":{}}]}}}}"#;
        assert_eq!(
            story_files_from(answer).unwrap(),
            vec![(
                "RAL-252.md".to_owned(),
                "- [ ] **RAL-252: x.**\n".to_owned()
            )]
        );
        let missing = r#"{"data":{"repository":{"object":null}}}"#;
        assert!(story_files_from(missing).unwrap().is_empty());
        assert!(story_files_from("not json").is_err());
        // The viewer's percent counts a story file's box.
        let text = crate::roadmap_d::assemble(
            "- [x] **RAL-1: one.**\n",
            story_files_from(answer).unwrap(),
        );
        let (boxes, _) = parse_roadmap(&text);
        assert_eq!(serde_json::to_value(&boxes).unwrap()["total"], 2);
    }

    /// RAL-80: a session lasts 14 days from its sign-in, only under its own key, and a clock set
    /// back doesn't stretch it.
    /// RAL-164: a field this build doesn't know is left out with a warning, not the whole file
    /// refused; a project's `stalls` is read; and the known fields are exactly Project's.
    #[test]
    fn a_projects_list_tolerates_fields_it_does_not_know() {
        let text = r#"[{"name": "DiscoSim", "prefix": "DSM", "repo": "o/d", "path": "r.md",
            "tick_meaning": "done", "gate": "the watchman's", "future": 1,
            "stalls": {"locks": ["/tmp/discosim-heavy*.lock"], "hung_after": "5m"}}]"#;
        let (projects, warnings) = parse_projects(text).unwrap();
        assert_eq!(projects[0].prefix, "DSM");
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("DSM") && warnings[0].contains("`future`"));
        let stalls = projects[0].stalls.as_ref().unwrap();
        assert_eq!(stalls.locks, ["/tmp/discosim-heavy*.lock"]);
        assert_eq!(stalls.hung_after.as_deref(), Some("5m"));
        assert!(parse_projects("{}").unwrap_err().contains("isn't a list"));
        // Every field Project has is known, so none is dropped by mistake.
        let full = Project {
            name: "n".into(),
            prefix: "P".into(),
            repo: "o/r".into(),
            path: "p".into(),
            tick_meaning: "t".into(),
            team: Some("t".into()),
            gate: Some("g".into()),
            sessions: vec!["s".into()],
            stalls: Some(StallsConfig::default()),
            day_notes: Some("d".into()),
            watchman_notes: Some("w".into()),
        };
        let value = serde_json::to_value(&full).unwrap();
        let mut keys: Vec<&str> = value
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        let mut known = PROJECT_FIELDS.to_vec();
        known.sort_unstable();
        assert_eq!(keys, known);
    }

    #[test]
    fn a_session_lasts_its_age_under_its_own_key() {
        let made = Session {
            sha256: "a".repeat(64),
            key_sha256: "k".into(),
            made_at_ms: 1_000,
        };
        assert!(made.live("k", 1_000));
        assert!(made.live("k", 1_000 + SESSION_MAX_AGE_MS - 1));
        assert!(!made.live("k", 1_000 + SESSION_MAX_AGE_MS));
        assert!(!made.live("other", 1_000));
        assert!(!made.live("k", 999));
        assert_eq!(SESSION_MAX_AGE_MS, 14 * 86_400_000);
    }

    #[test]
    fn a_past_moment_is_a_record_that_exists() {
        assert_eq!(past_moment(1, Some(10)), Ok(1));
        assert_eq!(past_moment(10, Some(10)), Ok(10));
        assert!(past_moment(0, Some(10)).is_err());
        assert!(
            past_moment(11, Some(10))
                .unwrap_err()
                .contains("no record 11")
        );
        // Before the ledger has been read, the service is the one to say.
        assert_eq!(past_moment(5, None), Ok(5));
    }

    #[test]
    fn counts_ticks_overall_and_by_section() {
        let text = "# Title\n\n## One\n- [x] a\n- [ ] b\n  - [X] nested\n\n## Two\n* [ ] c\n";
        let (boxes, sections) = parse_roadmap(text);
        assert_eq!(
            boxes,
            Boxes {
                ticked: 2,
                total: 4,
                percent: 50
            }
        );
        assert_eq!(sections.len(), 2);
        assert_eq!((sections[0].ticked, sections[0].total), (2, 3));
        assert_eq!(sections[1].name, "Two");
    }

    #[test]
    fn ignores_examples_in_code_fences_and_things_that_only_look_like_boxes() {
        let text = "```markdown\n- [x] example\n```\n- [link](url)\n- [] no\nnot - [x] a box\n- [ ] real\n";
        let (boxes, _) = parse_roadmap(text);
        assert_eq!((boxes.ticked, boxes.total), (0, 1));
    }

    #[test]
    fn an_unfinished_roadmap_never_rounds_up_to_100() {
        let text = format!("{}- [ ] last\n", "- [x] done\n".repeat(999));
        assert_eq!(parse_roadmap(&text).0.percent, 99);
    }

    #[test]
    fn an_empty_roadmap_has_no_percentage_to_divide() {
        assert_eq!(parse_roadmap("# nothing").0, Boxes::default());
    }

    #[test]
    fn stories_come_from_the_same_boxes_the_counts_use() {
        let text = "## Open\n- [ ] **RAL-43: Give each project an info page.** Requested…\n\
                    ```\n- [x] **RAL-9: An example.**\n```\n\
                    ## Done\n- [x] **RAL-1: Keep a ledger.** Done when…\n- [x] plain words, no id\n\
                    - [ ] **RALLY-2: Another prefix.**\n";
        let stories = parse_stories(text, "RAL");
        assert_eq!(stories.len() as u32, parse_roadmap(text).0.total);
        assert_eq!(stories[0].id.as_deref(), Some("RAL-43"));
        assert_eq!(stories[0].title, "Give each project an info page");
        assert_eq!(
            (stories[0].ticked, stories[0].section.as_str()),
            (false, "Open")
        );
        assert_eq!(
            (stories[1].id.as_deref(), stories[1].ticked),
            (Some("RAL-1"), true)
        );
        assert_eq!(
            (stories[2].id.as_deref(), stories[2].title.as_str()),
            (None, "plain words, no id")
        );
        assert_eq!(
            stories[3].id, None,
            "another project's prefix isn't this one's id"
        );
        let long = format!("- [ ] {}\n", "x".repeat(5000));
        assert_eq!(
            parse_stories(&long, "RAL")[0].title.chars().count(),
            MAX_TITLE_CHARS
        );
    }

    #[test]
    fn only_a_dated_day_file_is_a_summary_and_the_latest_wins() {
        let names: Vec<String> = [
            "2026-11-02.md",
            "2026-11-03.md",
            "notes.md",
            "2026-11-04.md.bak",
            "2026-1-05.md",
            "9999-99-99.txt",
            "../2026-12-01.md",
            "2026-11-03-extra.md",
        ]
        .map(str::to_owned)
        .to_vec();
        assert_eq!(latest_summary(&names).as_deref(), Some("2026-11-03.md"));
        assert_eq!(latest_summary(&["README.md".to_owned()]), None);
    }

    #[test]
    fn blame_keeps_each_range_s_lines_and_date_only() {
        let value = json!([
            {"startingLine": 1, "endingLine": 3, "commit": {"committedDate": "2026-10-29T08:00:00Z", "message": "secret"}},
            {"startingLine": 4, "endingLine": 4, "commit": {"committedDate": "<script>"}},
            {"startingLine": "5", "endingLine": 5, "commit": {"committedDate": "2026-10-30T08:00:00Z"}},
            {"startingLine": 7, "endingLine": 6, "commit": {"committedDate": "2026-10-30T08:00:00Z"}},
        ]);
        assert_eq!(shape_blame(&value), vec![(1, 3, "2026-10-29".to_owned())]);
        assert!(shape_blame(&json!({"not": "a list"})).is_empty());
    }

    #[test]
    fn ticked_lines_take_the_date_of_the_range_holding_them() {
        let text = "## Open\n- [ ] **RAL-1: Open.**\n- [x] **RAL-2: Ticked.**\n\n```\n- [x] **RAL-9: An example.**\n```\n- [x] **RAL-3: Also ticked.**\n";
        let mut stories = parse_stories(text, "RAL");
        assert_eq!(stories.len(), 3, "the fenced example isn't a story");
        let ranges = vec![
            (1, 3, "2026-10-29".to_owned()),
            (4, 7, "2026-10-30".to_owned()),
            (8, 8, "2026-11-01".to_owned()),
        ];
        date_stories(&mut stories, &ranges);
        let dates: Vec<_> = stories.iter().map(|s| s.last_changed.as_deref()).collect();
        assert_eq!(dates, [None, Some("2026-10-29"), Some("2026-11-01")]);
        // A line no range covers stays undated.
        let mut stories = parse_stories(text, "RAL");
        date_stories(&mut stories, &[(1, 2, "2026-10-29".to_owned())]);
        assert!(stories.iter().all(|s| s.last_changed.is_none()));
    }

    #[test]
    fn merged_prs_keep_three_fields_newest_first() {
        let value = json!([
            {"number": 1, "title": "older", "mergedAt": "2026-11-02T10:00:00Z", "author": {"login": "x"}},
            {"number": 2, "title": "newer", "mergedAt": "2026-11-03T10:00:00Z", "body": "secret"},
            {"number": "bad", "title": "skipped", "mergedAt": "2026-11-03T11:00:00Z"},
        ]);
        let shaped = shape_merged(&value);
        assert_eq!(
            shaped,
            json!([
                {"number": 2, "title": "newer", "merged_at": "2026-11-03T10:00:00Z"},
                {"number": 1, "title": "older", "merged_at": "2026-11-02T10:00:00Z"},
            ])
        );
        assert_eq!(shape_merged(&json!("nope")), json!([]));
    }

    #[test]
    fn verified_comes_only_from_the_ledger() {
        let none = json!({"available": false});
        assert_eq!(verified_for("RAL", &none)["available"], false);

        let ledger = json!({"stories": {
            "RAL-1": {"state": "verified"},
            "RAL-2": {"state": "in_review"},
            "RALLY-3": {"state": "verified"},
            "MUS-1": {"state": "verified"},
        }});
        let figure = verified_for("RAL", &ledger);
        assert_eq!(figure["verified"], 1);
        assert_eq!(figure["in_review"], 1);
        assert_eq!(figure["sent_back"], 0);
        assert_eq!(figure["tracked"], 2);
        assert_eq!(verified_for("CAT", &ledger)["available"], false);
    }

    #[test]
    fn the_backup_status_says_how_old_the_backup_is_and_when_that_is_overdue() {
        use crate::backup::Saved;
        let saved = |at_ms| {
            Ok(Some(Saved {
                seq: 7,
                hash: "x".into(),
                at_ms,
            }))
        };
        let hour = 3_600_000;
        let fresh = backup_status(saved(10 * hour), 10 * hour + hour / 2, 1.0);
        assert_eq!(fresh["watched"], true);
        assert_eq!(fresh["available"], true);
        assert_eq!(fresh["seq"], 7);
        assert_eq!(fresh["overdue"], false);
        assert_eq!(fresh["age_hours"], 0.5);
        let overdue = backup_status(saved(10 * hour), 12 * hour, 1.0);
        assert_eq!(overdue["overdue"], true);
        assert_eq!(overdue["age_hours"], 2.0);
        // A head from the future counts as now, not as negative age.
        let ahead = backup_status(saved(12 * hour), 10 * hour, 1.0);
        assert_eq!(ahead["age_hours"], 0.0);
        let none = backup_status(Ok(None), 0, 1.0);
        assert_eq!(none["available"], false);
        assert_eq!(none["overdue"], true);
        let damaged = backup_status(Err("torn".into()), 0, 1.0);
        assert_eq!(damaged["overdue"], true);
        assert!(damaged["reason"].as_str().unwrap().contains("torn"));
    }

    /// RAL-81: a roadmap with no checkboxes takes its progress from the ledger's states; one with
    /// boxes, or not yet read, or with nothing in the ledger, doesn't.
    #[test]
    fn a_roadmap_without_boxes_takes_its_progress_from_the_ledger() {
        let ledger = json!({
            "available": true, "as_of": 40,
            "stories": {
                "DSM-1": {"state": "verified"}, "DSM-2": {"state": "verified"},
                "DSM-3": {"state": "in_review"}, "DSM-4": {"state": "claimed"},
                "RAL-1": {"state": "verified"},
            },
            "blockers": [],
        });
        let table = "| ID | Story |\n|---|---|\n| DSM-1 | one |\n";
        let (boxes, _) = parse_roadmap(table);
        assert_eq!(boxes.total, 0);
        let roadmap =
            json!({"boxes": boxes, "stories": parse_stories(table, "DSM"), "read_at_ms": 1});
        let value = progress("DSM", &roadmap, &ledger);
        assert_eq!(
            value["from_ledger"],
            json!({"kind": "verified", "as_of": 40, "verified": 2, "in_review": 1, "sent_back": 0,
                "tracked": 4, "percent": 50})
        );
        assert_eq!(value["states"]["in_review"], 1);

        // Boxes, even none ticked, are the roadmap's own progress.
        let boxed = "- [ ] **DSM-1: one.**\n";
        let roadmap =
            json!({"boxes": parse_roadmap(boxed).0, "stories": parse_stories(boxed, "DSM")});
        assert!(progress("DSM", &roadmap, &ledger)["from_ledger"].is_null());
        // A roadmap not read yet has no boxes to judge, and a prefix the ledger doesn't track has
        // nothing to count.
        assert!(progress("DSM", &json!({}), &ledger)["from_ledger"].is_null());
        let unread = json!({"boxes": boxes, "stories": [], "read_at_ms": 1});
        assert!(progress("CAT", &unread, &ledger)["from_ledger"].is_null());
    }

    #[test]
    fn progress_counts_states_finds_unblocked_ready_stories_and_unverified_ticks() {
        let roadmap = json!({
            "read_at_ms": 7,
            "stories": [
                {"id": "RAL-1", "title": "one", "ticked": true, "last_changed": "2026-11-03"},
                {"id": "RAL-2", "title": "two", "ticked": true},
                {"id": "RAL-3", "title": "three", "ticked": true},
                {"id": "RAL-4", "title": "four", "ticked": false},
                {"id": null, "title": "a note", "ticked": true},
            ],
        });
        let ledger = json!({
            "available": true, "as_of": 30,
            "stories": {
                "RAL-1": {"state": "verified"}, "RAL-2": {"state": "in_review"},
                "RAL-4": {"state": "ready"}, "RAL-5": {"state": "ready"}, "RAL-6": {"state": "ready"},
                "MUS-1": {"state": "ready"},
            },
            "blockers": [
                {"seq": 10, "team": "rally", "story": "RAL-5", "note": "a", "chain": [12]},
                {"seq": 11, "team": "rally", "story": "RAL-6", "note": "b", "chain": [12]},
                {"seq": 12, "team": "muster", "story": "MUS-44", "note": "c", "chain": []},
                {"seq": 13, "team": "rally", "note": "team-wide", "chain": []},
            ],
        });
        let value = progress("RAL", &roadmap, &ledger);
        assert_eq!(value["roadmap"]["available"], true);
        assert_eq!(value["tracked"], 5);
        assert_eq!(value["states"]["ready"], 3);
        assert_eq!(value["states"]["verified"], 1);
        assert_eq!(value["states"]["claimed"], 0);
        assert_eq!(value["ready_unblocked"], json!(["RAL-4"]));
        // 12 holds up both RAL-5 and RAL-6 through their chains, so it comes first.
        assert_eq!(value["top_blockers"][0]["blocker"], 12);
        assert_eq!(
            value["top_blockers"][0]["holds_up"],
            json!(["RAL-5", "RAL-6"])
        );
        assert_eq!(value["top_blockers"].as_array().unwrap().len(), 3);
        let ticks = value["ticks_without_verified"].as_array().unwrap();
        let ids: Vec<&str> = ticks.iter().map(|t| t["id"].as_str().unwrap()).collect();
        assert_eq!(ids, ["RAL-2", "RAL-3"]);
        assert_eq!(ticks[0]["ledger_state"], "in_review");
        assert!(
            ticks[1]["ledger_state"].is_null(),
            "not in the ledger at all"
        );
        // Nothing compares this roadmap with another.
        for key in value.as_object().unwrap().keys() {
            assert!(
                !["rank", "score", "compare", "share"]
                    .iter()
                    .any(|w| key.contains(w)),
                "{key}"
            );
        }
    }

    #[test]
    fn a_roadmap_that_vanished_keeps_its_last_reading_and_says_so() {
        let read = json!({"stories": [{"id": "A-1"}], "read_at_ms": 3});
        assert!(was_read(Some(&read)));
        let row = gone(&read, "o/a has no r.md at 0123456".into());
        assert_eq!(row["error"], "o/a has no r.md at 0123456");
        assert_eq!(row["stories"][0]["id"], "A-1");
        assert_eq!(row["read_at_ms"], 3, "its age still shows");
        assert!(row.get("no_roadmap").is_none());
        // Still gone at the next refresh: it goes on warning.
        assert!(was_read(Some(&row)));
        // One never read, or read and found absent, has nothing to keep.
        assert!(!was_read(None));
        assert!(!was_read(Some(
            &json!({"no_roadmap": "o/a has no r.md at 0123456"})
        )));
        assert!(!was_read(Some(&json!({"error": "timed out"}))));
    }

    #[test]
    fn progress_says_what_couldnt_be_read_rather_than_showing_zeros() {
        let ledger = json!({"available": true, "as_of": 1, "stories": {}});
        let unread = progress("RAL", &json!({"error": "gh failed"}), &ledger);
        assert_eq!(unread["roadmap"]["available"], false);
        assert_eq!(unread["roadmap"]["reason"], "gh failed");
        assert!(unread.get("ticks_without_verified").is_none());
        let stale = progress(
            "RAL",
            &json!({"stories": [], "error": "timed out", "read_at_ms": 3}),
            &ledger,
        );
        assert_eq!(stale["roadmap"]["last_read_failed"], "timed out");
        // RAL-267: no roadmap file isn't a failed read, and the ledger's figure stands in.
        let none = progress(
            "WEB",
            &json!({"no_roadmap": "o/site has no docs/roadmap.md at 0123456", "read_at_ms": 3}),
            &json!({"available": true, "as_of": 1, "stories": {
                "WEB-1": {"state": "verified"}, "WEB-2": {"state": "claimed"}}}),
        );
        assert_eq!(
            none["roadmap"]["none"],
            "o/site has no docs/roadmap.md at 0123456"
        );
        assert!(none["roadmap"].get("reason").is_none(), "{none}");
        assert_eq!(none["from_ledger"]["verified"], 1);
        assert_eq!(none["from_ledger"]["tracked"], 2);
        let no_ledger = progress(
            "RAL",
            &json!({"stories": []}),
            &json!({"available": false, "reason": "down"}),
        );
        assert_eq!(no_ledger["ledger"]["available"], false);
        assert_eq!(no_ledger["ledger"]["reason"], "down");
        assert!(no_ledger.get("states").is_none());
        assert!(no_ledger.get("ticks_without_verified").is_none());
        // A ledger that failed its check carries no stories, so it's not read as empty.
        let failed = progress(
            "RAL",
            &json!({"stories": []}),
            &json!({"available": true, "check": {"ok": false}}),
        );
        assert_eq!(failed["ledger"]["available"], false);
    }

    #[test]
    fn a_local_summary_is_the_newest_day_file_and_says_where_it_came_from() {
        let dir = tempfile::tempdir().unwrap();
        for (name, text) in [
            ("2026-11-03.md", "older"),
            ("2026-11-04.md", "newest"),
            ("notes.md", "not a day"),
            ("2026-11-05.txt", "wrong kind"),
        ] {
            std::fs::write(dir.path().join(name), text).unwrap();
        }
        // A folder named like a day file isn't read as one.
        std::fs::create_dir(dir.path().join("2026-12-31.md")).unwrap();
        let value = read_local_summary(dir.path());
        assert_eq!(value["local"], true);
        assert_eq!(value["text"], "newest");
        assert!(value["file"].as_str().unwrap().ends_with("2026-11-04.md"));
        assert!(value.get("error").is_none());

        let empty = tempfile::tempdir().unwrap();
        let none = read_local_summary(empty.path());
        assert_eq!(none["missing"], true);
        assert!(none.get("text").is_none());

        let gone = read_local_summary(&empty.path().join("not-there"));
        assert!(gone["error"].as_str().unwrap().contains("doesn't exist"));
        assert!(gone.get("text").is_none() && gone.get("missing").is_none());

        std::fs::write(empty.path().join("2026-11-04.md"), [0xff, 0xfe]).unwrap();
        let binary = read_local_summary(empty.path());
        assert!(binary["error"].as_str().unwrap().contains("UTF-8"));
    }

    #[test]
    fn a_local_summary_over_the_cap_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let file = std::fs::File::create(dir.path().join("2026-11-04.md")).unwrap();
        file.set_len(MAX_COMMAND_OUTPUT + 1).unwrap();
        let value = read_local_summary(dir.path());
        assert!(value["error"].as_str().unwrap().contains("MiB"), "{value}");
        assert!(value.get("text").is_none());
    }

    #[test]
    fn local_folders_replace_only_the_summaries_they_name() {
        let projects: Vec<Project> = serde_json::from_str(OUR_PROJECTS).unwrap();
        let team = tempfile::tempdir().unwrap();
        std::fs::write(team.path().join("2026-11-04.md"), "rally's day").unwrap();
        let watch = tempfile::tempdir().unwrap();
        std::fs::write(watch.path().join("2026-11-04.md"), "the muster's day").unwrap();
        let github = json!({"summary": {"missing": true}});
        let mut roadmaps = vec![github.clone(); projects.len()];
        // Without folders nothing changes.
        apply_local_summaries(&projects, &mut roadmaps, &LocalSummaries::default());
        assert!(roadmaps.iter().all(|row| *row == github));
        let local = LocalSummaries {
            by_prefix: [("RAL".to_owned(), team.path().to_owned())].into(),
            watchman: None,
        };
        apply_local_summaries(&projects, &mut roadmaps, &local);
        for (project, row) in projects.iter().zip(&roadmaps) {
            if project.prefix == "RAL" {
                assert_eq!(row["summary"]["text"], "rally's day");
            } else {
                assert_eq!(*row, github, "{} is untouched", project.prefix);
            }
        }
        let writeup = local_writeup(watch.path());
        assert_eq!(writeup["text"], "the muster's day");
        assert!(writeup["written_at_ms"].is_i64());
    }

    /// RAL-133: the projects file is read again only when it changes; a version that can't be
    /// read keeps the list before; and a reload keeps each project's last roadmap reading.
    #[test]
    fn a_changed_projects_file_is_read_again() {
        let dir = std::env::temp_dir().join(format!("rally-projects-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("projects.json");
        let one: Vec<Project> = serde_json::from_str(OUR_PROJECTS).unwrap();
        std::fs::write(&path, serde_json::to_string(&one[..1]).unwrap()).unwrap();
        let (first, seen) = reload_projects(&path, None);
        assert!(
            matches!(first, Reload::Changed(ref p) if p.len() == 1),
            "{first:?}"
        );
        let (again, seen) = reload_projects(&path, seen);
        assert!(matches!(again, Reload::Unchanged), "{again:?}");
        // A newer version, with a project added: its modification time differs.
        let later = seen.unwrap() + Duration::from_secs(2);
        std::fs::write(&path, serde_json::to_string(&one[..2]).unwrap()).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(later)
            .unwrap();
        let (changed, seen) = reload_projects(&path, seen);
        assert!(
            matches!(changed, Reload::Changed(ref p) if p.len() == 2),
            "{changed:?}"
        );
        // A broken version is said, not used.
        std::fs::write(&path, "not json").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(later + Duration::from_secs(2))
            .unwrap();
        let (broken, _) = reload_projects(&path, seen);
        assert!(
            matches!(broken, Reload::Unreadable(ref why) if why.contains("isn't a projects list"))
        );
        std::fs::remove_dir_all(&dir).unwrap();

        // Rows follow their project by prefix; a new project starts empty.
        let rows = vec![json!({"boxes": 1})];
        let remapped = remap_rows(&one[..1], &[one[1].clone(), one[0].clone()], &rows);
        assert_eq!(remapped, vec![json!({}), json!({"boxes": 1})]);
    }

    fn rally_projects() -> Vec<Project> {
        serde_json::from_value(json!([
            {"name": "Rally", "prefix": "RAL", "repo": "o/rally", "path": "r.md", "tick_meaning": "m",
             "team": "rally", "sessions": ["rally"]},
            {"name": "Paradox", "prefix": "PDX", "repo": "o/pdx", "path": "r.md", "tick_meaning": "m"},
            {"name": "catapp", "prefix": "CAT", "repo": "o/cat", "path": "r.md", "tick_meaning": "m"},
        ]))
        .unwrap()
    }

    fn rally_roster(sessions: Value) -> Value {
        json!({"available": true, "sessions": sessions, "read_at_ms": 1})
    }

    #[test]
    fn only_projects_held_by_a_team_on_the_roster_are_in_the_rally() {
        let ledger = json!({"available": true, "teams": {"catapp": {"status": "resting"}}, "stories": {
            "RAL-1": {"state": "claimed", "team": "rally"},
            "DSM-2": {"state": "in_review", "team": "crafty-wolverine"},
            "DSM-3": {"state": "verified", "team": "gone-otter"},
            "CAT-4": {"state": "claimed", "team": "catapp"},
            "PDX-5": {"state": "verified", "team": "pdx"},
            "PDX-6": {"state": "ready"},
        }});
        let roster = rally_roster(json!([
            // The rally team by its listed session project; DiscoSim's team by its nickname.
            {"nickname": "plush-tortoise", "project": "rally"},
            {"nickname": "Crafty-Wolverine ", "project": "Discoteque"},
            // A session whose project happens to be "catapp" isn't the catapp team: nothing lists it.
            {"nickname": "someone", "project": "catapp"},
        ]));
        let rally = current_rally(&rally_projects(), &ledger, &roster);
        assert_eq!(rally["known"], true);
        assert_eq!(rally["prefixes"], json!(["DSM", "RAL"]));
        assert_eq!(rally["active_teams"], json!(["crafty-wolverine", "rally"]));
        assert_eq!(rally["held"]["DSM"][0]["story"], "DSM-2");
        assert!(in_rally(&rally, "RAL"));
        assert!(
            !in_rally(&rally, "PDX"),
            "verified and ready stories hold nothing"
        );
        assert!(
            !in_rally(&rally, "CAT"),
            "a claim by a team not on the roster is left over"
        );
    }

    #[test]
    fn a_verified_story_or_an_empty_roster_puts_nothing_in_the_rally() {
        let ledger = json!({"available": true, "stories": {"RAL-1": {"state": "verified", "team": "rally"}}});
        let on = rally_roster(json!([{"nickname": "x", "project": "rally"}]));
        let rally = current_rally(&rally_projects(), &ledger, &on);
        assert_eq!(rally["prefixes"], json!([]));
        assert!(!in_rally(&rally, "RAL"));
        let held = json!({"available": true, "stories": {"RAL-1": {"state": "sent_back", "team": "rally"}}});
        let empty = current_rally(&rally_projects(), &held, &rally_roster(json!([])));
        assert!(!in_rally(&empty, "RAL"), "no one on the roster holds it");
        assert!(in_rally(
            &current_rally(&rally_projects(), &held, &on),
            "RAL"
        ));
    }

    /// RAL-108: who's in a rally is the sessions listed when it opened, and nobody else unless
    /// specified; a listed session restarted under a new nickname continues as its successor.
    #[test]
    fn only_a_listed_sessions_restart_joins_the_rally() {
        let span = |first: u64, last: u64, credential: &str| json!({"first": first, "last": last, "credentials": [credential]});
        let open = json!({"seq": 914, "name": "x", "projects": ["RAL"],
        "teams": ["frank-crocodile", "plush-tortoise"],
        "recorded_as": {
            "watchman": {
                "frank-crocodile": span(915, 920, "murph"),
                // The restart: recorded for the same team after frank-crocodile's last record.
                "mellow-weevil": span(925, 990, "murph"),
                // Later still, but mellow-weevil was first, so it's the successor.
                "late-lark": span(995, 995, "murph"),
            },
            "rally": {
                "plush-tortoise": span(916, 1000, "murph"),
                // Started later and recording for `rally`, while plush-tortoise is still open.
                "cobalt-glen": span(1001, 1002, "murph"),
            },
        }});
        let roster: BTreeSet<String> = [
            "mellow-weevil",
            "plush-tortoise",
            "cobalt-glen",
            "late-lark",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let Members {
            names: members,
            successions,
            ..
        } = rally_members(&open, Some(&roster));
        assert_eq!(
            members.iter().map(String::as_str).collect::<Vec<_>>(),
            ["frank-crocodile", "mellow-weevil", "plush-tortoise"]
        );
        assert_eq!(
            successions,
            [Succession {
                name: "mellow-weevil".into(),
                succeeds: "frank-crocodile".into(),
                team: Some("watchman".into()),
                confirmed: false,
            }]
        );
        // While the listed name is still on the roster, it hasn't restarted: nobody succeeds it.
        let mut both = roster.clone();
        both.insert("frank-crocodile".into());
        assert_eq!(rally_members(&open, Some(&both)).names.len(), 2);
        // Without a roster, nobody is known to have stopped.
        assert_eq!(rally_members(&open, None).names.len(), 2);
        // Another machine's credential isn't the operator's session restarting.
        let mut other = open.clone();
        other["recorded_as"]["watchman"]["mellow-weevil"] = span(925, 990, "elsewhere");
        other["recorded_as"]["watchman"]["late-lark"] = span(995, 995, "elsewhere");
        assert_eq!(rally_members(&other, Some(&roster)).names.len(), 2);
        // A successor that restarts in turn has its own successor.
        let mut again = open.clone();
        again["recorded_as"]["watchman"]["late-lark"] = span(995, 999, "murph");
        let roster_after: BTreeSet<String> = ["late-lark", "plush-tortoise"]
            .into_iter()
            .map(String::from)
            .collect();
        let members = rally_members(&again, Some(&roster_after)).names;
        assert!(members.contains("late-lark") && members.contains("mellow-weevil"));
        // The board: the listed nicknames unchanged, the successor named beside its listed one.
        let shaped = rally_roster(json!([
            {"nickname": "mellow-weevil", "project": "Caster"},
            {"nickname": "plush-tortoise", "project": "rally"},
            {"nickname": "cobalt-glen", "project": "src"},
        ]));
        let rally = opened_rally(&open, &shaped);
        assert_eq!(rally["teams"], json!(["frank-crocodile", "plush-tortoise"]));
        assert_eq!(
            rally["successors"],
            json!([{"name": "mellow-weevil", "succeeds": "frank-crocodile", "team": "watchman",
                     "confirmed": false}])
        );
        let in_rally = rally["members"].as_array().unwrap();
        assert!(!in_rally.contains(&json!("cobalt-glen")));
        let active = rally["active_teams"].as_array().unwrap();
        for team in ["watchman", "rally", "caster"] {
            assert!(active.contains(&json!(team)), "{team}");
        }
        assert!(
            !active.contains(&json!("src")),
            "cobalt-glen's project isn't brought in"
        );
    }

    /// RAL-110: the operator or watchman specifies sessions: an add is in, a removal is out
    /// whatever would take it in, the latest record decides, and a confirmed restart stops
    /// another being guessed for the same session.
    #[test]
    fn the_operator_adds_removes_and_confirms_sessions() {
        let span =
            |first: u64, last: u64| json!({"first": first, "last": last, "credentials": ["murph"]});
        let entry = |session: &str, remove: bool, succeeds: Option<&str>| {
            let mut e = json!({"session": session, "remove": remove, "note": "x"});
            if let Some(of) = succeeds {
                e["succeeds"] = json!(of);
            }
            e
        };
        let mut open = json!({"seq": 914, "name": "x", "projects": ["RAL"],
        "teams": ["frank-crocodile", "plush-tortoise"],
        "recorded_as": {"watchman": {
            "frank-crocodile": span(915, 920),
            "late-lark": span(925, 930),
        }},
        "sessions": [
            // Added outright: in, though nothing ties it to a listed session.
            entry("cobalt-glen", false, None),
            // A listed session removed, then added back: the latest decides.
            entry("plush-tortoise", true, None),
            entry("plush-tortoise", false, None),
            // Confirmed as frank-crocodile's restart, so late-lark isn't guessed for it.
            entry("mellow-weevil", false, Some("frank-crocodile")),
            entry("wise-leopard", true, None),
        ]});
        let roster: BTreeSet<String> = ["mellow-weevil", "plush-tortoise", "late-lark"]
            .into_iter()
            .map(String::from)
            .collect();
        let members = rally_members(&open, Some(&roster));
        assert_eq!(
            members.names.iter().map(String::as_str).collect::<Vec<_>>(),
            [
                "cobalt-glen",
                "frank-crocodile",
                "mellow-weevil",
                "plush-tortoise"
            ]
        );
        assert_eq!(
            members.successions,
            [Succession {
                name: "mellow-weevil".into(),
                succeeds: "frank-crocodile".into(),
                team: None,
                confirmed: true,
            }]
        );
        assert_eq!(members.removed.iter().collect::<Vec<_>>(), ["wise-leopard"]);
        // Without the confirmation, late-lark is guessed, and shown unconfirmed.
        open["sessions"].as_array_mut().unwrap().remove(3);
        let guessed = rally_members(&open, Some(&roster));
        assert!(guessed.names.contains("late-lark"));
        assert!(!guessed.successions[0].confirmed);
        // A removal takes a guessed restart out, and a listed session too.
        open["sessions"].as_array_mut().unwrap().extend([
            entry("late-lark", true, None),
            entry("frank-crocodile", true, None),
        ]);
        let removed = rally_members(&open, Some(&roster));
        assert!(!removed.names.contains("late-lark") && !removed.names.contains("frank-crocodile"));
        // Specified sessions count without a roster; guesses don't.
        let unread = rally_members(&open, None);
        assert!(unread.names.contains("cobalt-glen") && unread.successions.is_empty());
        // The board shows the removal, so the page leaves that session out.
        let rally = opened_rally(&open, &rally_roster(json!([])));
        assert!(
            rally["removed"]
                .as_array()
                .unwrap()
                .contains(&json!("frank-crocodile"))
        );
        assert_eq!(rally["sessions_changed"].as_array().unwrap().len(), 6);
    }

    #[test]
    fn an_opened_rally_decides_the_board_and_closed_ones_are_kept_as_past() {
        let ledger = json!({"available": true, "stories": {
            "DSM-2": {"state": "claimed", "team": "crafty-wolverine", "last": 3},
        }, "rallies": {
            "open": {"seq": 40, "at_ms": 9, "name": "Friday", "projects": ["MUS", "RAL", "MAR"],
                     "teams": ["plush-tortoise", "Wise-Leopard"], "source": {"declared_name": "w"}},
            "rallies": [
                {"seq": 40, "name": "Friday", "projects": ["MUS", "RAL", "MAR"]},
                {"seq": 10, "name": "DiscoSim", "projects": ["DSM"],
                 "closed": {"seq": 39, "at_ms": 8, "note": "stood down"}},
            ],
        }});
        let roster = rally_roster(json!([
            {"nickname": "plush-tortoise", "project": "rally"},
            {"nickname": "crafty-wolverine", "project": "Discoteque"},
        ]));
        let rally = current_rally(&rally_projects(), &ledger, &roster);
        assert_eq!(rally["opened"], true);
        assert_eq!(rally["since_seq"], 40);
        assert_eq!(rally["prefixes"], json!(["MUS", "RAL", "MAR"]));
        // A listed session brings its project's team; a held story elsewhere brings nothing.
        assert_eq!(
            rally["active_teams"],
            json!(["plush-tortoise", "rally", "wise-leopard"])
        );
        assert!(in_rally(&rally, "RAL") && in_rally(&rally, "MAR"));
        assert!(!in_rally(&rally, "DSM") && !in_rally(&rally, "PDX"));
        assert_eq!(rally["past"][0]["name"], "DiscoSim");
        assert_eq!(rally["past"][0]["closed_seq"], 39);
        // Without the service's rallies (older than RAL-76), it falls back and says why.
        let older = json!({"available": true, "stories": {},
                           "rallies": {"available": false, "older_service": true, "reason": "404"}});
        let rally = current_rally(&rally_projects(), &older, &roster);
        assert!(rally.get("opened").is_none());
        assert_eq!(rally["rallies_unavailable"], "404");
        assert!(rally.get("rallies_error").is_none());
        // Any other failure isn't taken for an older service (RAL-77).
        for reason in [
            "refused (401): that isn't a token",
            "the service couldn't be reached",
        ] {
            let failed = json!({"available": true, "stories": {},
                                "rallies": {"available": false, "older_service": false, "reason": reason}});
            let rally = current_rally(&rally_projects(), &failed, &roster);
            assert!(rally.get("rallies_unavailable").is_none(), "{rally}");
            assert_eq!(rally["rallies_error"], reason);
        }
    }

    /// RAL-77: a past rally opens as its own board, as the ledger stood when it closed.
    #[test]
    fn a_past_rally_is_its_own_board_as_it_stood_when_it_closed() {
        let ledger = json!({"rallies": {"rallies": [
            {"seq": 40, "name": "Friday", "projects": ["RAL"]},
            {"seq": 10, "at_ms": 1, "name": "DiscoSim", "projects": ["DSM"], "teams": ["crafty-wolverine"],
             "source": {"declared_name": "frank-crocodile"},
             "closed": {"seq": 39, "at_ms": 8, "note": "stood down",
                        "source": {"declared_name": "frank-crocodile"}}},
        ]}});
        assert!(
            closed_rally(&ledger, 40)
                .unwrap_err()
                .contains("still open")
        );
        assert!(closed_rally(&ledger, 11).unwrap_err().contains("no rally"));
        let record = closed_rally(&ledger, 10).unwrap();
        // The ledger at record 39, the close.
        let then = json!({"stories": {
            "DSM-22": {"state": "claimed", "team": "crafty-wolverine", "last": 30},
            "DSM-48": {"state": "verified", "team": "silken-birch", "last": 20},
            "DSM-1": {"state": "verified", "team": "old-team", "last": 5},
            "RAL-9": {"state": "claimed", "team": "rally", "last": 25},
        }, "teams": {
            "crafty-wolverine": {"status": "working"},
            "silken-birch": {"status": "resting"},
            "old-team": {"status": "resting"},
            "rally": {"status": "working"},
        }});
        let rally = past_board(&record, &then);
        assert_eq!(rally["name"], "DiscoSim");
        assert_eq!(rally["closed"], true);
        assert_eq!(rally["opened"], false);
        assert_eq!(rally["closed_seq"], 39);
        assert_eq!(rally["note"], "stood down");
        assert_eq!(rally["closed_by"], "frank-crocodile");
        // Its project's stories recorded while it was open or held then; not before, not others.
        let mut stories: Vec<&str> = rally["board"]["stories"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        stories.sort_unstable();
        assert_eq!(stories, ["DSM-22", "DSM-48"]);
        // The team it named, and the team holding one of its stories then.
        let mut teams: Vec<&str> = rally["board"]["teams"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        teams.sort_unstable();
        assert_eq!(teams, ["crafty-wolverine", "silken-birch"]);
    }

    /// RAL-104: the open rally's events, newest first with who declared them; a past rally keeps
    /// its own, and an old rally's never show on the new one.
    #[test]
    fn a_rallys_events_show_on_its_own_board_newest_first() {
        let event = |seq: u64, headline: &str, backing: Value| {
            json!({"seq": seq, "at_ms": seq * 10, "kind": "declared", "headline": headline,
                   "severity": "incident", "backing": backing,
                   "source": {"credential": "secret-cred", "declared_name": "mellow-weevil"}})
        };
        let old = json!({"seq": 10, "at_ms": 1, "name": "earlier", "projects": ["RAL"],
                         "events": [event(12, "old one", json!(["record 11"]))],
                         "closed": {"seq": 20, "at_ms": 2, "note": "done"}});
        let open = json!({"seq": 30, "at_ms": 3, "name": "later", "projects": ["RAL"],
                          "events": [event(31, "first", json!([])),
                                     event(33, "second", json!(["Castor-o7/rally#170"]))]});
        let ledger = json!({"available": true, "stories": {}, "rallies": {
            "open": open, "rallies": [open, old],
        }});
        let rally = current_rally(&rally_projects(), &ledger, &json!({}));
        let events = rally["events"].as_array().unwrap();
        let headlines: Vec<&str> = events
            .iter()
            .filter_map(|e| e["headline"].as_str())
            .collect();
        assert_eq!(
            headlines,
            ["second", "first"],
            "newest first, and not the old rally's"
        );
        assert_eq!(events[0]["by"], "mellow-weevil");
        assert_eq!(events[0]["kind"], "declared");
        assert_eq!(events[1]["backing"], json!([]));
        assert!(!rally.to_string().contains("secret-cred"), "no credential");
        // The past rally's own board has its own events.
        let past = past_board(&closed_rally(&ledger, 10).unwrap(), &json!({}));
        assert_eq!(past["events"][0]["headline"], "old one");
        assert_eq!(past["events"].as_array().unwrap().len(), 1);
    }

    /// RAL-109: a file name goes into the commit-time read's query as one value.
    #[test]
    fn a_file_name_is_one_query_value() {
        assert_eq!(
            query_value("docs/muster/watchman/2026-11-06.md"),
            "docs/muster/watchman/2026-11-06.md"
        );
        assert_eq!(
            query_value("a b&sha=evil#x+%.md"),
            "a%20b%26sha%3Devil%23x%2B%25.md"
        );
        assert_eq!(query_value("é"), "%C3%A9");
    }

    /// RAL-104: a writeup is the open rally's only if it was written after the rally opened, so a
    /// second rally opened the same day doesn't inherit the first one's.
    #[test]
    fn a_writeup_belongs_to_the_open_rally_only_if_written_after_it_opened() {
        let rally = |opened_at_ms: i64| json!({"opened": true, "opened_at_ms": opened_at_ms});
        // Both the same day: the writeup was written at 10:00, the second rally opened at 15:00.
        let morning = 1_794_000_000_000_i64;
        let afternoon = morning + 5 * 3_600_000;
        let file = "docs/muster/watchman/2026-11-06.md";
        let summary = |written: Option<i64>| {
            let mut value = json!({"file": file, "text": "the day so far"});
            if let Some(ms) = written {
                value["written_at_ms"] = json!(ms);
            }
            value
        };
        assert_eq!(
            writeup_for_rally(&summary(Some(morning)), &rally(afternoon)),
            Some("before_it_opened")
        );
        assert_eq!(
            writeup_for_rally(&summary(Some(afternoon + 1)), &rally(afternoon)),
            Some("this_rally")
        );
        // A time that couldn't be read isn't guessed from the file's name.
        assert_eq!(
            writeup_for_rally(&summary(None), &rally(afternoon)),
            Some("time_unknown")
        );
        assert_eq!(
            writeup_for_rally(&json!({"missing": true}), &rally(afternoon)),
            Some("none")
        );
        // With no rally open, there's nothing to decide.
        assert_eq!(
            writeup_for_rally(&summary(Some(morning)), &json!({"known": true})),
            None
        );
        // The time comes from the reader, or why it couldn't.
        let read = with_written_at(json!({"file": file}), |f| {
            assert_eq!(f, file);
            Ok(morning)
        });
        assert_eq!(read["written_at_ms"], morning);
        let failed = with_written_at(json!({"file": file}), |_| Err("gh: offline".into()));
        assert_eq!(failed["written_at_error"], "gh: offline");
        let none = with_written_at(json!({"missing": true}), |_| unreachable!());
        assert!(none.get("written_at_error").is_none());
    }

    #[test]
    fn a_story_with_a_part_in_review_stays_on_the_board() {
        // Released while part 2 waits for its read: the part keeps it held (RAL-79).
        let ledger = json!({"stories": {
            "RAL-79": {"state": "ready", "team": "rally", "last": 10, "parts_in_review": [2]},
            "RAL-5": {"state": "verified", "team": "rally", "last": 50, "parts": "2/2 verified"},
        }, "teams": {"rally": {"seq": 3}}});
        let rally = json!({"since_seq": 105, "prefixes": ["RAL"], "active_teams": ["rally"]});
        assert_eq!(board(&rally, &ledger)["stories"], json!(["RAL-79"]));
    }

    #[test]
    fn stories_planned_before_a_rally_opens_are_on_its_board() {
        let mut ledger = json!({"stories": {
            "APP-1": {"state": "ready", "first": 1, "last": 1},
            "APP-2": {"state": "ready", "first": 2, "last": 2},
            "WEB-1": {"state": "ready", "first": 3, "last": 3},
        }, "teams": {}, "rallies": {"rallies": [{"projects": ["APP"], "seq": 5, "closed": null}]}});
        let rally = json!({"since_seq": 5, "prefixes": ["APP"], "active_teams": []});
        let shown = |rally: &Value, ledger: &Value| open_board(rally, ledger)["stories"].clone();
        assert_eq!(shown(&rally, &ledger), json!(["APP-1", "APP-2"]));
        // As it stood, a past rally's board is what it always was.
        assert_eq!(board(&rally, &ledger)["stories"], json!([]));

        // The next rally: a leftover stays out until it's assigned, even one touched since.
        ledger["rallies"]["rallies"] = json!([
            {"projects": ["APP"], "seq": 30, "closed": null},
            {"projects": ["WEB"], "seq": 24, "closed": {"seq": 28}},
            {"projects": ["APP"], "seq": 5, "closed": {"seq": 20}}]);
        ledger["stories"]["APP-2"]["last"] = json!(22);
        ledger["stories"]["APP-3"] = json!({"state": "ready", "first": 25, "last": 25});
        ledger["stories"]["APP-4"] = json!({"state": "verified", "first": 26, "last": 27});
        let next = json!({"since_seq": 30, "prefixes": ["APP"], "active_teams": []});
        assert_eq!(shown(&next, &ledger), json!(["APP-3"]));
        ledger["stories"]["APP-1"]["last"] = json!(31);
        assert_eq!(shown(&next, &ledger), json!(["APP-1", "APP-3"]));
    }

    #[test]
    fn work_in_flight_when_a_rally_opens_stays_on_its_board() {
        let ledger = json!({"stories": {
            "RAL-80": {"state": "claimed", "team": "rally", "last": 100},
            "MUS-103": {"state": "in_review", "team": "muster", "last": 90},
            "RAL-5": {"state": "verified", "team": "rally", "last": 50},
            "RAL-81": {"state": "ready", "last": 106},
            "DSM-22": {"state": "claimed", "team": "crafty-wolverine", "last": 100},
        }, "teams": {"rally": {"seq": 3}, "muster": {"seq": 4}, "catapp": {"seq": 200}}});
        let rally = json!({"since_seq": 105, "prefixes": ["RAL", "MUS", "MAR"],
                           "active_teams": ["rally", "muster", "plush-tortoise"]});
        let board = board(&rally, &ledger);
        assert_eq!(board["stories"], json!(["MUS-103", "RAL-80", "RAL-81"]));
        assert_eq!(
            board["teams"],
            json!(["muster", "rally"]),
            "listed teams stay, whatever their age"
        );
    }

    #[test]
    fn without_a_roster_or_a_ledger_every_project_is_shown() {
        let ledger = json!({"available": true, "stories": {}});
        let unread = json!({"available": false, "reason": "still reading it."});
        for rally in [
            current_rally(&rally_projects(), &ledger, &unread),
            current_rally(&rally_projects(), &unread, &rally_roster(json!([]))),
        ] {
            assert_eq!(rally["known"], false);
            assert!(
                rally["reason"]
                    .as_str()
                    .unwrap()
                    .contains("every project is shown")
            );
            assert!(in_rally(&rally, "PDX") && in_rally(&rally, "RAL"));
        }
    }

    #[test]
    fn the_roster_keeps_only_what_the_page_shows() {
        let roster = json!({"sessions": [{
            "wake": "waiting",
            "nickname": "x",
            "observed": {"waiting": true},
            "attested": {"machine": "a1", "operator": "someone@example.com"},
            "declared": {"project": "rally", "current_task": "RAL-1",
                         "activity": "busy", "last_activity_at": 5, "cwd": "/secret"},
        }]});
        let shaped = shape_roster(&roster, 9);
        let text = shaped.to_string();
        // The directory is shown (RAL-99); the operator's address still isn't.
        assert_eq!(shaped["sessions"][0]["cwd"], "/secret");
        assert!(!text.contains("example.com"), "{text}");
        assert_eq!(shaped["sessions"][0]["machine"], "a1");
        assert_eq!(shaped["sessions"][0]["nickname"], "x");
        assert_eq!(shaped["sessions"][0]["wake_label"], "observed");
        let declared_wake = json!({"sessions": [{"wake": "channel", "declared": {}}]});
        assert_eq!(
            shape_roster(&declared_wake, 9)["sessions"][0]["wake_label"],
            "declared"
        );
        assert_eq!(shaped["sessions"][0]["current_task"], "RAL-1");
        assert_eq!(shape_roster(&json!("nope"), 9)["available"], false);
    }

    /// `muster-shim roster` as Muster prints it: attested, declared and observed (MUS-44).
    fn muster_roster() -> Value {
        json!({"read_at": 100, "sessions": [{
            "session_id": "s1",
            "nickname": "plush-tortoise",
            "wake": "waiting",
            "attested": {"machine": "Murph", "operator": "someone@example.com"},
            "declared": {"project": "rally", "activity": "busy", "connected_at": 10,
                         "last_activity_at": 50, "last_tool": "send_message", "last_tool_at": 40,
                         "current_task": "RAL-116", "current_task_at": 30},
            "observed": {"bound_to_connection": true, "waiting": true, "waiting_until": 900},
        }]})
    }

    /// `marshal-shim roster` as Marshal prints it: declared and recorded, with the machine and
    /// operator declared, and no `current_task_at`.
    fn marshal_roster() -> Value {
        json!({"read_at": 100, "sessions": [{
            "session_id": "s2",
            "nickname": "wise-leopard",
            "wake": "channel",
            "recorded": {"bound_to_connection": false, "waiting": false, "waiting_until": null},
            "declared": {"machine": "Murph", "operator": "someone@example.com",
                         "project": "marshal", "activity": "idle", "connected_at": 11,
                         "last_activity_at": 51, "last_tool": "Bash", "last_tool_at": 41,
                         "current_task": "MAR-16"},
        }]})
    }

    /// RAL-124: when a session's activity last changed is carried from either roster when the shim
    /// declares it (MAR-58), and left blank, never taken from the last tool or prompt, when it doesn't.
    #[test]
    fn activity_at_is_carried_when_declared_and_never_guessed() {
        for (name, roster) in [("muster", muster_roster()), ("marshal", marshal_roster())] {
            let shaped = &shape_roster(&roster, 9)["sessions"][0];
            assert!(shaped["activity_at"].is_null(), "{name}: {shaped}");
            assert!(!shaped["last_activity_at"].is_null(), "{name}");
            let mut declaring = roster.clone();
            declaring["sessions"][0]["declared"]["activity_at"] = json!(45);
            let shaped = &shape_roster(&declaring, 9)["sessions"][0];
            assert_eq!(shaped["activity_at"], 45, "{name}: {shaped}");
            assert_eq!(
                shaped["activity"],
                roster["sessions"][0]["declared"]["activity"]
            );
        }
    }

    #[test]
    fn each_roster_keeps_its_own_labels_and_ages() {
        // Muster's: the machine attested, the wait and connection observed.
        let muster = &shape_roster(&muster_roster(), 9)["sessions"][0];
        assert_eq!(muster["machine"], "Murph");
        assert_eq!(muster["machine_label"], "attested");
        assert_eq!(muster["wake_label"], "observed");
        assert_eq!(
            muster["connection"],
            json!({"label": "observed", "bound_to_connection": true, "waiting": true,
                   "waiting_until": 900})
        );
        assert_eq!(
            (
                &muster["connected_at"],
                &muster["last_tool_at"],
                &muster["current_task_at"]
            ),
            (&json!(10), &json!(40), &json!(30))
        );
        // Marshal's: the machine declared, the connection recorded, and a wake it didn't record
        // is declared.
        let marshal = &shape_roster(&marshal_roster(), 9)["sessions"][0];
        assert_eq!(marshal["machine"], "Murph");
        assert_eq!(marshal["machine_label"], "declared");
        assert_eq!(marshal["wake_label"], "declared");
        assert_eq!(marshal["connection"]["label"], "recorded");
        assert_eq!(marshal["connection"]["bound_to_connection"], false);
        assert_eq!(
            (&marshal["connected_at"], &marshal["last_tool_at"]),
            (&json!(11), &json!(41))
        );
        // A time Marshal doesn't report is left blank, not guessed.
        assert!(marshal["current_task_at"].is_null());
        // A wait Marshal recorded is labelled recorded.
        let mut waiting = marshal_roster();
        waiting["sessions"][0]["wake"] = json!("waiting");
        assert_eq!(
            shape_roster(&waiting, 9)["sessions"][0]["wake_label"],
            "recorded"
        );
        // Neither source's operator address is passed on.
        for roster in [muster_roster(), marshal_roster()] {
            let text = shape_roster(&roster, 9).to_string();
            assert!(!text.contains("example.com"), "{text}");
        }
    }

    #[test]
    fn the_roster_is_every_sources_union_and_says_which_were_read() {
        let from = vec!["marshal-shim".to_owned(), "muster-shim".to_owned()];
        let empty_marshal = json!({"read_at": 1, "sessions": []})
            .to_string()
            .into_bytes();
        let ids = |roster: &Value| -> Vec<String> {
            roster["sessions"]
                .as_array()
                .unwrap()
                .iter()
                .map(|s| s["nickname"].as_str().unwrap_or("").to_owned())
                .collect()
        };
        // Marshal's daemon is up with nobody on it: Muster's sessions are still shown (RAL-126).
        let roster = read_roster_with(
            &from,
            &mut RosterMemory::default(),
            0,
            ROSTER_RETRY_EARLIER,
            |command| match command {
                "marshal-shim" => Ok(empty_marshal.clone()),
                _ => Ok(muster_roster().to_string().into_bytes()),
            },
        );
        assert_eq!(roster["available"], true);
        assert_eq!(roster["sources"], json!(["marshal-shim", "muster-shim"]));
        assert_eq!(ids(&roster), ["plush-tortoise"]);
        assert_eq!(roster["sessions"][0]["source"], "muster-shim");
        assert_eq!(roster["passed_over"], json!([]));
        // Both populated: both teams, each naming its source and keeping its own labels.
        let roster = read_roster_with(
            &from,
            &mut RosterMemory::default(),
            0,
            ROSTER_RETRY_EARLIER,
            |command| match command {
                "marshal-shim" => Ok(marshal_roster().to_string().into_bytes()),
                _ => Ok(muster_roster().to_string().into_bytes()),
            },
        );
        assert_eq!(ids(&roster), ["wise-leopard", "plush-tortoise"]);
        assert_eq!(roster["sessions"][0]["source"], "marshal-shim");
        assert_eq!(roster["sessions"][0]["machine_label"], "declared");
        assert_eq!(roster["sessions"][1]["source"], "muster-shim");
        assert_eq!(roster["sessions"][1]["machine_label"], "attested");
        // One failing: the other's sessions are shown, and the failure is listed as passed over.
        let roster = read_roster_with(
            &from,
            &mut RosterMemory::default(),
            0,
            ROSTER_RETRY_EARLIER,
            |command| match command {
                "marshal-shim" => Err("it reported a failure".to_owned()),
                _ => Ok(muster_roster().to_string().into_bytes()),
            },
        );
        assert_eq!(roster["sources"], json!(["muster-shim"]));
        assert_eq!(roster["passed_over"][0]["command"], "marshal-shim");
        let why = roster["passed_over"][0]["reason"].as_str().unwrap();
        assert!(why.contains("it reported a failure"), "{why}");
        // A session on both is shown once, from the more recently active, naming the other.
        let mut moved = marshal_roster();
        moved["sessions"][0]["session_id"] = json!("s1");
        moved["sessions"][0]["declared"]["last_activity_at"] = json!(60);
        let roster = read_roster_with(
            &from,
            &mut RosterMemory::default(),
            0,
            ROSTER_RETRY_EARLIER,
            |command| match command {
                "marshal-shim" => Ok(moved.to_string().into_bytes()),
                _ => Ok(muster_roster().to_string().into_bytes()),
            },
        );
        assert_eq!(roster["sessions"].as_array().unwrap().len(), 1, "{roster}");
        assert_eq!(roster["sessions"][0]["source"], "marshal-shim");
        assert_eq!(roster["sessions"][0]["also_on"], json!(["muster-shim"]));
        // Nothing answers: said, with each one's reason.
        let roster = read_roster_with(
            &from,
            &mut RosterMemory::default(),
            0,
            ROSTER_RETRY_EARLIER,
            |command| match command {
                "marshal-shim" => Ok(b"{\"nope\": 1}".to_vec()),
                _ => Ok(b"not json".to_vec()),
            },
        );
        assert_eq!(roster["available"], false);
        let reason = roster["reason"].as_str().unwrap();
        assert!(
            reason.contains("marshal-shim's roster has an unknown format"),
            "{reason}"
        );
        assert!(
            reason.contains("muster-shim's roster couldn't be read"),
            "{reason}"
        );
    }

    #[test]
    fn a_failing_source_is_asked_again_only_now_and_then() {
        let from = vec!["marshal-shim".to_owned(), "muster-shim".to_owned()];
        let retry = Duration::from_secs(300);
        let mut memory = RosterMemory::default();
        let refresh = |memory: &mut RosterMemory, now_ms: u64, marshal_works: bool| {
            let mut asked = Vec::new();
            let roster = read_roster_with(&from, memory, now_ms, retry, |command| {
                asked.push(command.to_owned());
                match command {
                    "marshal-shim" if marshal_works => {
                        Ok(marshal_roster().to_string().into_bytes())
                    }
                    "marshal-shim" => Err("it reported a failure".to_owned()),
                    _ => Ok(muster_roster().to_string().into_bytes()),
                }
            });
            (asked, roster)
        };
        // Both are asked; Marshal's fails.
        let (asked, _) = refresh(&mut memory, 0, false);
        assert_eq!(asked, ["marshal-shim", "muster-shim"]);
        // Within five minutes it isn't asked, and the page says why.
        let (asked, roster) = refresh(&mut memory, 30_000, false);
        assert_eq!(asked, ["muster-shim"]);
        let why = roster["passed_over"][0]["reason"].as_str().unwrap();
        assert!(why.contains("asked again every 5 minutes"), "{why}");
        // Five minutes on, it's asked again; once it answers, both are asked every refresh.
        let (asked, roster) = refresh(&mut memory, 300_000, true);
        assert_eq!(asked, ["marshal-shim", "muster-shim"]);
        assert_eq!(roster["sources"], json!(["marshal-shim", "muster-shim"]));
        let (asked, _) = refresh(&mut memory, 330_000, true);
        assert_eq!(asked, ["marshal-shim", "muster-shim"]);
    }

    #[test]
    fn a_resting_source_is_asked_when_nothing_else_answers() {
        let from = vec!["marshal-shim".to_owned(), "muster-shim".to_owned()];
        let mut memory = RosterMemory::default();
        memory.failed_at_ms.insert("marshal-shim".to_owned(), 0);
        let mut asked = Vec::new();
        let roster = read_roster_with(
            &from,
            &mut memory,
            60_000,
            ROSTER_RETRY_EARLIER,
            |command| {
                asked.push(command.to_owned());
                match command {
                    "marshal-shim" => Ok(marshal_roster().to_string().into_bytes()),
                    _ => Err("down".to_owned()),
                }
            },
        );
        assert_eq!(asked, ["muster-shim", "marshal-shim"]);
        assert_eq!(roster["sources"], json!(["marshal-shim"]));
        assert!(!memory.failed_at_ms.contains_key("marshal-shim"));
    }

    #[cfg(unix)]
    #[test]
    fn a_hung_command_is_given_up_on() {
        let mut command = Command::new("sleep");
        command.arg("30");
        let started = Instant::now();
        let error = run_with_timeout(command, Duration::from_millis(100)).unwrap_err();
        assert!(error.contains("didn't finish"), "{error}");
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[cfg(unix)]
    #[test]
    fn a_command_with_a_lot_of_output_finishes() {
        let mut command = Command::new("sh");
        command.args(["-c", "head -c 1000000 /dev/zero"]);
        let output = run_with_timeout(command, Duration::from_secs(10)).unwrap();
        assert_eq!(output.len(), 1_000_000);
    }

    #[cfg(unix)]
    #[test]
    fn something_left_holding_the_output_open_is_given_up_on() {
        let mut command = Command::new("sh");
        command.args(["-c", "sleep 30 & exit 0"]);
        let started = Instant::now();
        let error = run_with_timeout(command, Duration::from_millis(300)).unwrap_err();
        assert!(error.contains("output"), "{error}");
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[cfg(unix)]
    #[test]
    fn a_failing_command_is_an_error() {
        let mut command = Command::new("sh");
        command.args(["-c", "exit 3"]);
        assert!(run_with_timeout(command, Duration::from_secs(5)).is_err());
    }

    #[test]
    fn a_command_that_prints_too_much_is_refused() {
        let mut command = Command::new("sh");
        command.args(["-c", "head -c 9000000 /dev/zero"]);
        let error = run_with_timeout(command, Duration::from_secs(10)).unwrap_err();
        assert!(error.contains("too much"), "{error}");
    }

    #[test]
    fn fences_open_and_close_as_markdown_says() {
        let count = |text: &str| parse_roadmap(text).0;
        // A longer fence isn't closed by a shorter one.
        let longer = "````\n```\n- [x] inside\n````\n- [ ] outside\n";
        assert_eq!((count(longer).ticked, count(longer).total), (0, 1));
        // Nor by the other kind.
        let other = "```\n~~~\n- [x] inside\n```\n- [ ] outside\n";
        assert_eq!((count(other).ticked, count(other).total), (0, 1));
        // A closing fence can't have text after it.
        let text_after = "```\n``` not a close\n- [x] inside\n```\n- [ ] outside\n";
        assert_eq!((count(text_after).ticked, count(text_after).total), (0, 1));
        // Four spaces of indent is code, not a fence, so what follows still counts.
        let indented = "    ```\n- [x] counted\n";
        assert_eq!((count(indented).ticked, count(indented).total), (1, 1));
        // An info string is fine on an opening fence.
        let info = "```rust\n- [x] inside\n```\n- [ ] outside\n";
        assert_eq!((count(info).ticked, count(info).total), (0, 1));
    }

    #[test]
    fn each_loopback_address_allows_its_own_host() {
        let hosts = allowed_hosts("127.0.0.2:7300".parse().unwrap()).unwrap();
        assert!(hosts.contains(&"127.0.0.2:7300".to_owned()), "{hosts:?}");
        assert!(!hosts.contains(&"localhost:7300".to_owned()), "{hosts:?}");
        assert!(!hosts.contains(&"127.0.0.1:7300".to_owned()), "{hosts:?}");
        let hosts = allowed_hosts("127.0.0.1:7300".parse().unwrap()).unwrap();
        assert_eq!(hosts, ["127.0.0.1:7300", "localhost:7300"]);
        let hosts = allowed_hosts("[::1]:7300".parse().unwrap()).unwrap();
        assert_eq!(hosts, ["[::1]:7300", "localhost:7300"]);
    }

    #[test]
    fn the_overview_shows_the_watchmans_writeup_never_rallys_own_summary() {
        let projects: Vec<Project> = serde_json::from_value(json!([
            {"name": "Muster", "repo": "Castor-o7/muster", "path": "docs/roadmap.md",
             "prefix": "MUS", "tick_meaning": "x"},
            {"name": "Rally", "repo": "Castor-o7/rally", "path": "docs/roadmap.md",
             "prefix": "RAL", "tick_meaning": "x", "watchman_notes": "docs/muster/watchman"},
        ]))
        .unwrap();
        let rows = [
            json!({"summary": {"text": "muster's day"}}),
            json!({"summary": {"text": "rally's day"}, "watchman_summary": {"text": "the muster"}}),
        ];
        assert_eq!(muster_summary(&projects, &rows)["text"], "the muster");
        // With no writeup read yet, Rally's own summary isn't put in its place.
        let rows = [rows[0].clone(), json!({"summary": {"text": "rally's day"}})];
        assert!(muster_summary(&projects, &rows).get("text").is_none());
    }

    #[test]
    fn only_loopback_addresses_are_allowed() {
        assert!(allowed_hosts("127.0.0.1:7300".parse().unwrap()).is_ok());
        assert!(allowed_hosts("[::1]:7300".parse().unwrap()).is_ok());
        assert!(allowed_hosts("192.168.1.5:7300".parse().unwrap()).is_err());
        assert!(allowed_hosts("0.0.0.0:7300".parse().unwrap()).is_err());
    }

    /// RAL-90: Verified, the state a story ends in, is green, and In review amber, in both schemes.
    #[test]
    fn the_status_colours_follow_meaning() {
        for (verified, in_review) in [("#00c734", "#e68d00"), ("#167b26", "#9a5a00")] {
            assert!(
                APP_CSS.contains(&format!("--s-verified: {verified};")),
                "{verified}"
            );
            assert!(
                APP_CSS.contains(&format!("--s-in_review: {in_review};")),
                "{in_review}"
            );
        }
        // The ages are kept current by a ticker, not by redrawing.
        assert!(APP_JS.contains("setInterval(tick, 1000)"));
    }

    #[test]
    fn the_page_never_builds_markup_from_text() {
        for banned in [
            "innerHTML",
            "outerHTML",
            "insertAdjacentHTML",
            "document.write",
            "eval(",
        ] {
            assert!(!APP_JS.contains(banned), "{banned}");
        }
        assert!(!INDEX.contains("<script>"), "no inline script");
        assert!(!INDEX.contains("style="), "no inline style");
        assert!(!INDEX.contains("http://") && !INDEX.contains("https://"));
        for banned in ["<script", "style=", "http://", "https://"] {
            assert!(!SIGN_IN.contains(banned), "sign-in page: {banned}");
        }
        // Its referrer policy lets the form's POST carry its real origin (RAL-73): under
        // no-referrer Chrome sends `Origin: null`, which the guard refuses (RAL-83).
        assert!(
            SIGN_IN.contains(&format!(
                r#"<meta name="referrer" content="{SIGN_IN_REFERRER}">"#
            )),
            "the sign-in page's referrer policy"
        );
        assert!(!SIGN_IN.contains("no-referrer"));
        // The code is the only thing put into it, once, as a form value.
        assert_eq!(SIGN_IN.matches("{{CODE}}").count(), 1);
        assert!(SIGN_IN.contains(r#"method="post" action="/""#));
    }

    #[test]
    fn a_project_the_ledger_knows_is_shown_though_nobody_listed_it() {
        let listed: Vec<Project> = serde_json::from_str(OUR_PROJECTS).unwrap();
        let ledger = json!({"stories": {"NOTES-1": {}, "NOTES-2": {}, "RAL-1": {}}});
        let rally = json!({"prefixes": ["RAL", "APP"]});
        assert_eq!(
            unlisted_prefixes(&listed, &rally, &ledger),
            ["APP", "NOTES"]
        );
        assert!(unlisted_prefixes(&listed, &json!({}), &json!({"available": false})).is_empty());
    }

    #[test]
    fn no_project_is_built_in() {
        let projects: Vec<Project> = serde_json::from_str(DEFAULT_PROJECTS).unwrap();
        assert!(projects.is_empty());
    }
}
