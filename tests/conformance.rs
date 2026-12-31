//! What every agent file in `agents/` must show (RAL-347): each thing it says the agent can do works, with a stand-in for
//! that program in `agents/<file's name>.py`, and each thing it can't is said. A new agent file has no test of its own to
//! write, only a stand-in.
//!
//! Messages go through the real Marshal when `RALLY_TEST_MARSHAL_BIN` names a folder with it. Without it, that one step
//! isn't tried.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use rally::agent::Agent;
use rally::home::Home;
use rally::own_marshal::OwnMarshal;
use serde_json::{Value, json};

const MARSHAL: &str = include_str!("stand_in_marshal.py");
const KEY: &str = "sk-made-up-0123456789";

struct Trial {
    dir: tempfile::TempDir,
    marshal: PathBuf,
}

impl Trial {
    fn new(agent: &Agent) -> Self {
        let dir = tempfile::Builder::new().prefix("rl").tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let real = std::env::var_os("RALLY_TEST_MARSHAL_BIN").map(PathBuf::from);
        let trial = Self {
            marshal: real.unwrap_or(root.join("marshal")),
            dir,
        };
        for folder in ["bin", "marshal", "h/keys", "app", "home", "stand-in"] {
            std::fs::create_dir_all(trial.path(folder)).unwrap();
        }
        let mut programs = vec![
            ("marshal/marshal-daemon".to_owned(), MARSHAL.to_owned()),
            ("marshal/marshal-shim".to_owned(), MARSHAL.to_owned()),
        ];
        for agent in Agent::all() {
            let file = format!("tests/agents/{}.py", agent.key_name());
            let stand_in = std::fs::read_to_string(&file)
                .unwrap_or_else(|why| panic!("{} needs a stand-in, {file}: {why}", agent.name()));
            programs.push((format!("bin/{}", agent.program()), stand_in));
        }
        for (path, text) in programs {
            let path = trial.path(&path);
            std::fs::write(&path, text).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let settings = json!({"teams": 1, "terminal": "none", "allow_rally_commands": true, "agent": agent.key_name()});
        std::fs::write(trial.path("h/settings.json"), settings.to_string()).unwrap();
        let git = |args: &[&str]| {
            let done = Command::new("git")
                .current_dir(trial.path("app"))
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .status();
            assert!(done.unwrap().success());
        };
        git(&["init", "-q"]);
        git(&["commit", "-q", "--allow-empty", "-m", "1"]);
        trial
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().canonicalize().unwrap().join(name)
    }

    fn command(&self, program: &str) -> Command {
        let mut command = Command::new(program);
        let path = std::env::var("PATH").unwrap();
        for (name, _) in std::env::vars() {
            // As the person's own terminal, with no agent's session or settings around it.
            if [
                "RALLY_",
                "MARSHAL_",
                "CLAUDE",
                "CODEX",
                "TMUX",
                "ANTHROPIC_",
                "OPENAI_",
            ]
            .iter()
            .any(|start| name.starts_with(start))
            {
                command.env_remove(name);
            }
        }
        command
            .current_dir(self.path("app"))
            .env("PATH", format!("{}:{path}", self.path("bin").display()))
            .env("HOME", self.path("home"))
            .env("RALLY_HOME", self.path("h"))
            .env("STAND_IN", self.path("stand-in"))
            .env("RALLY_MARSHAL_BIN", &self.marshal)
            .env("RALLY_POSTGRES_BIN", rally::scratch_pg::bin_dir());
        command
    }

    fn rally(&self, args: &[&str]) -> Output {
        let mut rally = self.command(env!("CARGO_BIN_EXE_rally"));
        rally.args(args).output().unwrap()
    }

    fn outer(&self, args: &[&str]) -> Output {
        let mut tmux = self.command("tmux");
        tmux.args(["-f", "/dev/null", "-S"])
            .arg(self.path("outer.sock"));
        tmux.args(args).output().expect("tmux is installed")
    }

    /// Types `rally` in a terminal of its own, which stays open after it.
    fn type_rally(&self, terminal: &str) {
        let line = format!("'{}'; sleep 300", env!("CARGO_BIN_EXE_rally"));
        let size = ["-x", "200", "-y", "50"];
        let args = [
            &["new-session", "-d", "-s", terminal],
            &size[..],
            &["sh", "-c", &line],
        ]
        .concat();
        let done = self.outer(&args);
        assert!(done.status.success(), "{}", said(&done));
    }

    fn screen(&self, terminal: &str) -> String {
        said(&self.outer(&["capture-pane", "-p", "-J", "-t", terminal]))
    }

    /// The last thing that happened to `who` called `event`, once it has happened `times` times.
    fn event(&self, who: &str, event: &str, times: usize) -> Value {
        let look = || {
            let text = std::fs::read_to_string(self.path("stand-in/log")).unwrap_or_default();
            let all = text
                .lines()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok());
            let all: Vec<Value> = all
                .filter(|one| one["who"] == who && one["event"] == event)
                .collect();
            (all.len() >= times).then(|| all[times - 1].clone())
        };
        self.until(&format!("{who} {event}, {times}"), look)
    }

