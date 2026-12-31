//! Bare `rally`, and `begin`, `attach`, `status` and `stop` (RAL-273): the agents' sessions.
//!
//! Each agent (`agent.rs`) is in a session of Rally's own tmux server, whose socket is in Rally's
//! home, so the person's own tmux is never touched. Closing a window only hides a session. What is
//! running is asked of tmux each time, never remembered, so nothing is started twice.
//!
//! Agents start with their normal permission prompts, and nothing is typed into a session.

use std::io::{IsTerminal as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use crate::agent::{self, Agent, Can, Start};
use crate::digest_loop::now_ms;
use crate::home::{HOME_ENV, Home};
use crate::settings::{MAX_TEAMS, Place, Role, Settings};
use crate::terminal::{self, Desktop};
use crate::{parts, prompts, setup, view};

pub const WATCHMAN: &str = "watchman";
pub const LAMPLIGHTER: &str = "lamplighter";

/// Set for every agent, and so for every command one runs.
pub const AGENT_ENV: &str = "RALLY_AGENT";

const ROLES: [(&str, &str); 3] = [
    (WATCHMAN, include_str!("../roles/watchman.md")),
    (LAMPLIGHTER, include_str!("../roles/lamplighter.md")),
    ("team", include_str!("../roles/team.md")),
];

/// Added to the role of an agent that can't be sent messages.
const NO_MESSAGES: &str = include_str!("../roles/no-messages.md");
/// Added to the role of one that can be, and isn't woken by them.
const NO_WAKE: &str = include_str!("../roles/no-wake.md");

/// Added to the role of one that takes it over from another agent (RAL-354).
const TAKING_OVER: &str = include_str!("../roles/taking-over.md");
/// What it does with the person's instructions first. The Watchman waits for the answer: that is this one line, so it
/// can become a choice.
const SHOW_AND_WAIT: &str = "Begin with this message to the person, filled in from the lines above and `rally brief \
    --watchman`, and wait for the answer before you do anything else:\n\n\
    \"I've taken over as your Watchman from {{BEFORE}}. Your instructions, as I have them:\n\
    - <date>: \"<their words>\" (one line for each; if there are none: I have no instructions from you on record.)\n\
    <what was in hand, and what came since>. Is anything here wrong or missing? I'll wait for your answer before I go \
    on.\"";
const SHOW_AND_GO_ON: &str = "Begin by showing the person those instructions, each with its date, and what was in hand. \
    Then carry on: don't wait for an answer.";

/// A screen that changed within this has an agent at work.
const BUSY_MS: i64 = 10_000;
const FIRST_LINE: &str = "Start, as your role says.";
const RESUMED_LINE: &str =
    "Rally was stopped and has been started again. Look at where things stand, then carry on.";

/// The first message to a conversation that goes on. `role`: its role's text, when that isn't the one it was last given.
/// Claude Code keeps the role a conversation began with, whatever the file says now, until it's compacted. `teams`: the
/// open rally's, when they stopped with Rally and the Watchman is the one who's told.
fn resumed_line(role: Option<&str>, teams: &[String]) -> String {
    let mut line = RESUMED_LINE.to_owned();
    if let Some(count) = highest(teams) {
        line += &format!(
            "\n\nThe rally is still open, but its teams stopped too and don't come back by themselves: {}. Tell the \
             person. Ask the Lamplighter how many there's room for, as before any start of teams. Then bring them back: \
             `rally begin --teams-only --teams {count}`, or fewer. It opens no new rally, and each team goes on in its \
             own copy and conversation.",
            teams.join(", ")
        );
    }
    if let Some(role) = role {
        line += &format!(
            "\n\nYour role's text has changed. This one replaces the one you were given before, wherever the two \
             differ:\n\n{role}"
        );
    }
    line
}

/// `at_ms` as this computer's clock says it, in `date`'s own form. Its system has two forms of asking.
pub fn local_time(at_ms: i64, form: &str) -> String {
    let seconds = at_ms / 1000;
    let ways = [
        vec!["-d".to_owned(), format!("@{seconds}")],
        vec!["-r".to_owned(), seconds.to_string()],
    ];
    ways.iter()
        .find_map(|way| {
            let out = Command::new("date")
                .args(way)
                .arg(format!("+{form}"))
                .output()
                .ok()?;
            let said = String::from_utf8(out.stdout).ok()?;
            (out.status.success() && !said.trim().is_empty()).then(|| said.trim().to_owned())
        })
        .unwrap_or_else(|| format!("{} hours ago", (now_ms() - at_ms).max(0) / 3_600_000))
}

fn highest(teams: &[String]) -> Option<u8> {
    teams.iter().filter_map(|team| team_number(team)).max()
}

/// The open rally's teams that ran before Rally last started, and wait for the Watchman to start them again.
pub fn stopped_with_rally(home: &Home) -> Vec<String> {
    let sessions = Tmux::new(home)
        .and_then(|tmux| tmux.sessions())
        .unwrap_or_default();
    let waiting: Vec<String> = (1..=MAX_TEAMS)
        .map(team)
        .filter(|who| sessions.iter().all(|s| s.name != *who) && waits_for_the_watchman(home, who))
        .collect();
    if waiting.is_empty() {
        return waiting;
    }
    let rallies = ledger(home, &["rallies".to_owned()]).unwrap_or_default();
    let open = rallies["open"]["teams"].as_array();
    waiting
        .into_iter()
        .filter(|who| open.is_some_and(|teams| teams.contains(&json!(who))))
        .collect()
}

/// Rally's own tmux server: one line at the bottom, the mouse scrolls, and a session whose program
/// failed stays, so its last words can be read.
const TMUX_CONF: &str = r##"set -g default-terminal "tmux-256color"
set -as terminal-features ",*:RGB"
set -g mouse on
set -g history-limit 50000
set -g focus-events on
set -g extended-keys on
set -s escape-time 10
set -g window-size latest
set -g remain-on-exit failed
set -g remain-on-exit-format "This agent has stopped. Close this and type: rally status  (#{?#{!=:#{pane_dead_signal},},signal #{pane_dead_signal},status #{pane_dead_status}})"
set -g set-titles on
set -g set-titles-string "Rally: #{session_name}"
set -g status-style "bg=default,fg=default,dim"
set -g status-left " Rally: #{session_name} "
set -g status-left-length 40
set -g status-right "#{?#{e|<:#{client_width},96},`rally stop` ends all ,`rally view` dashboard | `rally stop` ends all | closing this ends nothing }"
set -g status-right-length 80
set -g window-status-format ""
set -g window-status-current-format ""
"##;

/// The project now being worked on, in `sessions/project.json`.
#[derive(Serialize, Deserialize)]
struct Running {
    project: PathBuf,
    /// The projects before it, oldest first, and when each stopped being the one, in milliseconds since the
    /// Unix epoch (RAL-289).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    before: Vec<(PathBuf, i64)>,
}

/// How many projects before the present one are remembered.
const BEFORE_KEPT: usize = 50;

/// One session tmux has.
#[derive(Debug, PartialEq, Eq)]
struct Session {
    name: String,
    /// Its program ended badly, and it only shows the last words.
    dead: bool,
    /// Someone has it on a screen.
    shown: bool,
    /// When it last wrote to its screen, in milliseconds since the Unix epoch.
    active: i64,
}

fn team(number: u8) -> String {
    format!("team-{number}")
}

fn team_number(name: &str) -> Option<u8> {
    name.strip_prefix("team-")?
        .parse()
        .ok()
        .filter(|number| (1..=MAX_TEAMS).contains(number))
}

// ---- The commands ----

/// Bare `rally`, typed in a terminal.
pub fn start(home: &Home) -> Result<(), String> {
    not_from_an_agent("`rally`")?;
    // Before the questions, not after them.
    parts::not_as_root()?;
    let here = project_here()?;
    // Before the lock: the person may take their time over the questions.
    let settings = match Settings::load(home)? {
        Some(settings) => settings,
        None => match setup::run(home, None)? {
            Some(settings) => settings,
            None => return Ok(()),
        },
    };
    let (project, new, notes) = {
        // Held from here, so that `rally view` can tell a start is under way.
        let _lock = Lock::take(home)?;
        setup::check_way_in(home)?;
        let tmux = Tmux::new(home)?;
        let project = match tmux.sessions()?.is_empty() {
            true => here.clone(),
            false => running(home)?.unwrap_or_else(|| here.clone()),
        };
        if tmux.sessions()?.is_empty() {
            // Each role's, before anything runs: a team's would only fail once the Watchman begins (RAL-360).
            for agent in settings.agents_used()? {
                agent.find()?;
            }
        }
        println!("Starting Rally in {} …", project.display());
        if tmux.sessions()?.is_empty() {
            write(&begun_file(home)?, &now_ms().to_string())?;
        }
        if tmux.sessions()?.iter().all(|s| s.name != WATCHMAN) {
            // Before the viewer, whose first look comes before any session is there.
            write(&start_file(home)?, &now_ms().to_string())?;
        }
        no_older_sessions(home, &tmux)?;
        let found = parts::start(home)?;
        save_running(home, &project)?;
        ensure(home, &tmux, &project, WATCHMAN)?;
        (project, found.started.contains(&"viewer"), found.notes)
    };
    for note in &notes {
        println!("\n{note}");
    }
    if project != here {
        println!(
            "\nRally is already working in {}, so that is what opens now.\n\
             To work in this folder instead: `rally stop`, then `rally` here.",
            project.display()
        );
    }
    let app = window_app(&settings)?;
    if settings.lamplighter == Place::Background || app.is_none() {
        println!("The Lamplighter runs out of sight: `rally attach lamplighter` shows it.");
    }
    let first = !light(home, &settings, &project)?;
    if first {
        // The first time in a folder, Claude Code asks whether to trust it. One yes, to the
        // Watchman, covers every session after it; asked in a hidden one, no one would see it.
        let (home, settings, project) = (home.clone(), settings.clone(), project.clone());
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(Duration::from_millis(500));
                match light(&home, &settings, &project) {
                    // Its last screen says little, and takes no key: back to this terminal (RAL-317).
                    Ok(false) => leave_a_dead_watchman(&home),
                    Ok(true) => break,
                    Err(why) => {
                        // The Watchman is on this screen, so it goes to a file.
                        if let Ok(log) = home.log("launch") {
                            let _ = std::fs::write(log, format!("the Lamplighter: {why}\n"));
                        }
                        break;
                    }
                }
            }
        });
    }
    // Once for each start, and after the Lamplighter's, so that the dashboard doesn't call it stopped meanwhile.
    let dashboard = if new && app.is_some() {
        open_dashboard(home)
    } else {
        None
    };
    if dashboard.is_none() {
        println!("`rally view` opens the dashboard.");
    }
    // Before the Watchman's screen covers it.
    let code = dashboard.flatten();
    if let Some(code) = &code {
        println!(
            "\nYour dashboard is open in your browser. If it asks for a code, paste this one:\n\n  {code}\n"
        );
    }
    if code.is_some() || project != here || !notes.is_empty() {
        print!("Press Enter to go on to the Watchman. ");
        let _ = std::io::stdout().flush();
        let _ = std::io::stdin().read_line(&mut String::new());
    }
    let shown = attach(home, WATCHMAN);
    if first && ended_before_it_began(home)? {
        println!("\n{}", not_begun(&settings.agent_of(WATCHMAN)?));
        return Ok(());
    }
    shown
}

