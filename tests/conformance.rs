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
        let file = format!("tests/agents/{}.py", agent.key_name());
        let stand_in = std::fs::read_to_string(&file)
            .unwrap_or_else(|why| panic!("{} needs a stand-in, {file}: {why}", agent.name()));
        for (path, text) in [
            (&*format!("bin/{}", agent.program()), &*stand_in),
            ("marshal/marshal-daemon", MARSHAL),
            ("marshal/marshal-shim", MARSHAL),
        ] {
            let path = trial.path(path);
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
        if let Some(limits) = agent.limits_for_watchman() {
            // RAL-368: a team is refused neither, and mustn't be told to ask.
            let told = given.contains(limits.trim());
            assert_eq!(told, role.contains("Watchman"), "{name}: {given}");
        }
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
    trial.type_rally("two");
    let again = trial.event("watchman", "began", 2);
    assert_eq!(again["resumed"], can.resume, "{name}");
    assert_eq!(again["id"] == began["id"], can.resume, "{name}");
    assert_eq!(
        again["line"] == began["line"],
        !can.resume,
        "{name}: {again}"
    );
}

/// RAL-364 and RAL-370: one that refuses the Watchman's other folder, in a folder it has yet to be told to trust or
/// when it goes on with a conversation, isn't given it then. One whose hooks nobody trusted never tells its
/// conversation's id, so it starts afresh, and not with any conversation there is.
#[test]
fn a_session_opens_again_whatever_the_first_one_was_allowed() {
    for agent in Agent::all().filter(Agent::names_its_own) {
        let (trial, name) = (Trial::new(&agent), agent.name());
        let [read_only, untrusted] =
            ["stand-in/read-only", "stand-in/untrusted"].map(|file| trial.path(file));
        for file in [&read_only, &untrusted] {
            std::fs::write(file, "").unwrap();
        }
        let other = |start: &Value| start["folders"].to_string().contains("/worktrees/app");
        let git = trial.path("app/.git");
        let git_folders = |start: &Value| -> Vec<PathBuf> {
            let folders = start["folders"].as_array().unwrap().iter();
            let folders = folders.map(|one| PathBuf::from(one.as_str().unwrap()));
            folders.filter(|one| one.starts_with(&git)).collect()
        };
        let begins = |times: usize| {
            trial.type_rally(&format!("start-{times}"));
            trial.event("watchman", "began", times)
        };
        let stop = || assert!(trial.rally(&["stop"]).status.success(), "{name}");
        let start = |times: usize| {
            let began = begins(times);
            stop();
            let limited = began["network"] == true || !git_folders(&began).is_empty();
            assert!(!limited, "{name}: nobody said it may: {began}");
            [began["resumed"] == true, other(&began)]
        };
        assert_eq!(start(1), [false, false], "{name}: nothing trusted yet");
        for file in [&read_only, &untrusted] {
            std::fs::remove_file(file).unwrap();
        }
        assert_eq!(start(2), [false, true], "{name}: it had told no id");
        assert_eq!(start(3), [true, false], "{name}: it goes on, as it began");

        // RAL-368: the person's answer on its limits. Its conversation keeps what it began with, so another answer
        // begins another.
        let answer = |yes: bool| {
            let file = trial.path("h/settings.json");
            let settings = std::fs::read_to_string(&file).unwrap();
            let mut settings: Value = serde_json::from_str(&settings).unwrap();
            settings["allow_network_and_git"] = json!(yes);
            std::fs::write(&file, settings.to_string()).unwrap();
        };
        assert!(
            agent.has_limits(),
            "{name}: or the rest needs an agent that has"
        );
        answer(true);
        // It starts after the Watchman has begun, and a stop may have come first above.
        let log = std::fs::read_to_string(trial.path("stand-in/log")).unwrap();
        let before = log
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|one| one["who"] == "lamplighter" && one["event"] == "began")
            .count();
        let watchman = begins(4);
        let lamplighter = trial.event("lamplighter", "began", before + 1);
        let begun = trial.rally(&["begin", "--teams-only"]);
        assert!(begun.status.success(), "{name}: {}", said(&begun));
        let team = trial.event("team-1", "began", 1);
        for (start, own) in [
            (&watchman, Some("worktrees/watchman")),
            (&team, Some("worktrees/team-1")),
            (&lamplighter, None),
        ] {
            assert_eq!(start["network"], true, "{name}: {start}");
            let wanted = own.map(|own| ["objects", "refs", "logs", own].map(|one| git.join(one)));
            let wanted: Vec<PathBuf> = wanted.into_iter().flatten().collect();
            assert_eq!(
                git_folders(start),
                wanted,
                "{name}: and no settings, hooks or other copies"
            );
        }
        assert_eq!(watchman["resumed"], false, "{name}: it began without them");
        stop();
        let again = begins(5);
        assert_eq!(
            [&again["resumed"], &again["network"]],
            [true, true],
            "{name}: {again}"
        );
        stop();
        answer(false);
        assert_eq!(start(6), [false, true], "{name}: the yes was taken back");
    }
}