    fn until<T>(&self, what: &str, look: impl Fn() -> Option<T>) -> T {
        let until = Instant::now() + Duration::from_secs(60);
        loop {
            if let Some(got) = look() {
                return got;
            }
            assert!(
                Instant::now() < until,
                "never: {what}\n{}\n{}",
                self.screen("one"),
                self.status()
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn status(&self) -> String {
        said(&self.rally(&["status"]))
    }

    /// The part of `rally status` for `who`.
    fn row(&self, who: &str) -> Value {
        let status = said(&self.rally(&["status", "--json"]));
        let status: Value = serde_json::from_str(&status).unwrap();
        let agents = status["agents"].as_array().unwrap().iter();
        let row = agents.clone().find(|agent| agent["name"] == who);
        row.unwrap_or_else(|| panic!("no {who} in {status}"))
            .clone()
    }
}

impl Drop for Trial {
    fn drop(&mut self) {
        self.rally(&["stop"]);
        for socket in ["h/sessions/tmux.sock", "outer.sock"] {
            let mut tmux = Command::new("tmux");
            let _ = tmux
                .arg("-S")
                .arg(self.path(socket))
                .arg("kill-server")
                .output();
        }
    }
}

fn said(out: &Output) -> String {
    let [out, err] = [&out.stdout, &out.stderr].map(|text| String::from_utf8_lossy(text));
    format!("{out}{err}")
}

#[test]
fn every_agent_does_what_its_file_says() {
    // One each, side by side: each has a Rally of its own.
    std::thread::scope(|scope| {
        for agent in Agent::all() {
            scope.spawn(move || conforms(&agent));
        }
    });
}

/// RAL-354: a role goes from each agent to each other and back, after a long run, and nothing in force is lost.
#[test]
fn a_role_goes_from_each_agent_to_each_other() {
    std::thread::scope(|scope| {
        for from in Agent::all() {
            for to in Agent::all().filter(|to| *to != from) {
                let from = from.clone();
                scope.spawn(move || hands_over(&from, &to));
            }
        }
    });
}

fn hands_over(from: &Agent, to: &Agent) {
    let name = format!("{} to {}", from.name(), to.name());
    let trial = Trial::new(from);
    let records = |who: &str, args: &[&str]| {
        let mut rally = trial.command(env!("CARGO_BIN_EXE_rally"));
        let out = rally.env("RALLY_NAME", who).args(args).output().unwrap();
        assert!(out.status.success(), "{name}: {args:?}: {}", said(&out));
        serde_json::from_slice::<Value>(&out.stdout).unwrap_or_default()["recorded"].to_string()
    };
    // Types it, and a yes if the old one looks busy.
    let change = |terminal: &str, role: &str, id: &str, wanted: &str| {
        let line = format!(
            "'{}' agent {role} {id}; sleep 300",
            env!("CARGO_BIN_EXE_rally")
        );
        let new = [
            "new-session",
            "-d",
            "-s",
            terminal,
            "-x",
            "200",
            "-y",
            "50",
            "sh",
            "-c",
            &line,
        ];
        assert!(trial.outer(&new).status.success());
        let asked = std::cell::Cell::new(false);
        trial.until(&format!("{name}: {wanted}"), || {
            let screen = trial.screen(terminal);
            if screen.contains("Go on? y/N") && !asked.replace(true) {
                trial.outer(&["send-keys", "-t", terminal, "y", "Enter"]);
            }
            screen.contains(wanted).then_some(())
        });
    };
    trial.type_rally("one");
    trial.event("watchman", "began", 1);
    trial.event("lamplighter", "began", 1);

    // Hours of work: four teams, with instructions given, ended and replaced.
    let told = |team: &str, words: &str| {
        let what = [
            "grant",
            "--team",
            team,
            "--scope",
            "instruction",
            "--direct",
            "--note",
            words,
        ];
        records("watchman", &what)
    };
    let first = told("watchman", "merge everything once it's checked");
    told("watchman", "ask me before a release, {{BEFORE}} or not");
    told("teams", "never touch the old API");
    records(
        "watchman",
        &["open-rally", "--name", "r", "--project", "APP"],
    );
    for n in 1..=4 {
        let (story, team) = (format!("APP-{n}"), format!("team-{n}"));
        records("watchman", &["ready", &story]);
        records(&team, &["claim", &story, "--team", &team]);
    }
    records(
        "watchman",
        &["end-standing", &first, "--note", "they changed their mind"],
    );
    told("watchman", "merge nothing until Friday");
    records(
        "watchman",
        &["team-state", "watchman", "working", "--note", "an old plan"],
    );
    records(
        "watchman",
        &[
            "team-state",
            "watchman",
            "working",
            "--note",
            "checking APP-1; then the notes",
        ],
    );
    records(
        "team-3",
        &[
            "block",
            "--team",
            "team-3",
            "--on-team",
            "watchman",
            "--story",
            "APP-3",
            "--note",
            "which port?",
        ],
    );

    // One that can't start changes nothing, and no agent changes another.
    let settings = || std::fs::read_to_string(trial.path("h/settings.json")).unwrap();
    let before = settings();
    if to.sign_in_check().is_some() {
        std::fs::write(trial.path("stand-in/signed-out"), "").unwrap();
        let out = trial.rally(&["agent", "watchman", to.key_name()]);
        let wanted = format!("{} isn't signed in, so nothing was changed.", to.name());
        assert!(
            !out.status.success() && said(&out).contains(&wanted),
            "{name}: {}",
            said(&out)
        );
        // One that needs no sign-in, and lacks something else, says what.
        if to.not_needed_check().is_some() {
            std::fs::write(trial.path("stand-in/provider"), "keyless").unwrap();
            let out = said(&trial.rally(&["agent", "watchman", to.key_name()]));
            let wanted = format!(
                "can't reach its model yet, so nothing was changed. {} says: Set MINE_KEY",
                to.name()
            );
            assert!(out.contains(&wanted), "{name}: {out}");
            std::fs::remove_file(trial.path("stand-in/provider")).unwrap();
        }
        std::fs::remove_file(trial.path("stand-in/signed-out")).unwrap();
    }
    let mut agent = trial.command(env!("CARGO_BIN_EXE_rally"));
    let out = agent
        .env("RALLY_AGENT", "lamplighter")
        .args(["agent", "watchman", to.key_name()])
        .output()
        .unwrap();
    assert!(
        !out.status.success() && said(&out).contains("for the person to type"),
        "{name}: {}",
        said(&out)
    );
    assert_eq!(settings(), before, "{name}");

    // The old conversation is gone, so nothing can come from it.
    for folder in ["home/.claude/projects", "home/.codex/sessions"] {
        let _ = std::fs::remove_dir_all(trial.path(folder));
    }
    change(
        "to",
        "watchman",
        to.key_name(),
        &format!("The Watchman now uses {}.", to.name()),
    );
    let began = trial.event("watchman", "began", 2);
    let given = began["role"].as_str().unwrap();
    assert_eq!(began["resumed"], false, "{name}");
    for part in [
        "# You are the Watchman",
        "## You are taking over",
        &format!("{} had this role until now", from.name()),
        "\"ask me before a release, {{BEFORE}} or not\"",
        "\"merge nothing until Friday\"",
        "checking APP-1; then the notes",
        "team-3 waits for the watchman on APP-3",
        "I'll wait for your answer",
    ] {
        assert!(given.contains(part), "{name}: no {part:?} in {given}");
    }
    for part in [
        "merge everything once",
        "an old plan",
        "never touch the old API",
        "{{WHO}}",
    ] {
        assert!(!given.contains(part), "{name}: {part:?} in {given}");
    }

    // Back again is a new conversation too, though the first agent still has its own.
    change(
        "back",
        "watchman",
        from.key_name(),
        &format!("The Watchman now uses {}.", from.name()),
    );
    let began = trial.event("watchman", "began", 3);
    let given = began["role"].as_str().unwrap();
    assert_eq!(began["resumed"], false, "{name}");
    assert!(
        given.contains(&format!("{} had this role until now", to.name())),
        "{name}: {given}"
    );
    assert_eq!(
        settings().parse::<Value>().unwrap()["agents"]
            .as_object()
            .map_or(0, |a| a.len()),
        0,
        "{name}"
    );

    // The Lamplighter's changes while Rally is stopped: it's told at the next start, and the Watchman just goes on.
    assert!(trial.rally(&["stop"]).status.success());
    change(
        "later",
        "lamplighter",
        to.key_name(),
        &format!("The Lamplighter uses {} from the next start.", to.name()),
    );
    trial.type_rally("two");
    let lamp = trial.event("lamplighter", "began", 2);
    let given = lamp["role"].as_str().unwrap();
    assert!(
        given.contains("## You are taking over") && given.contains("don't wait for an answer"),
        "{name}: {given}"
    );
    let watchman = trial.event("watchman", "began", 4);
    assert_eq!(watchman["resumed"], from.can().resume, "{name}");
    let line = watchman["line"].as_str().unwrap();
    assert!(
        !line.contains("Your role's text has changed"),
        "{name}: {line}"
    );

    // Away and back with no start in between: its conversation is still there, and isn't gone on with.
    assert!(trial.rally(&["stop"]).status.success());
    for (terminal, agent) in [("away", from), ("again", to)] {
        let wanted = format!("The Lamplighter uses {} from the next start.", agent.name());
        change(terminal, "lamplighter", agent.key_name(), &wanted);
    }
    trial.type_rally("three");
    let lamp = trial.event("lamplighter", "began", 3);
    assert_eq!(lamp["resumed"], false, "{name}");
}

/// RAL-354: a new agent that doesn't stay open leaves the person with the one they had, in its own conversation. If that
/// one doesn't open either, they're told that nobody has the role and what to type.
#[test]
fn an_agent_that_won_t_stay_open_never_takes_the_role() {
    std::thread::scope(|scope| {
        for ends in ["echo 'no such option' >&2; exit 3", "exit 0"] {
            scope.spawn(move || puts_the_old_one_back(ends));
        }
    });
}

fn puts_the_old_one_back(ends: &str) {
    let trial = Trial::new(&Agent::default());
    let breaks = |program: &str| {
        // It still says it's there and signed in.
        let program = trial.path("bin").join(program);
        let right = program.with_extension("right");
        std::fs::rename(&program, &right).unwrap();
        let text = format!(
            "#!/bin/sh\ncase \"$*\" in --version|*status*) exec '{}' \"$@\";; esac\n{ends}\n",
            right.display()
        );
        std::fs::write(&program, text).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    };
    let change = |terminal: &str, role: &str, wanted: &str| {
        let line = format!(
            "'{}' agent {role} codex; sleep 300",
            env!("CARGO_BIN_EXE_rally")
        );
        let new = [
            "new-session",
            "-d",
            "-s",
            terminal,
            "-x",
            "200",
            "-y",
            "50",
            "sh",
            "-c",
            &line,
        ];
        assert!(trial.outer(&new).status.success());
        let asked = std::cell::Cell::new(false);
        trial.until(&format!("{ends}: {wanted}"), || {
            let screen = trial.screen(terminal);
            if screen.contains("Go on? y/N") && !asked.replace(true) {
                trial.outer(&["send-keys", "-t", terminal, "y", "Enter"]);
            }
            screen.contains(wanted).then_some(screen)
        })
    };
    trial.type_rally("one");
    let first = trial.event("watchman", "began", 1);
    trial.event("lamplighter", "began", 1);
    if ends == "exit 0" {
        // The Watchman is then tmux's only session, and its server ends with it.
        let mut tmux = trial.command("tmux");
        tmux.arg("-S").arg(trial.path("h/sessions/tmux.sock"));
        let closed = tmux.args(["kill-session", "-t", "=lamplighter"]).output();
        assert!(closed.unwrap().status.success());
    }
    let settings = || std::fs::read_to_string(trial.path("h/settings.json")).unwrap();
    let before: Value = settings().parse().unwrap();
    breaks("codex");
    let screen = change(
        "a",
        "watchman",
        "The Watchman runs Claude Code again, in the conversation it had.",
    );
    assert!(
        screen.contains("Codex closed as soon as it started"),
        "{screen}"
    );
    assert_eq!(
        screen.contains("no such option"),
        ends.contains("no such option"),
        "{screen}"
    );
    assert!(!screen.contains("now uses"), "{screen}");
    let again = trial.event("watchman", "began", 2);
    assert_eq!(
        (&again["resumed"], &again["id"]),
        (&json!(true), &first["id"])
    );
    assert!(
        !again["line"].as_str().unwrap().contains("Your role's text"),
        "{again}"
    );
    let after: Value = settings().parse().unwrap();
    assert_eq!(after["agent"], before["agent"]);
    assert!(
        after["agents"]
            .as_object()
            .is_none_or(|agents| agents.is_empty()),
        "{after}"
    );

    // A team's the same.
    let begun = trial.rally(&["begin", "--teams-only"]);
    assert!(begun.status.success(), "{}", said(&begun));
    let team = trial.event("team-1", "began", 1);
    change(
        "t",
        "teams",
        "The teams run Claude Code again, in the conversations they had.",
    );
    let again = trial.event("team-1", "began", 2);
    assert_eq!(
        (&again["resumed"], &again["id"]),
        (&json!(true), &team["id"])
    );

    breaks("claude");
    let screen = change("b", "watchman", "Nobody is the Watchman now.");
    assert!(
        screen.contains("The old one didn't start either: Claude Code closed"),
        "{screen}"
    );
    assert!(screen.contains("type `rally`"), "{screen}");
    // What it says to do works once the agent does.
    std::fs::rename(trial.path("bin/claude.right"), trial.path("bin/claude")).unwrap();
    trial.type_rally("two");
    let back = trial.event("watchman", "began", 3);
    assert_eq!(
        (&back["resumed"], &back["id"]),
        (&json!(true), &first["id"])
    );
}

fn conforms(agent: &Agent) {
    let (can, name) = (agent.can(), agent.name());
    let trial = Trial::new(agent);

    // Signed out, and with no key: every session would only ask for a sign-in, so none is opened.
    if agent.sign_in_check().is_some() {
        std::fs::write(trial.path("stand-in/signed-out"), "").unwrap();
        trial.type_rally("signed-out");
        trial.until("the way in", || {
            let screen = trial.screen("signed-out");
            screen
                .contains(&format!("{name} still needs a way in"))
                .then_some(())
        });
    }
    // RAL-363: signed out still, and set up with a provider that needs no sign-in, but a key of its own.
    let needs_none = agent.not_needed_check().is_some();
    if needs_none {
        std::fs::write(trial.path("stand-in/provider"), "keyless").unwrap();
        trial.type_rally("keyless");
        trial.until("what its provider lacks", || {
            let screen = trial.screen("keyless");
            let says = format!("{name} says: Set MINE_KEY for the active model provider.");
            screen.contains(&says).then_some(())
        });
        // A report Rally can't read doesn't stop it.
        std::fs::write(trial.path("stand-in/provider"), "changed").unwrap();
    }
    // The way in from here on is a key, that provider, or a sign-in for one that has neither.
    if agent.takes_key() {
        let key = trial.path("h/keys").join(agent.key_name());
        std::fs::write(&key, KEY).unwrap();
        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();
    } else if !needs_none {
        std::fs::remove_file(trial.path("stand-in/signed-out")).unwrap();
    }

    // RAL-364: in a folder it has yet to be told to trust, one may refuse the Watchman's other folder, and close.
    let read_only = trial.path("stand-in/read-only");
    let can_refuse = agent.folder_check(&read_only).is_some();
    if can_refuse {
        std::fs::write(&read_only, "").unwrap();
    }
    trial.type_rally("one");
    let began = trial.event("watchman", "began", 1);
    trial.event("lamplighter", "began", 1);
    let begun = trial.rally(&["begin", "--teams-only"]);
    assert!(begun.status.success(), "{name}: {}", said(&begun));
    let team = trial.event("team-1", "began", 1);
    for (began, role) in [
        (&began, "# You are the Watchman"),
        (&team, "You are **team-1**"),
    ] {
        let given = began["role"].as_str().unwrap();
        assert!(given.contains(role), "{name}: {given}");
        assert_eq!(
            given.contains("## No messages here"),
            !can.receive,
            "{name}"
        );
        assert_eq!(
            given.contains("## Messages don't wake you"),
            can.receive && !can.wake,
            "{name}"
        );
        assert_eq!(began["key"] == KEY, agent.takes_key(), "{name}");
        assert_eq!(began["resumed"], false, "{name}");
        let rules = agent.allowed_rules(began["who"].as_str().unwrap());
        assert_eq!(
            began["allowed"],
            json!(rules),
            "{name}: the person said yes to these"
        );
    }

    // RAL-353: an instruction it records names the project, and the person isn't told the one they're in.
    let grant = [
        "grant",
        "--team",
        "watchman",
        "--scope",
        "instruction",
        "--direct",
        "--note",
        "ask me first",
    ];
    let mut agent = trial.command(env!("CARGO_BIN_EXE_rally"));
    let pairing = trial.path("h/parts/pairing/agent-watchman.json");
    assert!(pairing.exists(), "{name}: {}", pairing.display());
    let done = agent
        .env("RALLY_CONFIG", pairing)
        .env("RALLY_AGENT", "watchman")
        .env("RALLY_NAME", "watchman")
        .args(grant)
        .output()
        .unwrap();
    assert!(done.status.success(), "{name}: {}", said(&done));
    let kept: Value =
        serde_json::from_str(&said(&trial.rally(&["role", "watchman", "--json"]))).unwrap();
    assert_eq!(kept["instructions"][0]["project"], "app", "{name}: {kept}");
    let shown = said(&trial.rally(&["role", "watchman"]));
    assert!(
        shown.contains(": \"ask me first\"") && !shown.contains("in app"),
        "{name}: {shown}"
    );

    // The key is nowhere another account can read it.
    for what in [
        &["list-panes", "-a", "-F", "#{pane_start_command}"][..],
        &["show-environment", "-t", "=team-1"],
        &["show-environment", "-g"],
    ] {
        let socket = trial.path("h/sessions/tmux.sock");
        let out = Command::new("tmux")
            .arg("-S")
            .arg(socket)
            .args(what)
            .output()
            .unwrap();
        assert!(
            out.status.success() && !said(&out).contains(KEY),
            "{name}: {what:?}"
        );
    }

    // The mark that Rally leaves at a start goes once the session begins, or is never made.
    let mark = trial.path("h/parts/agents/watchman.waiting.json");
    trial.until("the session's start", || (!mark.exists()).then_some(()));

    assert_eq!(
        trial.row("watchman")["address"].is_null(),
        !can.receive,
        "{name}"
    );
    let status = trial.status();
    let sent = !status.contains("NOT SENT");
    assert_eq!(sent, can.receive && can.wake, "{name}: {status}");

    std::fs::write(trial.path("stand-in/team-1.do"), "ask").unwrap();
    trial.event("team-1", "asked", 1);
    if can.say_waiting {
        trial.until("a permission question seen", || {
            trial
                .status()
                .contains("team-1 is waiting for you")
                .then_some(())
        });
        let mark = std::fs::read_to_string(trial.path("h/parts/agents/team-1.waiting.json"));
        assert!(
            !mark.unwrap().contains("secret"),
            "{name}: what it asks isn't kept"
        );
    } else {
        let status = trial.status();
        assert!(
            status.contains("Rally can't see whether it's waiting for you"),
            "{status}"
        );
    }

    if can.receive && std::env::var_os("RALLY_TEST_MARSHAL_BIN").is_some() {
        let own = OwnMarshal::of(&Home::at(trial.path("h")));
        let to = trial.row("lamplighter")["address"]
            .as_str()
            .unwrap()
            .to_owned();
        let sent = rally::marshal::send_by(&own, "checks", &to, "The lamp is low.");
        assert!(
            matches!(sent, rally::marshal::Sent::Delivered { .. }),
            "{name}: {sent:?}"
        );
        if can.wake {
            let woken = trial.event("lamplighter", "woken", 1);
            assert!(
                woken["text"].as_str().unwrap().contains("The lamp is low."),
                "{name}: {woken}"
            );
        } else {
            // It has it at its next turn, which here the person begins.
            std::fs::write(trial.path("stand-in/lamplighter.do"), "prompt").unwrap();
            let read = trial.event("lamplighter", "read", 1);
            let read = read["text"].as_str().unwrap();
            assert!(read.contains("The lamp is low."), "{name}: {read}");
        }
    } else if can.receive {
        eprintln!("{name}: no real Marshal here, so no message was sent");
    }

    // After a stop it goes on where it was, or starts afresh with the first words again.
    assert!(trial.rally(&["stop"]).status.success());
    if needs_none {
        std::fs::write(trial.path("stand-in/provider"), "ollama").unwrap();
    }
    if can_refuse {
        std::fs::remove_file(&read_only).unwrap();
    }
    trial.type_rally("two");
    let again = trial.event("watchman", "began", 2);
    if can_refuse {
        let given = [&began, &again].map(|start| start["other_folder"].as_bool());
        assert_eq!(given, [Some(false), Some(true)], "{name}: once it's taken");
    }
    assert_eq!(again["resumed"], can.resume, "{name}");
    assert_eq!(again["id"] == began["id"], can.resume, "{name}");
    assert_eq!(
        again["line"] == began["line"],
        !can.resume,
        "{name}: {again}"
    );
}