/// Rally can't see what was chosen, or whether anything was asked.
fn not_begun(agent: &Agent) -> String {
    let refused = agent.may_have_been_refused().unwrap_or_default();
    format!(
        "The Watchman closed before it began. {refused}\n\
         If it closed for another reason, `rally attach watchman` may still show its last screen. \
         `rally stop` ends what Rally left running."
    )
}

/// Whether the Watchman's agent, which may ask to trust the folder first, has yet to begin its conversation.
fn yet_to_begin(home: &Home) -> bool {
    let agent = Settings::load(home).map(Option::unwrap_or_default);
    agent
        .and_then(|settings| settings.agent_of(WATCHMAN))
        .is_ok_and(|agent| {
            agent.asks_to_trust()
                && !address(home, WATCHMAN).is_some_and(|id| agent.has_conversation(&id))
        })
}

fn leave_a_dead_watchman(home: &Home) {
    if let Ok(tmux) = Tmux::new(home)
        && let Ok(sessions) = tmux.sessions()
        && sessions.iter().any(|s| s.name == WATCHMAN && s.dead)
    {
        // Again at the next look if this terminal wasn't showing it yet.
        let _ = tmux.run(&["detach-client", "-s", &format!("={WATCHMAN}")]);
    }
}

/// Whether the Watchman is gone without having begun, and not because of a `rally stop`.
fn ended_before_it_began(home: &Home) -> Result<bool, String> {
    let alive = |s: &Session| s.name == WATCHMAN && !s.dead;
    if !yet_to_begin(home) || Tmux::new(home)?.sessions()?.iter().any(alive) {
        return Ok(false);
    }
    // A `rally stop` under way removes the file before it lets go.
    let _lock = Lock::take(home)?;
    Ok(start_file(home)?.exists())
}

/// Starts the Lamplighter, and its window, once the Watchman's conversation has begun. `false`: it
/// hasn't yet.
fn light(home: &Home, settings: &Settings, project: &Path) -> Result<bool, String> {
    let agent = settings.agent_of(WATCHMAN)?;
    let id = home
        .sessions()?
        .join(slug(project))
        .join(format!("{WATCHMAN}.id"));
    if agent.asks_to_trust()
        && !std::fs::read_to_string(id).is_ok_and(|id| agent.has_conversation(id.trim()))
    {
        return Ok(false);
    }
    let _lock = Lock::take(home)?;
    let tmux = Tmux::new(home)?;
    if !tmux
        .sessions()?
        .iter()
        .any(|session| session.name == WATCHMAN)
    {
        return Ok(true); // Stopped meanwhile.
    }
    ensure(home, &tmux, project, LAMPLIGHTER)?;
    if settings.lamplighter == Place::Window {
        show(home, &tmux, settings, &[LAMPLIGHTER.to_owned()])?;
    }
    Ok(true)
}

/// How long after a start a session that isn't there yet is only starting.
const STARTING_MS: i64 = 30_000;

/// When the Watchman's start last began, in milliseconds since the Unix epoch. `rally stop` removes it.
fn start_file(home: &Home) -> Result<PathBuf, String> {
    Ok(home.sessions()?.join("started-at"))
}

/// When Rally last started with no session running, in milliseconds since the Unix epoch. Unlike
/// [`start_file`], the Watchman's coming back alone doesn't move it. `rally stop` removes it.
fn begun_file(home: &Home) -> Result<PathBuf, String> {
    Ok(home.sessions()?.join("begun-at"))
}

/// Whether the team `who`, which has no session, ran before Rally last started and not since, so
/// that it waits for the Watchman to start it (RAL-311). One started since has stopped.
fn waits_for_the_watchman(home: &Home, who: &str) -> bool {
    let begun = || {
        let text = std::fs::read_to_string(begun_file(home).ok()?).ok()?;
        text.trim().parse::<i64>().ok()
    };
    let at_ms = started_as(home, who).at_ms;
    at_ms > 0 && begun().is_some_and(|begun| at_ms < begun)
}

/// Why `who`, which has no session, isn't one that stopped (RAL-296): `starting`, or `waiting` when
/// the Lamplighter is held back until the Watchman's conversation begins. `None`: it did stop, or it
/// never came.
fn not_yet(home: &Home, who: &str, sessions: &[Session], now_ms: i64) -> Option<&'static str> {
    let text = std::fs::read_to_string(start_file(home).ok()?).ok()?;
    let start: i64 = text.trim().parse().ok()?;
    if started_as(home, who).at_ms >= start {
        return None;
    }
    if now_ms - start < STARTING_MS {
        return Some("starting");
    }
    let watchman = sessions.iter().any(|s| s.name == WATCHMAN && !s.dead);
    let held = who == LAMPLIGHTER && watchman && yet_to_begin(home);
    held.then_some("waiting")
}

/// Shows one session in this terminal, until it's detached or ends.
pub fn attach(home: &Home, who: &str) -> Result<(), String> {
    let tmux = Tmux::new(home)?;
    let sessions = tmux.sessions()?;
    if !sessions.iter().any(|session| session.name == who) {
        let running: Vec<&str> = sessions.iter().map(|s| s.name.as_str()).collect();
        return Err(if running.is_empty() {
            "Rally isn't running. Type `rally` to start it.".to_owned()
        } else {
            format!(
                "{who:?} isn't running. Running now: {}.",
                running.join(", ")
            )
        });
    }
    let status = tmux
        .command()
        // Typed inside the person's own tmux, this one opens inside it.
        .env_remove("TMUX")
        .args(["attach-session", "-t", &format!("={who}")])
        .status()
        .map_err(|why| format!("couldn't run tmux: {why}"))?;
    if !status.success() {
        return Err(format!("couldn't show {who} here"));
    }
    if tmux.sessions()?.iter().any(|s| s.name == who && !s.dead) {
        println!("{who} is still running. `rally` shows Rally again; `rally stop` stops it.");
    }
    Ok(())
}

/// [`attach`] for what was typed: with no name, it says which there are.
pub fn attach_named(home: &Home, who: Option<&str>) -> Result<(), String> {
    if let Some(who) = who {
        return attach(home, who);
    }
    let sessions = Tmux::new(home)?.sessions()?;
    let running: Vec<&str> = sessions.iter().map(|s| s.name.as_str()).collect();
    Err(match running.first() {
        None => "Rally isn't running. Type `rally` to start it.".to_owned(),
        Some(first) => format!(
            "say which one, such as `rally attach {first}`. Running now: {}.",
            running.join(", ")
        ),
    })
}

/// Whether any agent is running. Not being able to tell counts as none.
pub fn agents_run(home: &Home) -> bool {
    let sessions = Tmux::new(home).and_then(|tmux| tmux.sessions());
    sessions.is_ok_and(|sessions| sessions.iter().any(|session| !session.dead))
}

/// The Watchman's `rally begin`: the rally in the ledger, then a terminal for each team.
pub fn begin(
    home: &Home,
    open: Option<(&str, &[String])>,
    teams: Option<u8>,
) -> Result<Value, String> {
    let _lock = Lock::take(home)?;
    let settings = Settings::load(home)?.unwrap_or_default();
    let tmux = Tmux::new(home)?;
    let project = match running(home)? {
        Some(project) if !tmux.sessions()?.is_empty() => project,
        _ => return Err("Rally isn't running. The person starts it by typing `rally`.".to_owned()),
    };
    no_older_sessions(home, &tmux)?;
    let count = teams.unwrap_or(settings.teams);
    if !(1..=MAX_TEAMS).contains(&count) {
        return Err(format!("the number of teams must be 1 to {MAX_TEAMS}"));
    }
    git(&project, &["rev-parse", "--verify", "HEAD^{commit}"]).map_err(|_| no_copies(&project))?;
    let names: Vec<String> = (1..=count).map(team).collect();
    let sessions = tmux.sessions()?;
    let runs = |name: &String| sessions.iter().any(|s| s.name == *name && !s.dead);
    if !names.iter().all(runs) {
        // Before the rally is opened, or it would stay open with nobody in it.
        settings.agent_of(&names[0])?.find()?;
    }
    let opened = match open {
        Some((name, projects)) => open_rally(home, name, projects, &names)?,
        None => json!("not asked for"),
    };
    worktree(home, &project, WATCHMAN)?;
    let mut started = Vec::new();
    for name in &names {
        if ensure(home, &tmux, &project, name)? {
            started.push(name.clone());
        }
    }
    let windows = match settings.teams_in {
        Some(Place::Background) => Vec::new(),
        Some(Place::Window) | None => show(home, &tmux, &settings, &names)?,
    };
    Ok(json!({
        "rally": opened,
        "teams": names
            .iter()
            .map(|name| json!({"team": name, "address": address(home, name)}))
            .collect::<Vec<_>>(),
        "started": started,
        "windows_opened": windows,
        "to_see_one": "the person types `rally attach <team>` in a terminal. Tell them so for those with no window",
    }))
}

/// Notes that the agent this runs in is stopped at a prompt (RAL-330).
pub fn saw_prompt(home: &Home) -> Result<(), String> {
    let who = std::env::var(AGENT_ENV).unwrap_or_default();
    if !is_ours(&who) {
        return Err("only one of Rally's own agents runs this".to_owned());
    }
    prompts::saw(home, &who, std::io::stdin(), now_ms())
}

/// Notes the conversation of the agent this runs in, when it's one that names its own (RAL-348).
pub fn saw_session(home: &Home) -> Result<(), String> {
    use std::io::Read as _;
    let who = std::env::var(AGENT_ENV).unwrap_or_default();
    if !is_ours(&who) {
        return Err("only one of Rally's own agents runs this".to_owned());
    }
    let mut told = String::new();
    std::io::stdin()
        .take(1024 * 1024)
        .read_to_string(&mut told)
        .map_err(|why| why.to_string())?;
    let told: Value = serde_json::from_str(&told).map_err(|why| why.to_string())?;
    // It becomes part of a file's name and of a command line.
    let plain = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
    let id = told["session_id"]
        .as_str()
        .filter(|id| id.starts_with(|c: char| c.is_ascii_alphanumeric()) && id.chars().all(plain))
        .ok_or("that names no session")?;
    let project = running(home)?.ok_or("Rally isn't running")?;
    write(
        &home
            .sessions()?
            .join(slug(&project))
            .join(format!("{who}.id")),
        id,
    )
}

/// The prompt the agent in `session` is stopped at, if it can be seen.
fn stopped_at(home: &Home, session: &Session, now_ms: i64) -> Option<prompts::Mark> {
    let mark = prompts::read(home, &session.name).filter(|_| !session.dead)?;
    let started = started_as(home, &session.name).at_ms;
    // With hooks turned off nothing takes that mark away, but a session that began has written its conversation.
    let began = || {
        let agent = Settings::load(home)
            .ok()
            .flatten()
            .unwrap_or_default()
            .agent_of(&session.name)
            .ok();
        agent
            .zip(address(home, &session.name))
            .is_some_and(|(agent, id)| agent.spoke_since(&id, mark.at_ms))
    };
    if !mark.holds(started, session.active, now_ms) || (mark.not_begun() && began()) {
        return None;
    }
    Some(mark)
}

/// Every agent stopped at a prompt now, and which.
pub fn all_stopped_at(home: &Home) -> Result<Vec<(String, prompts::Mark)>, String> {
    let sessions = Tmux::new(home)?.sessions()?;
    let now = now_ms();
    Ok(sessions
        .iter()
        .filter_map(|session| Some((session.name.clone(), stopped_at(home, session, now)?)))
        .collect())
}

/// `rally restart`.
pub fn restart(home: &Home, part: Option<&str>) -> Result<(), String> {
    // A name it doesn't know is said first, and that Rally isn't running last.
    if part.is_some_and(|part| parts::NAMES.contains(&part)) {
        no_older_sessions(home, &Tmux::new(home)?)?;
    }
    parts::restart(home, part)
}

/// Refuses while a session that 0.1.0 opened still runs. It has no token, so from a Marshal that asks for one it
/// would hear nothing, and never be told why.
fn no_older_sessions(home: &Home, tmux: &Tmux) -> Result<(), String> {
    parts::no_open_marshal(home)?;
    let older: Vec<String> = tmux
        .sessions()?
        .into_iter()
        .filter(|session| !session.dead)
        .map(|session| session.name)
        .filter(|who| {
            let started = started_as(home, who);
            started.can().receive && !started.has_token
        })
        .collect();
    if older.is_empty() {
        return Ok(());
    }
    Err(format!(
        "{} started with an older Rally, and can't get messages from this one. Nothing was changed. `rally stop`, \
         then `rally`, starts them again, and each carries on with its conversation",
        older.join(", ")
    ))
}

/// What is running, for `rally status`.
pub fn status(home: &Home) -> Result<Value, String> {
    let sessions = Tmux::new(home)?.sessions()?;
    let settings = Settings::load(home).ok().map(Option::unwrap_or_default);
    let program = |who: &str| Some(settings.as_ref()?.agent_of(who).ok()?.name().to_owned());
    let to_begin_again = |who: &str| settings.as_ref()?.agent_of(who).ok()?.to_begin_again();
    let agents: Vec<Value> = sessions
        .iter()
        .map(|s| {
            json!({"name": s.name, "agent": program(&s.name), "ok": !s.dead,
                   "never_began": s.dead && s.name == WATCHMAN && yet_to_begin(home),
                   "to_begin_again": to_begin_again(&s.name),
                   "waiting_for_you": stopped_at(home, s, now_ms()),
                   "prompts_seen": started_as(home, &s.name).can().say_waiting,
                   "on_a_screen": s.shown,
                   "last_active_ms": s.active,
                   "to_paste": started_as(home, &s.name).to_paste,
                   "address": address(home, &s.name)})
        })
        .collect();
    let parts: Vec<Value> = parts::health(home)
        .into_iter()
        .map(|part| json!({"name": part.name, "ok": part.ok, "detail": part.detail, "shown": part.shown, "unsent": part.unsent}))
        .collect();
    let mut not_started = serde_json::Map::new();
    for who in [WATCHMAN, LAMPLIGHTER] {
        if sessions.iter().all(|s| s.name != who)
            && let Some(why) = not_yet(home, who, &sessions, now_ms())
        {
            not_started.insert(who.to_owned(), json!(why));
        }
    }
    for who in (1..=MAX_TEAMS).map(team) {
        if sessions.iter().all(|s| s.name != who) && waits_for_the_watchman(home, &who) {
            not_started.insert(who, json!("waiting"));
        }
    }
    Ok(json!({
        "running": !sessions.is_empty(),
        "not_started": not_started,
        "project": if sessions.is_empty() { None } else { running(home)? },
        "agents": agents,
        "parts": parts,
    }))
}

/// [`status`] for a person.
pub fn status_words(status: &Value) -> String {
    let rows = |of: &str| status[of].as_array().cloned().unwrap_or_default();
    let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
    let parts_run = rows("parts").iter().any(|part| part["ok"] == json!(true));
    let mut out = if status["running"] == json!(true) {
        format!("Rally is running in {}\n", text(&status["project"]))
    } else if parts_run {
        "Rally's background parts are running, but none of its agents. `rally` starts the agents; \
         `rally stop` stops the rest.\n"
            .to_owned()
    } else {
        "Rally isn't running. Type `rally` to start it.\n".to_owned()
    };
    for agent in rows("agents") {
        if agent["waiting_for_you"].is_object() {
            let who = text(&agent["name"]);
            out += &if agent["waiting_for_you"]["kind"] == prompts::NOT_BEGUN {
                format!(
                    "{who} hasn't begun: it may be asking you something. `rally attach {who}`\n"
                )
            } else {
                format!("{who} is waiting for you: `rally attach {who}`\n")
            };
        }
    }
    // Up to the highest there is, so that starting one again opens no team there wasn't.
    let teams = rows("agents")
        .iter()
        .filter_map(|agent| team_number(agent["name"].as_str()?))
        .max()
        .unwrap_or(0);
    for agent in rows("agents") {
        let how = match (
            agent["ok"] == json!(true),
            agent["on_a_screen"] == json!(true),
        ) {
            (false, _) if team_number(&text(&agent["name"])).is_some() => format!(
                "ended with an error; `rally begin --teams-only --teams {teams}` starts it again"
            ),
            (false, _) if agent["never_began"] == json!(true) => {
                format!("closed before it began; {}", text(&agent["to_begin_again"]))
            }
            (false, _) => "ended with an error; `rally` starts it again".to_owned(),
            (true, true) => "running, on a screen".to_owned(),
            (true, false) => "running, hidden".to_owned(),
        };
        let how = match agent["last_active_ms"].as_i64() {
            Some(at) if agent["ok"] == json!(true) => {
                format!("{how}, last active {}", ago(now_ms() - at))
            }
            _ => how,
        };
        let who = text(&agent["name"]);
        let how = if let Some(at) = agent["waiting_for_you"]["at_ms"].as_i64() {
            if agent["waiting_for_you"]["kind"] == prompts::NOT_BEGUN {
                format!("{how}; its session hasn't begun")
            } else {
                format!(
                    "{how}, waiting for your answer: it asked {}",
                    ago(now_ms() - at)
                )
            }
        } else if agent["ok"] == json!(true)
            && agent["on_a_screen"] == json!(false)
            && agent["prompts_seen"] == json!(false)
        {
            format!("{how}. Rally can't see whether it's waiting for you: `rally attach {who}`")
        } else {
            how
        };
        out += &format!("  {:<14}{how}\n", text(&agent["name"]));
        if let Some(line) = agent["to_paste"].as_str() {
            out += &format!(
                "  {:<14}if it hasn't begun, paste this into it: {line}\n",
                ""
            );
        }
    }
    let waiting: Vec<String> = rows("stopped_with_rally").iter().map(text).collect();
    if let Some(count) = highest(&waiting) {
        let them = if waiting.len() == 1 { "it" } else { "them" };
        out += &format!(
            "  {} stopped when Rally did: ask the Watchman to start {them} again (`rally begin --teams-only --teams {count}`)\n",
            waiting.join(", ")
        );
    }
    let parts = rows("parts");
    // With Rally stopped, a list of parts that aren't running says nothing more.
    let quiet =
        status["running"] != json!(true) && parts.iter().all(|part| part["ok"] != json!(true));
    for part in parts.iter().filter(|_| !quiet) {
        let mark = match (part["ok"] == json!(true), &part["unsent"]) {
            (false, _) => "NOT OK",
            (true, Value::Null) => "ok",
            (true, _) => "NOT SENT",
        };
        out += &format!(
            "  {:<14}{mark}: {}\n",
            text(&part["name"]),
            text(&part["detail"])
        );
    }
    out
}

fn ago(ms: i64) -> String {
    match ms / 60_000 {
        ..1 => "just now".to_owned(),
        minutes @ 1..120 => format!("{minutes} min ago"),
        minutes => format!("{} hours ago", minutes / 60),
    }
}

/// Ends the teams' sessions, or everything. Nothing recorded is lost, and each agent's
/// conversation carries on at the next start.
pub fn stop(home: &Home, only_teams: bool) -> Result<String, String> {
    if !only_teams {
        // Its own session would end halfway through.
        not_from_an_agent("`rally stop`")?;
    }
    let _lock = Lock::take(home)?;
    let tmux = Tmux::new(home)?;
    let mut ended = Vec::new();
    let parts_ran = !only_teams && parts::up(home)?;
    for session in tmux.sessions()? {
        if !only_teams || team_number(&session.name).is_some() {
            tmux.run(&["kill-session", "-t", &format!("={}", session.name)])?;
            ended.push(session.name);
        }
    }
    if !only_teams {
        let _ = std::fs::remove_file(start_file(home)?);
        let _ = std::fs::remove_file(begun_file(home)?);
        parts::stop(home)?;
    }
    Ok(match (ended.is_empty() && !parts_ran, only_teams) {
        (true, true) => "No team was running.".to_owned(),
        (true, false) => "Nothing was running.".to_owned(),
        (false, true) => format!("Closed {}.", ended.join(", ")),
        (false, false) => {
            "Rally is stopped. Everything it recorded is kept; `rally` starts it again.".to_owned()
        }
    })
}

fn not_from_an_agent(what: &str) -> Result<(), String> {
    match std::env::var(AGENT_ENV) {
        Ok(who) if !who.is_empty() => Err(format!(
            "{what} is for the person to type in a terminal of their own, and this is {who}'s \
             session. Ask them."
        )),
        _ => Ok(()),
    }
}

// ---- One agent ----

/// Whose role `who` takes over, while it still has to be told.
#[derive(Serialize, Deserialize)]
struct TakingOver {
    /// The agent that had it, by name.
    before: String,
}

fn taking_over_file(ours: &Path, who: &str) -> PathBuf {
    ours.join(format!("{who}.taking-over.json"))
}

/// What's added to the role of one that takes it over. It holds the statement itself, since a new agent may not think to
/// ask for it.
fn taking_over(home: &Home, who: &str, before: &str) -> String {
    let statement = rally(home)
        .and_then(|mut rally| {
            let out = rally.args(["role", who]).stdin(Stdio::null()).output();
            let out = out.map_err(|why| why.to_string())?;
            match out.status.success() {
                true => Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned()),
                false => Err(String::from_utf8_lossy(&out.stderr).trim().to_owned()),
            }
        })
        .unwrap_or_else(|why| {
            format!("It couldn't be read ({why}). Run `rally role {who}` yourself before anything else, and say so if it fails.")
        });
    let show = if who == WATCHMAN {
        SHOW_AND_WAIT
    } else {
        SHOW_AND_GO_ON
    };
    // The person's words go in last, so that nothing in them is taken for a slot.
    TAKING_OVER
        .replace("{{SHOW}}", show)
        .replace("{{BEFORE}}", before)
        .replace("{{WHO}}", who)
        .replace("{{STATEMENT}}", &statement)
}

/// How a role is spoken of in a sentence of its own, and whether it's more than one session.
fn role_said(role: Role) -> (&'static str, bool) {
    match role {
        Role::Watchman => ("The Watchman", false),
        Role::Lamplighter => ("The Lamplighter", false),
        Role::Teams => ("The teams", true),
    }
}

/// `rally agent <role> <agent>` (RAL-354): another agent has the role from now on, and is told what's on record.
pub fn change_agent(home: &Home, role: &str, id: &str) -> Result<(), String> {
    not_from_an_agent("`rally agent`")?;
    let role = Role::ALL
        .into_iter()
        .find(|known| known.word() == role)
        .ok_or_else(|| {
            let all: Vec<&str> = Role::ALL.iter().map(|role| role.word()).collect();
            format!(
                "there's no role called {role:?}. The roles: {}",
                all.join(", ")
            )
        })?;
    let known = || {
        let all: Vec<String> = Agent::all()
            .map(|agent| agent.key_name().to_owned())
            .collect();
        format!(
            "there's no agent called {id:?}. The agents: {}",
            all.join(", ")
        )
    };
    let agent = Agent::known(id).ok_or_else(known)?;
    let mut settings =
        Settings::load(home)?.ok_or("Rally isn't set up yet. Type `rally` first.")?;
    let who_first = match role {
        Role::Watchman => WATCHMAN.to_owned(),
        Role::Lamplighter => LAMPLIGHTER.to_owned(),
        Role::Teams => team(1),
    };
    let before = settings.agent_of(&who_first)?;
    let (said, many) = role_said(role);
    let (uses, it, has, shows) = match many {
        true => ("use", "They", "have", "show"),
        false => ("uses", "It", "has", "shows"),
    };
    if before == agent {
        println!(
            "{said} already {uses} {}. Nothing was changed.",
            agent.name()
        );
        return Ok(());
    }
    crate::setup::cant_start(home, &agent)?;
    let tmux = Tmux::new(home)?;
    let theirs = |sessions: Vec<Session>| -> Vec<Session> {
        let theirs = |session: &Session| !session.dead && Role::of(&session.name) == role;
        sessions.into_iter().filter(theirs).collect()
    };
    let now = now_ms();
    let busy = theirs(tmux.sessions()?)
        .iter()
        .any(|session| now - session.active < BUSY_MS && stopped_at(home, session, now).is_none());
    if busy && !go_on(said, many)? {
        println!("Nothing was changed.");
        return Ok(());
    }

    let _lock = Lock::take(home)?;
    let running = running(home)?;
    let sessions = theirs(tmux.sessions()?);
    let old = settings.clone();
    settings.choose(role, id);
    // In every project, since the role's agent is one for all: the next start is a new conversation, and is told.
    let kept = role_files(home, role)?;
    let names: Vec<&str> = sessions.iter().map(|s| s.name.as_str()).collect();
    let changed = settings
        .save(home)
        .and_then(|()| begin_afresh(&kept, before.name()))
        .and_then(|()| match &running {
            Some(project) => open_again(home, &tmux, project, &names, &agent),
            None => Ok(()),
        });
    if let Err(why) = changed {
        // Whatever came of it, the person has the agent they had, or is told that nobody has the role.
        let back = old.save(home).and_then(|()| put_back(&kept));
        let Some(project) = running.filter(|_| !names.is_empty()) else {
            return Err(match back {
                Ok(()) => format!("{why}. Nothing was changed."),
                Err(more) => format!("{why}. The old choice couldn't be put back either: {more}"),
            });
        };
        let goes_on = back.is_ok()
            && names.iter().all(|who| {
                let id = home
                    .sessions()
                    .map(|all| all.join(slug(&project)).join(format!("{who}.id")));
                id.ok()
                    .and_then(|file| std::fs::read_to_string(file).ok())
                    .is_some_and(|id| before.has_conversation(id.trim()))
            });
        let back = back.and_then(|()| open_again(home, &tmux, &project, &names, &before));
        return Err(match back {
            Ok(()) => {
                let (runs, conversation) = match (many, goes_on) {
                    (false, true) => ("runs", "the conversation it had"),
                    (false, false) => ("runs", "a new conversation"),
                    (true, true) => ("run", "the conversations they had"),
                    (true, false) => ("run", "new conversations"),
                };
                format!(
                    "{why}.\n{said} {runs} {} again, in {conversation}.",
                    before.name()
                )
            }
            Err(more) => {
                let (nobody, again) = match role {
                    Role::Teams => (
                        "Not every team is running now".to_owned(),
                        format!(
                            "rally begin --teams-only --teams {}",
                            sessions
                                .iter()
                                .filter_map(|s| team_number(&s.name))
                                .max()
                                .unwrap_or(1)
                        ),
                    ),
                    _ => (
                        format!("Nobody is {} now", said.replace("The", "the")),
                        "rally".to_owned(),
                    ),
                };
                format!(
                    "{why}.\nThe old one didn't start either: {more}.\n{nobody}. What's on record is kept: type `{again}` \
                     to try {} again.",
                    before.name()
                )
            }
        });
    }
    if running.is_none() || names.is_empty() {
        println!("{said} {uses} {} from the next start.", agent.name());
        return Ok(());
    }
    println!(
        "{said} now {uses} {}. {it} {has} your instructions and {shows} them to you first. `rally attach {}` opens {}.",
        agent.name(),
        sessions[0].name,
        if many { "one" } else { "it" }
    );
    Ok(())
}

/// How long a new agent is watched before it counts as open. One that refuses its settings or its account closes within
/// a second or two; one that asks the person something stays.
const STAYS: Duration = Duration::from_secs(5);

/// Closes `names` and starts them with the agent the settings now give them. An error: one of them didn't stay open.
fn open_again(
    home: &Home,
    tmux: &Tmux,
    project: &Path,
    names: &[&str],
    agent: &Agent,
) -> Result<(), String> {
    for who in names {
        // One that closed by itself is gone already.
        if tmux.sessions()?.iter().any(|session| session.name == *who) {
            tmux.run(&["kill-session", "-t", &format!("={who}")])?;
        }
        let mut started = ensure(home, tmux, project, who);
        // tmux's server ends with its last session, and refuses one that's asked of it just then.
        for _ in 0..10 {
            if !started
                .as_ref()
                .is_err_and(|why| why.contains("server exited"))
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
            started = ensure(home, tmux, project, who);
        }
        started?;
    }
    // tmux says it started whatever became of the program, so each is watched.
    let until = Instant::now() + STAYS;
    loop {
        let sessions = tmux.sessions()?;
        for who in names {
            match sessions.iter().find(|session| session.name == *who) {
                Some(session) if !session.dead => {}
                left => {
                    let words = left.map(|_| last_words(tmux, who)).unwrap_or_default();
                    let words = match words.is_empty() {
                        true => String::new(),
                        false => format!(". Its last words: {words}"),
                    };
                    return Err(format!(
                        "{} closed as soon as it started{words}",
                        agent.name()
                    ));
                }
            }
        }
        if Instant::now() >= until {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// The last line that a session's program left on its screen.
fn last_words(tmux: &Tmux, who: &str) -> String {
    let screen = tmux
        // From the start of its history: tmux's own line pushes one-line screens up there.
        .run(&[
            "capture-pane",
            "-p",
            "-J",
            "-S",
            "-",
            "-t",
            &format!("={who}:"),
        ])
        .unwrap_or_default();
    let line = screen
        .lines()
        .map(str::trim)
        // The other is ours, from `TMUX_CONF`.
        .rfind(|line| !line.is_empty() && !line.starts_with("This agent has stopped."))
        .unwrap_or_default();
    let line: String = line.chars().filter(|c| !c.is_control()).take(300).collect();
    line.trim_end_matches('.').to_owned()
}

/// One session's files of the kind that a change of agent rewrites, as they were.
struct RoleFiles {
    ours: PathBuf,
    who: String,
    before: Vec<(PathBuf, Option<String>)>,
}

/// Those of every session of `role`, in every project.
fn role_files(home: &Home, role: Role) -> Result<Vec<RoleFiles>, String> {
    let said = |why: std::io::Error| format!("can't look at the conversations: {why}");
    let mut found = Vec::new();
    for project in std::fs::read_dir(home.sessions()?).map_err(said)?.flatten() {
        let ours = project.path();
        // What isn't a project's folder has none.
        for file in std::fs::read_dir(&ours).into_iter().flatten().flatten() {
            let name = file.file_name().to_string_lossy().into_owned();
            let Some(who) = name.strip_suffix(".json").filter(|who| is_ours(who)) else {
                continue;
            };
            if Role::of(who) != role {
                continue;
            }
            let paths = [
                ours.join(format!("{who}.id")),
                ours.join(&name),
                taking_over_file(&ours, who),
            ];
            let mut before = Vec::new();
            for path in paths {
                let text = match std::fs::read_to_string(&path) {
                    Ok(text) => Some(text),
                    Err(why) if why.kind() == std::io::ErrorKind::NotFound => None,
                    Err(why) => return Err(said(why)),
                };
                before.push((path, text));
            }
            found.push(RoleFiles {
                who: who.to_owned(),
                ours: ours.clone(),
                before,
            });
        }
    }
    Ok(found)
}

/// Forgets the conversations of those sessions, and notes whose role their next ones take over.
fn begin_afresh(files: &[RoleFiles], before: &str) -> Result<(), String> {
    let before = before.to_owned();
    let told = serde_json::to_string(&TakingOver { before }).map_err(|why| why.to_string())?;
    for RoleFiles { ours, who, .. } in files {
        write(&taking_over_file(ours, who), &told)?;
        remove(&ours.join(format!("{who}.id")))?;
    }
    Ok(())
}

/// Undoes [`begin_afresh`], and what a start wrote since.
fn put_back(files: &[RoleFiles]) -> Result<(), String> {
    for (path, text) in files.iter().flat_map(|one| &one.before) {
        match text {
            Some(text) => write(path, text)?,
            None => remove(path)?,
        }
    }
    Ok(())
}

fn remove(path: &Path) -> Result<(), String> {
    match std::fs::remove_file(path) {
        Err(why) if why.kind() != std::io::ErrorKind::NotFound => {
            Err(format!("can't remove {}: {why}", path.display()))
        }
        _ => Ok(()),
    }
}

/// Asked before an agent that works is stopped. No, unless they type a yes.
fn go_on(said: &str, many: bool) -> Result<bool, String> {
    if !at_a_terminal() {
        return Err(format!(
            "{said} may be working now. Type this in a terminal, which asks first"
        ));
    }
    let (is, them, they, have) = match many {
        true => ("are", "them", "they", "haven't"),
        false => ("is", "it", "it", "hasn't"),
    };
    print!(
        "{said} {is} working now, and this stops {them}. What {they} {have} written down is lost. Go on? y/N "
    );
    std::io::Write::flush(&mut std::io::stdout()).map_err(|why| why.to_string())?;
    let mut typed = String::new();
    std::io::stdin()
        .read_line(&mut typed)
        .map_err(|why| why.to_string())?;
    Ok(["y", "yes"].contains(&typed.trim().to_lowercase().as_str()))
}

/// Starts `who` unless it's running. `true`: it wasn't.
fn ensure(home: &Home, tmux: &Tmux, project: &Path, who: &str) -> Result<bool, String> {
    if let Some(session) = tmux.sessions()?.into_iter().find(|s| s.name == who) {
        if !session.dead {
            return Ok(false);
        }
        tmux.run(&["kill-session", "-t", &format!("={who}")])?;
    }
    let settings = Settings::load(home)?.unwrap_or_default();
    let agent = settings.agent_of(who)?;
    let can = agent.can();
    let program = agent.find()?;
    let ours = home.sessions()?.join(slug(project));
    std::fs::create_dir_all(&ours)
        .map_err(|why| format!("can't make {}: {why}", ours.display()))?;
    let folder = match team_number(who) {
        Some(_) => worktree(home, project, who)?,
        None => project.to_owned(),
    };
    let role = ours.join(format!("{who}.md"));
    let check = home.worktrees()?.join(slug(project)).join(WATCHMAN);
    // Agents take a worktree of a trusted project without a word, and ask about any other folder. So it's named only once it is one: with no commit yet, from the next start on.
    let has_checkout = who == WATCHMAN
        && git(project, &["rev-parse", "--verify", "--quiet", "HEAD"]).is_ok()
        && worktree(home, project, WATCHMAN)? == check
        && setup::takes_folder(&agent, project, &check);
    let wiring = parts::wiring(home, who)?;

    let id_file = ours.join(format!("{who}.id"));
    let earlier = std::fs::read_to_string(&id_file)
        .ok()
        .map(|id| id.trim().to_owned())
        .filter(|id| agent.has_conversation(id));
    let resume = earlier.is_some();
    // One that names its own tells us once it has begun: see `saw_session`.
    let ours_to_choose = !agent.names_its_own();
    let id = earlier.unwrap_or_else(|| match ours_to_choose {
        true => uuid::Uuid::new_v4().to_string(),
        false => String::new(),
    });
    // Kept for the day the person chooses that agent again.
    if can.receive || can.resume {
        write(&id_file, &id)?;
    }
    prompts::forget(home, who);
    let watchman = address(home, WATCHMAN).unwrap_or_default();
    let mut text = role_text(who, project, settings.teams, &check, &watchman)?;
    if !can.receive {
        text += NO_MESSAGES;
    } else if !can.wake {
        text += NO_WAKE;
    }
    // Without what's only for this start, or the next would call the role changed.
    let hash = hex::encode(Sha256::digest(text.as_bytes()));
    // Until it's in a conversation, however often the start is tried.
    let over_file = taking_over_file(&ours, who);
    let over: Option<TakingOver> = std::fs::read(&over_file)
        .ok()
        .and_then(|text| serde_json::from_slice(&text).ok());
    match over {
        Some(_) if resume => {
            let _ = std::fs::remove_file(&over_file);
        }
        Some(over) => text += &taking_over(home, who, &over.before),
        None => {}
    }
    write(&role, &text)?;
    // It has this role only if it said something since it was given it: a start can fail before that.
    let has_it = |given: &Given| given.role == hash && agent.spoke_since(&id, given.at_ms);
    let (given, new_role) = match started_as(home, who).given {
        // Another agent's start says nothing about the conversation that's kept.
        given if !can.resume => (given, false),
        Some(given) if resume && has_it(&given) => (Some(given), false),
        _ => {
            let at_ms = now_ms();
            (Some(Given { role: hash, at_ms }), true)
        }
    };
    let line = if resume {
        let teams = match who {
            WATCHMAN => stopped_with_rally(home),
            _ => Vec::new(),
        };
        resumed_line(new_role.then_some(text.as_str()), &teams)
    } else {
        FIRST_LINE.to_owned()
    };

    let mut run = tmux.command();
    run.args([
        "new-session",
        "-d",
        "-s",
        who,
        "-x",
        "200",
        "-y",
        "50",
        "-c",
    ])
    .arg(&folder);
    let mut env = vec![
        (HOME_ENV.to_owned(), home.root().display().to_string()),
        (AGENT_ENV.to_owned(), who.to_owned()),
    ];
    env.extend(wiring.env);
    for (name, value) in &env {
        run.args(["-e", &format!("{name}={value}")]);
    }
    // tmux's server can hold these too, so they're taken away in front of the agent itself. Not
    // the ones just set: at `rally begin` they're in the Watchman's own session as well.
    run.args(["--", "env"]);
    for name in &wiring.unset {
        if env.iter().all(|(set, _)| set != name) {
            run.args(["-u", name]);
        }
    }
    if let Agent::Own(own) = &agent
        && let Some(variable) = &own.key_variable
    {
        // This reads the key and becomes the agent: on tmux's own command line others could see it.
        let rally = std::env::current_exe().map_err(|why| why.to_string())?;
        run.arg(rally)
            .args(["with-key", &own.key_name, variable, "--"]);
    }
    run.arg(program).args(agent.arguments(&Start {
        who,
        files: &wiring.files,
        role: &role,
        other_folder: has_checkout.then_some(check.as_path()),
        conversation: &id,
        resume,
        line: &line,
    }));
    let at_ms = now_ms();
    if can.say_begun {
        // Before it starts, since its session's start takes this away.
        prompts::starting(home, who, at_ms)?;
    }
    let out = run
        .output()
        .map_err(|why| format!("couldn't run tmux: {why}"))?;
    if out.status.success() {
        let started = Started {
            hears: can.receive,
            can: Some(can),
            to_paste: agent.to_paste(&role),
            at_ms,
            given,
            has_token: true,
        };
        write(
            &ours.join(format!("{who}.json")),
            &serde_json::to_string(&started).map_err(|why| why.to_string())?,
        )?;
        Ok(true)
    } else {
        Err(format!(
            "couldn't start {who}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

fn window_app(settings: &Settings) -> Result<Option<&'static str>, String> {
    let has = |program: &str| terminal::find(program).is_some();
    terminal::choose(&settings.terminal, &Desktop::here(), has)
}

/// Opens a window for each of `names` that no screen shows, and gives those it opened: none when
/// there's nowhere to open one.
fn show(
    home: &Home,
    tmux: &Tmux,
    settings: &Settings,
    names: &[String],
) -> Result<Vec<String>, String> {
    let sessions = tmux.sessions()?;
    let hidden: Vec<&String> = names
        .iter()
        .filter(|name| sessions.iter().any(|s| s.name == **name && !s.shown))
        .collect();
    let Some(app) = window_app(settings)? else {
        return Ok(Vec::new());
    };
    let rally = std::env::current_exe().map_err(|why| why.to_string())?;
    let scratch = home.sessions()?;
    for name in &hidden {
        // Through `env`: some apps run the command from a server with an environment of its own.
        let command = [
            "env".to_owned(),
            format!("{HOME_ENV}={}", home.root().display()),
            rally.display().to_string(),
            "attach".to_owned(),
            (*name).clone(),
        ];
        terminal::open(app, name, &command, &scratch)?;
    }
    Ok(hidden.into_iter().cloned().collect())
}

/// A role file with its slots filled in. One left over is a mistake in the file.
fn role_text(
    who: &str,
    project: &Path,
    teams: u8,
    check: &Path,
    watchman: &str,
) -> Result<String, String> {
    let kind = team_number(who).map_or(who, |_| "team");
    let text = ROLES
        .iter()
        .find(|(name, _)| *name == kind)
        .map(|(_, text)| *text)
        .ok_or_else(|| format!("there's no agent called {who:?}"))?;
    let github =
        git(project, &["remote", "get-url", "origin"]).is_ok_and(|url| url.contains("github.com"));
    let (head, evidence) = if github {
        ("`rally head`", "--evidence \"<what `rally head` printed>\"")
    } else {
        (
            "`git rev-parse HEAD`",
            "--not-checkable --evidence \"commit <full commit>\"",
        )
    };
    Ok(text
        .replace("{{TEAM}}", who)
        .replace("{{TEAMS}}", &teams.to_string())
        .replace("{{PROJECT_DIR}}", &project.display().to_string())
        .replace("{{CHECK_DIR}}", &check.display().to_string())
        .replace("{{WATCHMAN_ADDRESS}}", watchman)
        .replace("{{HEAD}}", head)
        .replace("{{EVIDENCE}}", evidence))
}

/// Whether `who` is one of Rally's own agents, started as one that can't be sent messages.
pub fn cannot_hear(home: &Home, who: &str) -> bool {
    is_ours(who) && !started_as(home, who).can().receive
}

/// Why what Rally sends `who` by itself, such as the digest, doesn't do its work. `None`: it does, or `who` was never
/// started.
pub fn unsent(home: &Home, who: &str) -> Option<&'static str> {
    let can = started_as(home, who).can();
    match can {
        _ if !can.receive => Some("agent can't be sent messages"),
        _ if late_to_tell(home, who) => Some(
            "agent hasn't told Rally which conversation is its own, so it can't be sent messages",
        ),
        _ if !can.wake => {
            Some("agent isn't woken by messages, and has them only when it next works")
        }
        _ => None,
    }
}

/// Whether `who` has had time to begin, and Rally still doesn't know its conversation.
fn late_to_tell(home: &Home, who: &str) -> bool {
    let at_ms = started_as(home, who).at_ms;
    at_ms > 0 && now_ms() - at_ms >= STARTING_MS && address(home, who).is_none()
}

fn is_ours(who: &str) -> bool {
    who == WATCHMAN || who == LAMPLIGHTER || team_number(who).is_some()
}

/// Where Marshal delivers to `who`: the id its session was started with. `None`: it
/// has never been started in the project now being worked on, or its agent can't be sent messages.
pub fn address(home: &Home, who: &str) -> Option<String> {
    if !started_as(home, who).can().receive {
        return None;
    }
    let project = running(home).ok()??;
    let file = home
        .sessions()
        .ok()?
        .join(slug(&project))
        .join(format!("{who}.id"));
    let id = std::fs::read_to_string(file).ok()?.trim().to_owned();
    (!id.is_empty()).then_some(id)
}

/// [`address`], for something `who` did at `at_ms` (RAL-289). Every project's first team is `team-1`, so it's
/// `None` when another project was being worked on then: today's `team-1` isn't the one that did it.
pub fn address_of_then(home: &Home, who: &str, at_ms: i64) -> Option<String> {
    let now = read_running(home).ok()??;
    let then = now.before.iter().find(|(_, until)| at_ms < *until);
    if !is_ours(who) || then.is_some_and(|(project, _)| *project != now.project) {
        return None;
    }
    address(home, who)
}

/// How a session was started, in `<agent>.json` beside its role. The settings may have changed since.
#[derive(Serialize, Deserialize)]
struct Started {
    /// Whether it can be sent messages: all that a Rally before RAL-345 wrote, and what it reads.
    hears: bool,
    #[serde(default)]
    can: Option<Can>,
    /// The first message, when the person has to give it by hand.
    to_paste: Option<String>,
    /// When, in milliseconds since the Unix epoch.
    #[serde(default)]
    at_ms: i64,
    /// The role its conversation was last given. 0.1.0 didn't keep it.
    #[serde(default)]
    given: Option<Given>,
    /// Whether it gives Marshal our token. One that 0.1.0 opened doesn't.
    #[serde(default)]
    has_token: bool,
}

impl Started {
    fn can(&self) -> Can {
        self.can
            .unwrap_or(if self.hears { Can::ALL } else { Can::NONE })
    }
}

#[derive(Serialize, Deserialize)]
struct Given {
    /// The SHA-256 of its text.
    role: String,
    /// Just before the start that gave it.
    at_ms: i64,
}

fn started_as(home: &Home, who: &str) -> Started {
    let read = || {
        let file = home
            .sessions()
            .ok()?
            .join(slug(&running(home).ok()??))
            .join(format!("{who}.json"));
        serde_json::from_str(&std::fs::read_to_string(file).ok()?).ok()
    };
    read().unwrap_or(Started {
        hears: true,
        can: None,
        to_paste: None,
        at_ms: 0,
        given: None,
        has_token: false,
    })
}

/// Writes down that each of `names` was started by an agent that can do only what `can` says.
#[cfg(test)]
pub(crate) fn started_for_test(home: &Home, names: &[&str], can: &str) {
    let project = Path::new("/p/app");
    save_running(home, project).unwrap();
    let ours = home.sessions().unwrap().join(slug(project));
    std::fs::create_dir_all(&ours).unwrap();
    for who in names {
        let text = format!(r#"{{"hears": true, "can": {can}, "to_paste": null, "at_ms": 1}}"#);
        write(&ours.join(format!("{who}.json")), &text).unwrap();
        write(&ours.join(format!("{who}.id")), &format!("{who}-id")).unwrap();
    }
}

// ---- The project ----

/// The folder `rally` was typed in, or the top of the git repository it's in.
fn project_here() -> Result<PathBuf, String> {
    let here =
        std::env::current_dir().map_err(|why| format!("can't tell which folder this is: {why}"))?;
    Ok(git(&here, &["rev-parse", "--show-toplevel"]).map_or(here, PathBuf::from))
}

/// Why teams can't have copies of `project`, which has no commit, and what to do about it.
fn no_copies(project: &Path) -> String {
    let shown = project.display();
    let inside = repositories_in(project);
    if inside.is_empty() {
        return format!(
            "teams each work in their own copy of a git repository, and {shown} isn't one with a commit in it \
             yet. Ask the person whether to make one."
        );
    }
    // A repository made around others has only links to them, so a team's copy would hold empty folders.
    let some = inside
        .iter()
        .take(8)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    let more = if inside.len() > 8 { " and more" } else { "" };
    format!(
        "Rally works in one project at a time, and {shown} holds these git repositories: \
         {some}{more}. Don't run `git init` here. Ask the person which one to work on, and have them type \
         `rally stop`, then `rally` in its folder."
    )
}

/// The folders directly in `dir` that are git repositories, by name.
fn repositories_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.path().join(".git").exists())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// A folder name for a project: its own, and enough of its path's hash to be the only one.
fn slug(project: &Path) -> String {
    let name: String = project
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .take(40)
        .collect();
    format!("{name}-{}", short_hash(project))
}

fn short_hash(path: &Path) -> String {
    hex::encode(&Sha256::digest(path.as_os_str().as_encoded_bytes())[..4])
}

/// The team's own worktree, made at the project's newest commit the first time.
fn worktree(home: &Home, project: &Path, who: &str) -> Result<PathBuf, String> {
    let path = home.worktrees()?.join(slug(project)).join(who);
    if path.join(".git").exists() {
        return Ok(path);
    }
    let text = path.display().to_string();
    // Forced only past a worktree git still lists here and whose folder is gone.
    git(
        project,
        &["worktree", "add", "--force", "--detach", &text, "HEAD"],
    )
    .map(|_| path)
    .map_err(|why| format!("couldn't make {who}'s copy of the project: {why}"))
}

fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .map_err(|why| format!("couldn't run git: {why}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_owned())
    }
}

/// The folder's name of the project Rally runs in.
pub fn project_name(home: &Home) -> Option<String> {
    let project = running(home).ok().flatten()?;
    Some(project.file_name()?.to_string_lossy().into_owned())
}

pub(crate) fn running(home: &Home) -> Result<Option<PathBuf>, String> {
    Ok(read_running(home)?.map(|running| running.project))
}

fn read_running(home: &Home) -> Result<Option<Running>, String> {
    let path = home.sessions()?.join("project.json");
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(why) if why.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(why) => return Err(format!("can't read {}: {why}", path.display())),
    };
    serde_json::from_str::<Running>(&text)
        .map(Some)
        .map_err(|why| format!("{} can't be read: {why}", path.display()))
}

fn save_running(home: &Home, project: &Path) -> Result<(), String> {
    // One that can't be read is replaced, as before.
    let mut before = Vec::new();
    if let Ok(Some(earlier)) = read_running(home) {
        before = earlier.before;
        if earlier.project != project {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |since| since.as_millis() as i64);
            before.push((earlier.project, now));
            let extra = before.len().saturating_sub(BEFORE_KEPT);
            before.drain(..extra);
        }
    }
    let running = Running {
        project: project.to_owned(),
        before,
    };
    let text = serde_json::to_string(&running).map_err(|why| why.to_string())?;
    write(&home.sessions()?.join("project.json"), &text)
}

fn write(path: &Path, text: &str) -> Result<(), String> {
    crate::access::write_private(path, text.as_bytes()).map_err(|why| why.to_string())
}

// ---- The ledger ----

/// Opens the rally, through this same program, as whoever ran `begin`. One that is already open
/// under the same name is left as it is.
fn open_rally(
    home: &Home,
    name: &str,
    projects: &[String],
    teams: &[String],
) -> Result<Value, String> {
    let rallies = ledger(home, &["rallies".to_owned()])?;
    let open = &rallies["open"];
    if !open.is_null() {
        return if open["name"] == json!(name) {
            Ok(json!("already open"))
        } else {
            Err(format!(
                "the rally {} is still open: close it with `rally close-rally`, or use its name",
                open["name"]
            ))
        };
    }
    let mut args = vec!["open-rally".to_owned(), format!("--name={name}")];
    args.extend(
        projects
            .iter()
            .map(|project| format!("--project={project}")),
    );
    args.extend(teams.iter().map(|team| format!("--team={team}")));
    ledger(home, &args)?;
    Ok(json!("opened"))
}

/// What `rally view` found (RAL-306).
pub enum Dashboard {
    /// Rally's own viewer is up, with these settings, after doing this.
    Up(view::Settings, Vec<String>),
    /// `--stop` ended this many viewers that Rally had left behind.
    Stopped(usize),
}

/// `rally view` on the Rally at `home`. It never starts a viewer apart from Rally's own, and waits for a start or
/// a stop that's under way.
pub fn dashboard(
    home: &Home,
    given: &view::Settings,
    restart: bool,
    stop: bool,
) -> Result<Dashboard, String> {
    if given.bind.is_some() {
        return Err("Rally chooses its dashboard's address itself, so leave out --bind".to_owned());
    }
    let programs = parts::Programs {
        rally: std::env::current_exe().map_err(|why| why.to_string())?,
        ..Default::default()
    };
    let parts = parts::Set::new(home, &programs);
    // Looking makes no folders.
    let _lock = if home.root().join("sessions").is_dir() {
        Some(Lock::wait(home)?)
    } else {
        None
    };
    match (parts.up()?, stop) {
        (true, true) => Err(
            "Rally's dashboard stays up while Rally runs. `rally restart viewer` starts it again, \
             and `rally stop` stops all of Rally."
                .to_owned(),
        ),
        (false, true) => parts.end_strays().map(Dashboard::Stopped),
        (false, false) => Err("Rally isn't running. Type `rally` to start it.".to_owned()),
        (true, false) => parts
            .dashboard(given, restart)
            .map(|(settings, notes)| Dashboard::Up(settings, notes)),
    }
}

/// Opens the dashboard in the browser. `None`: it couldn't. Inside, the code to paste, unless a browser is signed in
/// already.
fn open_dashboard(home: &Home) -> Option<Option<String>> {
    let out = rally(home)
        .ok()?
        .arg("view")
        .stdin(Stdio::null())
        .output()
        .ok()?;
    let done: Value = serde_json::from_slice(&out.stdout).ok()?;
    if done["opened"] != json!(true) {
        return None;
    }
    let code = done["code"].as_str().map(str::to_owned);
    Some(code.filter(|_| done["signed_in"] != json!(true)))
}

/// This same program, on this Rally: as the agent whose session this is, or as the person,
/// whose shell may be set up for another ledger.
fn rally(home: &Home) -> Result<Command, String> {
    let rally = std::env::current_exe().map_err(|why| why.to_string())?;
    let mut run = Command::new(rally);
    run.env_remove("RALLY_DB");
    if std::env::var_os(AGENT_ENV).is_none() {
        run.env("RALLY_CONFIG", parts::person_pairing(home))
            .env("RALLY_NAME", parts::PERSON);
    }
    Ok(run)
}

fn ledger(home: &Home, args: &[String]) -> Result<Value, String> {
    let out = rally(home)?
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|why| why.to_string())?;
    if !out.status.success() {
        let why = String::from_utf8_lossy(&out.stderr);
        return Err(why.trim().trim_start_matches("rally: ").to_owned());
    }
    serde_json::from_slice(&out.stdout).map_err(|why| format!("the ledger's answer: {why}"))
}

// ---- tmux ----

struct Tmux {
    program: PathBuf,
    socket: PathBuf,
    conf: PathBuf,
}

impl Tmux {
    fn new(home: &Home) -> Result<Self, String> {
        let sessions = home.sessions()?;
        let conf = sessions.join("tmux.conf");
        if std::fs::read_to_string(&conf).ok().as_deref() != Some(TMUX_CONF) {
            write(&conf, TMUX_CONF)?;
        }
        Ok(Self {
            program: tmux_program()?,
            socket: socket(&sessions)?,
            conf,
        })
    }

    /// tmux with nothing of the session `rally` was typed in: its server hands its own environment
    /// to every agent.
    fn command(&self) -> Command {
        let mut command = Command::new(&self.program);
        for (name, _) in std::env::vars_os() {
            if name.to_str().is_some_and(is_another_session_s) {
                command.env_remove(&name);
            }
        }
        command
            .arg("-f")
            .arg(&self.conf)
            .arg("-S")
            .arg(&self.socket);
        command
    }

    fn run(&self, args: &[&str]) -> Result<String, String> {
        let out = self
            .command()
            .args(args)
            .output()
            .map_err(|why| format!("couldn't run tmux: {why}"))?;
        if out.status.success() {
            Ok(String::from_utf8_lossy(&out.stdout).into_owned())
        } else {
            Err(String::from_utf8_lossy(&out.stderr).trim().to_owned())
        }
    }

    /// The sessions there are; none when the server isn't running.
    fn sessions(&self) -> Result<Vec<Session>, String> {
        const FORMAT: &str = "#{session_name} #{pane_dead} #{session_attached} #{window_activity}";
        match self.run(&["list-panes", "-a", "-F", FORMAT]) {
            Ok(text) => Ok(text.lines().filter_map(session).collect()),
            // The last: a server whose last session has just ended, on its way out.
            Err(why)
                if [
                    "no server running",
                    "error connecting",
                    "no current target",
                    "server exited",
                ]
                .iter()
                .any(|none| why.contains(none)) =>
            {
                Ok(Vec::new())
            }
            Err(why) => Err(format!("tmux can't say what's running: {why}")),
        }
    }
}

fn session(line: &str) -> Option<Session> {
    let mut words = line.split(' ');
    Some(Session {
        name: words.next().filter(|name| !name.is_empty())?.to_owned(),
        dead: words.next()? == "1",
        shown: words.next()? != "0",
        active: words.next()?.parse::<i64>().ok()? * 1000,
    })
}

/// Variables that tie a program to the agent session, Marshal or Rally it was started from.
fn is_another_session_s(name: &str) -> bool {
    agent::is_a_session_s(name)
        || name == "TMUX_PANE"
        || ["MARSHAL_", "MYKO_", "RALLY_"]
            .iter()
            .any(|start| name.starts_with(start))
}

/// The tmux shipped beside `rally`, or else the one on the `PATH`.
fn tmux_program() -> Result<PathBuf, String> {
    std::env::current_exe()
        .ok()
        .and_then(|rally| {
            let bin = rally.canonicalize().ok()?.parent()?.to_owned();
            Some(bin.parent()?.join("lib/rally/tmux/bin/tmux"))
        })
        .filter(|path| terminal::is_program(path))
        .or_else(|| terminal::find("tmux"))
        .ok_or_else(|| "Rally needs tmux, and it isn't installed".to_owned())
}

/// The socket, in Rally's home, or in a short private folder when that path is too long for one:
/// macOS allows 104 bytes.
fn socket(sessions: &Path) -> Result<PathBuf, String> {
    let path = sessions.join("tmux.sock");
    if path.as_os_str().len() < 100 {
        return Ok(path);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _};
        let me = rustix::process::getuid().as_raw();
        let dir = PathBuf::from(format!("/tmp/rally-{me}"));
        match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
            Err(why) if why.kind() != std::io::ErrorKind::AlreadyExists => {
                return Err(format!("can't make {}: {why}", dir.display()));
            }
            _ => {}
        }
        // Anyone can make a name in /tmp first.
        let meta = std::fs::symlink_metadata(&dir).map_err(|why| why.to_string())?;
        if !meta.is_dir() || meta.uid() != me || meta.mode() & 0o077 != 0 {
            return Err(format!("{} isn't a private folder of yours", dir.display()));
        }
        Ok(dir.join(format!("{}.sock", short_hash(sessions))))
    }
    #[cfg(not(unix))]
    Err("Rally runs on Linux and macOS".to_owned())
}

/// Held while sessions are started or stopped, so two `rally`s typed at once start one of each.
struct Lock(#[allow(dead_code)] std::fs::File);

impl Lock {
    fn take(home: &Home) -> Result<Self, String> {
        let path = home.sessions()?.join("lock");
        let bad = |why: std::io::Error| format!("can't lock {}: {why}", path.display());
        let file = std::fs::File::create(&path).map_err(bad)?;
        file.lock().map_err(bad)?;
        Ok(Self(file))
    }

    /// As [`Lock::take`], saying so if it has to wait.
    fn wait(home: &Home) -> Result<Self, String> {
        let path = home.sessions()?.join("lock");
        if std::fs::File::create(&path).is_ok_and(|file| file.try_lock().is_err()) {
            eprintln!("Rally is starting or stopping. Waiting for it …");
        }
        Self::take(home)
    }
}

/// Whether a person is there to see a session: `rally` in a pipe or a script opens nothing.
pub fn at_a_terminal() -> bool {
    std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_says_why_each_team_stopped() {
        let words = |gone: Value| {
            status_words(&json!({
                "running": true,
                "agents": [
                    {"name": "team-1", "ok": false},
                    {"name": "team-2", "ok": true, "on_a_screen": false,
                     "waiting_for_you": {"kind": "permission_prompt", "at_ms": now_ms()}},
                ],
                "stopped_with_rally": gone,
            }))
        };
        let one = words(json!(["team-3"]));
        for wanted in [
            "team-1        ended with an error; `rally begin --teams-only --teams 2` starts it again\n",
            "team-2        running, hidden, waiting for your answer: it asked just now\n",
            "team-3 stopped when Rally did: ask the Watchman to start it again (`rally begin --teams-only --teams 3`)\n",
        ] {
            assert!(one.contains(wanted), "{wanted}{one}");
        }
        let two = words(json!(["team-3", "team-4"]));
        assert!(
            two.contains(
                "team-3, team-4 stopped when Rally did: ask the Watchman to start them again"
            ),
            "{two}"
        );
    }

    /// RAL-289: `team-1` of the project worked on now never gets what another project's `team-1` asked for.
    #[test]
    fn an_agent_is_found_only_for_what_its_own_project_did() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home::at(dir.path().join("home"));
        let (one, two) = (Path::new("/work/one"), Path::new("/work/two"));
        for (project, id) in [(one, "id-one"), (two, "id-two")] {
            let ours = home.sessions().unwrap().join(slug(project));
            std::fs::create_dir_all(&ours).unwrap();
            std::fs::write(ours.join("team-1.id"), id).unwrap();
        }
        let found = |at_ms: i64| address_of_then(&home, "team-1", at_ms);
        assert_eq!(found(5), None, "nothing was ever started");
        save_running(&home, one).unwrap();
        save_running(&home, one).unwrap();
        assert_eq!(found(5).as_deref(), Some("id-one"));
        for who in ["team-0", "team-99", "../one/team-1", "calm-otter", "team-2"] {
            assert_eq!(address_of_then(&home, who, 5), None, "{who}");
        }

        save_running(&home, two).unwrap();
        let until = read_running(&home).unwrap().unwrap().before[0].1;
        assert_eq!(found(until - 1), None, "the other project's team asked");
        assert_eq!(found(until).as_deref(), Some("id-two"));
        std::thread::sleep(Duration::from_millis(5));
        save_running(&home, one).unwrap();
        assert_eq!(found(until - 1).as_deref(), Some("id-one"), "back to it");
        assert_eq!(found(until), None);
    }

    #[test]
    fn a_session_that_hasn_t_come_yet_isn_t_one_that_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home::at(dir.path().join("home"));
        let project = Path::new("/work/one");
        let ours = home.sessions().unwrap().join(slug(project));
        std::fs::create_dir_all(&ours).unwrap();
        save_running(&home, project).unwrap();
        let watchman = [session("watchman 0 1 0").unwrap()];
        let lamp = |sessions: &[Session], at| not_yet(&home, LAMPLIGHTER, sessions, at);
        assert_eq!(lamp(&watchman, 1_000), None, "no start is known");

        std::fs::write(start_file(&home).unwrap(), "1000").unwrap();
        assert_eq!(not_yet(&home, WATCHMAN, &[], 1_001), Some("starting"));
        assert_eq!(lamp(&[], 1_001), Some("starting"));
        // Past that, the Watchman never came, and the Lamplighter waits only while there's a Watchman.
        let later = 1_000 + STARTING_MS;
        assert_eq!(not_yet(&home, WATCHMAN, &[], later), None);
        assert_eq!(lamp(&[], later), None);
        assert_eq!(lamp(&watchman, later), Some("waiting"));

        // Started since, and not there now: it stopped. A start before this one says nothing.
        let started = |at_ms: i64| {
            let text = json!({"hears": true, "to_paste": null, "at_ms": at_ms}).to_string();
            std::fs::write(ours.join("lamplighter.json"), text).unwrap();
        };
        started(999);
        assert_eq!(lamp(&watchman, 1_001), Some("starting"));
        started(1_000);
        assert_eq!(lamp(&watchman, 1_001), None);
        assert_eq!(lamp(&watchman, later), None);
    }

    /// tmux takes about 16 KB for a whole command, with the agent's arguments and variables in it.
    #[test]
    fn the_longest_first_message_fits_what_tmux_takes() {
        let teams: Vec<String> = (1..=MAX_TEAMS).map(team).collect();
        for (name, role) in ROLES {
            let line = resumed_line(Some(role), &teams);
            assert!(line.len() < 10_000, "{name}: {}", line.len());
        }
        assert_eq!(resumed_line(None, &[]), RESUMED_LINE);
    }

    #[test]
    fn a_team_from_before_the_start_waits_and_one_started_since_has_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home::at(dir.path().join("home"));
        let project = Path::new("/work/one");
        let ours = home.sessions().unwrap().join(slug(project));
        std::fs::create_dir_all(&ours).unwrap();
        save_running(&home, project).unwrap();
        let started = |at_ms: i64| {
            let text = json!({"hears": true, "to_paste": null, "at_ms": at_ms}).to_string();
            std::fs::write(ours.join("team-1.json"), text).unwrap();
        };
        let waits = |who| waits_for_the_watchman(&home, who);
        started(999);
        assert!(!waits("team-1"), "no start is known");
        std::fs::write(begun_file(&home).unwrap(), "1000").unwrap();
        assert!(waits("team-1"));
        assert!(!waits("team-2"), "it never ran");
        // The Watchman alone came back later, which says nothing about the teams.
        started(1_500);
        std::fs::write(start_file(&home).unwrap(), "2000").unwrap();
        assert!(!waits("team-1"));
    }

    /// RAL-348: one that names its own conversation can be sent nothing until its hook has said which it is.
    #[test]
    fn one_that_hasn_t_told_its_conversation_is_said() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home::at(dir.path().join("home"));
        started_for_test(&home, &[WATCHMAN], r#"{"receive": true, "wake": true}"#);
        assert_eq!(unsent(&home, WATCHMAN), None);
        let ours = home.sessions().unwrap().join(slug(Path::new("/p/app")));
        std::fs::write(ours.join("watchman.id"), "").unwrap();
        assert!(unsent(&home, WATCHMAN).unwrap().contains("hasn't told"));
        let text = json!({"hears": true, "to_paste": null, "at_ms": now_ms()}).to_string();
        std::fs::write(ours.join("watchman.json"), text).unwrap();
        assert_eq!(unsent(&home, WATCHMAN), None, "it's only starting");
    }

    /// An answer for one is recorded, and never tried again (RAL-290).
    #[test]
    fn an_answer_waits_in_the_record_for_an_agent_that_can_t_be_sent_messages() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home::at(dir.path().join("home"));
        let project = Path::new("/work/one");
        let ours = home.sessions().unwrap().join(slug(project));
        std::fs::create_dir_all(&ours).unwrap();
        std::fs::write(
            ours.join("team-1.json"),
            r#"{"hears": false, "to_paste": null}"#,
        )
        .unwrap();
        save_running(&home, project).unwrap();
        assert!(cannot_hear(&home, "team-1") && !cannot_hear(&home, "team-2"));
        // What an older Rally wrote says one thing for all of them.
        assert!(unsent(&home, "team-1").is_some() && unsent(&home, "team-2").is_none());
        assert!(!cannot_hear(&home, "calm-otter"));

        let send = |names: &[&str]| {
            let asker = crate::answers::Asker {
                names: names.iter().map(|name| (*name).to_owned()).collect(),
                at_ms: 5,
            };
            // Nothing listens there: it's said without asking Marshal.
            let nowhere = "ws://127.0.0.1:1";
            crate::answers::through_marshal(nowhere, Some(&home), &asker, &json!({}), "blue")
        };
        let crate::marshal::Sent::Failed(why) = send(&["team-1"]) else {
            panic!("it would be tried again");
        };
        assert!(why.contains("takes no messages"), "{why}");
        assert!(matches!(
            send(&["team-2"]),
            crate::marshal::Sent::NotHere(_)
        ));
    }

    #[test]
    fn every_role_s_slots_are_filled() {
        for who in [WATCHMAN, LAMPLIGHTER, "team-3"] {
            let text =
                role_text(who, Path::new("/nowhere/app"), 4, Path::new("/w"), "an-id").unwrap();
            assert!(!text.contains("{{"), "{who}: a slot is left in {text}");
        }
        assert!(role_text("team-0", Path::new("/"), 4, Path::new("/w"), "").is_err());
        assert!(role_text("cook", Path::new("/"), 4, Path::new("/w"), "").is_err());
    }

    /// RAL-332: a yes to `git init` around other repositories gives every team empty folders.
    #[test]
    fn a_folder_of_repositories_is_never_offered_git_init() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("notes")).unwrap();
        let said = no_copies(dir.path());
        assert!(
            said.ends_with("Ask the person whether to make one."),
            "{said}"
        );
        for name in ["web", "app"] {
            let inside = dir.path().join(name);
            std::fs::create_dir(&inside).unwrap();
            git(&inside, &["init", "-q"]).unwrap();
        }
        let said = no_copies(dir.path());
        assert!(
            said.contains("repositories: app, web. Don't run `git init` here."),
            "{said}"
        );
        assert!(
            !said.contains("notes") && !said.contains("whether to make one"),
            "{said}"
        );
    }

    #[test]
    fn two_projects_of_one_name_are_kept_apart() {
        let (a, b) = (slug(Path::new("/a/my app")), slug(Path::new("/b/my app")));
        assert!(a.starts_with("myapp-") && b.starts_with("myapp-"));
        assert_ne!(a, b);
    }

    #[test]
    fn only_the_starting_session_s_variables_are_dropped() {
        for name in [
            "CLAUDECODE",
            "CLAUDE_CODE_SESSION_ID",
            "MARSHAL_BIND",
            "RALLY_DB",
        ] {
            assert!(is_another_session_s(name), "{name}");
        }
        for name in [
            "CLAUDE_CONFIG_DIR",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "ANTHROPIC_API_KEY",
            "HOME",
        ] {
            assert!(!is_another_session_s(name), "{name}");
        }
    }

    #[test]
    fn a_quiet_agent_s_time_is_said_in_words() {
        let said = [0, 59_000, 60_000, 14 * 60_000, 119 * 60_000, 120 * 60_000].map(ago);
        let wanted = [
            "just now",
            "just now",
            "1 min ago",
            "14 min ago",
            "119 min ago",
            "2 hours ago",
        ];
        assert_eq!(said, wanted);
    }

    #[test]
    fn a_tmux_line_is_read_whole_or_not_at_all() {
        let row = session("team-1 1 0 1798648000").unwrap();
        assert_eq!(
            (row.name.as_str(), row.dead, row.shown, row.active),
            ("team-1", true, false, 1_798_648_000_000)
        );
        assert_eq!(session(""), None);
        assert_eq!(session("team-1"), None);
        assert_eq!(session("team-1 1 0"), None);
    }
}
