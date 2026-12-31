//! `rally` from start to stop (RAL-273), with a stand-in for Claude Code and a real tmux.
//!
//! `rally` is typed into a tmux of the test's own, which gives it a real terminal and covers a
//! person who already uses tmux. `terminal` is `none`, so no window opens on anyone's desktop.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

/// Writes down who it is, where it runs, and its arguments, then waits as a session would.
const CLAUDE: &str = r#"#!/bin/sh
[ "$1" = auth ] && { echo '{"loggedIn": true}'; exit; }
[ -e "$CLAUDE_CONFIG_DIR/no" ] && { sleep 1; exit "$(cat "$CLAUDE_CONFIG_DIR/no")"; }
echo "$RALLY_AGENT|$PWD|$(printf %s "$*" | tr '\n|' '  ')|${CLAUDE_CODE_SESSION_ID:-}${RALLY_DB:-}|${MY_AGENT_KEY:-}" >> "$STAND_IN_LOG"
last=
for word in "$@"; do
  [ "$last" = --session-id ] && [ ! -e "$CLAUDE_CONFIG_DIR/untrusted" ] && : > "$CLAUDE_CONFIG_DIR/projects/p/$word.jsonl"
  # What a conversation that goes on is told is written there too, once it has begun.
  [ "$last" = --resume ] && [ ! -e "$CLAUDE_CONFIG_DIR/fails" ] && echo >> "$CLAUDE_CONFIG_DIR/projects/p/$word.jsonl"
  last=$word
done
exec sleep 300
"#;

/// A browser that only writes down what it was given.
const BROWSER: &str = r#"#!/bin/sh
echo "$*" >> "$STAND_IN_LOG.opened"
"#;

/// Listens where Marshal would. tests/parts.rs tries the real one.
const MARSHAL: &str = include_str!("stand_in_marshal.py");

struct Trial {
    dir: tempfile::TempDir,
}

impl Trial {
    fn new() -> Self {
        let dir = tempfile::Builder::new().prefix("rl").tempdir().unwrap();
        let trial = Self { dir };
        for folder in ["bin", "cc/projects/p", "h", "app", "other"] {
            std::fs::create_dir_all(trial.path(folder)).unwrap();
        }
        for (name, text) in [
            ("claude", CLAUDE),
            ("marshal-daemon", MARSHAL),
            ("marshal-shim", MARSHAL),
            ("xdg-open", BROWSER),
            ("xterm", "#!/bin/sh\nexec sleep 300\n"),
        ] {
            let program = trial.path("bin").join(name);
            std::fs::write(&program, text).unwrap();
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::fs::write(
            trial.path("h/settings.json"),
            r#"{"teams": 2, "terminal": "none"}"#,
        )
        .unwrap();
        let app = trial.path("app");
        for args in [
            &["init", "-q"][..],
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "1",
            ],
        ] {
            let done = Command::new("git").current_dir(&app).args(args).status();
            assert!(done.unwrap().success());
        }
        trial
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().canonicalize().unwrap().join(name)
    }

    fn command(&self, program: impl AsRef<std::ffi::OsStr>, folder: &str) -> Command {
        let mut command = Command::new(program);
        let path = format!(
            "{}:{}",
            self.path("bin").display(),
            std::env::var("PATH").unwrap()
        );
        command
            .current_dir(self.path(folder))
            .env("PATH", path)
            .env("RALLY_HOME", self.path("h"))
            .env("CLAUDE_CONFIG_DIR", self.path("cc"))
            .env("STAND_IN_LOG", self.path("log"))
            .env("RALLY_MARSHAL_BIN", self.path("bin"))
            .env("RALLY_POSTGRES_BIN", rally::scratch_pg::bin_dir())
            // As if the person's shell were set up for another ledger.
            .env("RALLY_DB", "postgres://nobody@127.0.0.1:1/not-this-one")
            // As if typed from inside a Claude Code session.
            .env("CLAUDE_CODE_SESSION_ID", "somebody-else")
            .env_remove("RALLY_AGENT")
            .env_remove("TMUX");
        command
    }

    fn rally(&self, args: &[&str]) -> Output {
        self.command(env!("CARGO_BIN_EXE_rally"), "app")
            .args(args)
            .output()
            .unwrap()
    }

    fn outer(&self, args: &[&str]) -> Output {
        let socket = self.path("outer.sock");
        // A server ends with its last session, and refuses one that's asked of it just then.
        let conf = self.path("outer.conf");
        std::fs::write(&conf, "set -s exit-empty off\n").unwrap();
        self.command("tmux", "app")
            .arg("-f")
            .arg(conf)
            .arg("-S")
            .arg(socket)
            .args(args)
            .output()
            .expect("tmux is installed")
    }

    /// Types `rally` in a terminal of its own.
    fn type_rally(&self, terminal: &str, folder: &str) {
        self.type_rally_with(terminal, folder, &[]);
    }

    fn type_rally_with(&self, terminal: &str, folder: &str, args: &[&str]) {
        let folder = self.path(folder).display().to_string();
        let mut typed = vec![
            "new-session",
            "-d",
            "-s",
            terminal,
            "-x",
            "120",
            "-y",
            "40",
            "-c",
            &folder,
            env!("CARGO_BIN_EXE_rally"),
        ];
        typed.extend(args);
        let done = self.outer(&typed);
        assert!(
            done.status.success(),
            "{}",
            String::from_utf8_lossy(&done.stderr)
        );
    }

    /// Types `rally key` in a terminal of its own, and each of `answers` once its question is there.
    fn type_key(&self, terminal: &str, answers: &[(&str, &str)]) {
        self.type_rally_with(terminal, "app", &["key"]);
        for (question, answer) in answers {
            let until = Instant::now() + Duration::from_secs(20);
            loop {
                let shown = said(&self.outer(&["capture-pane", "-p", "-t", terminal]));
                if shown.contains(question) {
                    break;
                }
                assert!(Instant::now() < until, "wanted {question:?}, have {shown}");
                std::thread::sleep(Duration::from_millis(50));
            }
            self.outer(&["send-keys", "-t", terminal, answer, "Enter"]);
        }
    }

    fn close(&self, terminal: &str) {
        self.outer(&["kill-session", "-t", terminal]);
    }

    /// Rally's sessions, each with how many screens show it.
    fn sessions(&self) -> Vec<String> {
        let out = Command::new("tmux")
            .arg("-S")
            .arg(self.path("h/sessions/tmux.sock"))
            .args(["list-sessions", "-F", "#{session_name} #{session_attached}"])
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        text.lines().map(str::to_owned).collect()
    }

    fn wait_for(&self, wanted: &[&str]) {
        let until = Instant::now() + Duration::from_secs(60);
        while self.sessions() != wanted {
            assert!(
                Instant::now() < until,
                "wanted {wanted:?}, have {:?}\n{}",
                self.sessions(),
                String::from_utf8_lossy(&self.outer(&["capture-pane", "-p"]).stdout)
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Every start of an agent so far: who, where, its arguments, and a stray session id.
    fn starts(&self, count: usize) -> Vec<Vec<String>> {
        let until = Instant::now() + Duration::from_secs(60);
        loop {
            let text = std::fs::read_to_string(self.path("log")).unwrap_or_default();
            let rows: Vec<Vec<String>> = text
                .lines()
                .map(|line| line.split('|').map(str::to_owned).collect())
                .collect();
            if rows.len() >= count {
                assert_eq!(rows.len(), count, "{rows:?}");
                return rows;
            }
            assert!(
                Instant::now() < until,
                "wanted {count} starts, have {rows:?}"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for Trial {
    fn drop(&mut self) {
        // The background parts too, however the test ended.
        self.rally(&["stop"]);
        for socket in ["h/sessions/tmux.sock", "outer.sock"] {
            let _ = Command::new("tmux")
                .arg("-S")
                .arg(self.path(socket))
                .arg("kill-server")
                .output();
        }
    }
}

fn said(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn is_in(path: &str, folder: &Path) -> bool {
    Path::new(path).starts_with(folder)
}

#[test]
fn rally_starts_reattaches_begins_and_stops() {
    let trial = Trial::new();
    trial.type_rally("one", "app");
    trial.wait_for(&["lamplighter 0", "watchman 1"]);
    let starts = trial.starts(2);
    assert_eq!(
        (starts[0][0].as_str(), starts[1][0].as_str()),
        ("watchman", "lamplighter")
    );
    for start in &starts {
        assert!(is_in(&start[1], &trial.path("app")), "{start:?}");
        assert!(start[2].contains("--session-id"), "{start:?}");
        assert!(!start[2].contains("skip-permissions"), "{start:?}");
        assert_eq!(start[3], "", "the starting session's id reached {start:?}");
    }

    // Typed again, in another folder: the same sessions, after saying where they are.
    trial.close("one");
    trial.wait_for(&["lamplighter 0", "watchman 0"]);
    trial.type_rally("two", "other");
    let until = Instant::now() + Duration::from_secs(60);
    while !said(&trial.outer(&["capture-pane", "-p", "-t", "two"])).contains("rally stop") {
        assert!(Instant::now() < until, "it never said how to switch");
        std::thread::sleep(Duration::from_millis(50));
    }
    trial.outer(&["send-keys", "-t", "two", "Enter"]);
    trial.wait_for(&["lamplighter 0", "watchman 1"]);
    trial.starts(2);

    // The Watchman opens the teams, each in a worktree of its own; twice opens nothing more.
    for _ in 0..2 {
        // As the Watchman, whose session has every variable that the teams' must have of their own.
        let mut begin = trial.command(env!("CARGO_BIN_EXE_rally"), "app");
        let begun = begin
            .args(["begin", "--teams-only"])
            .env("RALLY_AGENT", "watchman")
            .env("RALLY_NAME", "watchman")
            .env("RALLY_TEAM", "watchman")
            .env(
                "RALLY_CONFIG",
                trial.path("h/parts/pairing/agent-watchman.json"),
            )
            .output()
            .unwrap();
        assert!(begun.status.success(), "{}", said(&begun));
    }
    trial.wait_for(&["lamplighter 0", "team-1 0", "team-2 0", "watchman 1"]);
    let starts = trial.starts(4);
    let mut teams = [&starts[2][0], &starts[3][0]];
    teams.sort();
    assert_eq!(teams, ["team-1", "team-2"], "{starts:?}");
    let copies = trial.path("h/worktrees");
    assert!(
        starts[2..].iter().all(|start| is_in(&start[1], &copies)),
        "{starts:?}"
    );
    assert_ne!(starts[2][1], starts[3][1]);

    // The Watchman has a checkout of its own to read work in, and knows where to write to a team.
    let check = starts[0][2].split("--add-dir ").nth(1).unwrap();
    let check = Path::new(check.split(' ').next().unwrap());
    assert!(is_in(&check.display().to_string(), &copies) && check.join(".git").exists());
    let status = said(&trial.rally(&["status", "--json"]));
    let status: serde_json::Value = serde_json::from_str(&status).unwrap();
    let address = status["agents"][1]["address"].as_str().unwrap();
    assert!(
        starts[2][2].contains(address),
        "{address} isn't team-1's: {starts:?}"
    );

    // The rally is opened in this Rally's own ledger, once, whoever types it.
    let begin = ["begin", "--name", "First", "--project", "APP"];
    for wanted in ["opened", "already open"] {
        let begun = trial.rally(&begin);
        assert!(begun.status.success(), "{}", said(&begun));
        let begun: serde_json::Value = serde_json::from_slice(&begun.stdout).unwrap();
        assert_eq!(begun["rally"], wanted);
    }
    let status = said(&trial.rally(&["status"]));
    assert!(!status.contains("NOT OK"), "{status}");

    // What status says to type for a dead team starts it again, and no other (RAL-312).
    let tmux = |args: &[&str]| {
        let out = Command::new("tmux")
            .arg("-S")
            .arg(trial.path("h/sessions/tmux.sock"))
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", said(&out));
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    let pid = tmux(&["list-panes", "-t", "=team-1:", "-F", "#{pane_pid}"]);
    assert!(
        Command::new("kill")
            .args(["-9", &pid])
            .status()
            .unwrap()
            .success()
    );
    let until = Instant::now() + Duration::from_secs(20);
    let line = loop {
        let status = said(&trial.rally(&["status"]));
        if let Some(line) = status.lines().find(|l| l.contains("ended with an error")) {
            break line.to_owned();
        }
        assert!(Instant::now() < until, "{status}");
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(line.contains("team-1"), "{line}");
    let typed = line.split('`').nth(1).unwrap();
    assert_eq!(typed, "rally begin --teams-only --teams 2");
    let words: Vec<&str> = typed.split(' ').skip(1).collect();
    assert!(trial.rally(&words).status.success());
    let status = said(&trial.rally(&["status"]));
    assert!(!status.contains("ended with an error"), "{status}");
    assert!(!status.contains("team-3"), "{status}");
    assert_eq!(trial.starts(5).pop().unwrap()[0], "team-1");

    // RAL-325: the port the running agents use for messages is never swapped under them.
    let parts = || -> serde_json::Value {
        let text = std::fs::read_to_string(trial.path("h/parts/parts.json")).unwrap();
        serde_json::from_str(&text).unwrap()
    };
    let before = parts();
    let port = before["ports"]["messages"].as_u64().unwrap() as u16;
    let pid = before["processes"]["messages"]["pid"].to_string();
    let ended = Command::new("kill").args(["-KILL", &pid]).status();
    assert!(ended.unwrap().success());
    let until = Instant::now() + Duration::from_secs(20);
    let taken = loop {
        match std::net::TcpListener::bind(("127.0.0.1", port)) {
            Ok(taken) => break taken,
            Err(why) => assert!(Instant::now() < until, "{why}"),
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let refused = trial.rally(&["restart", "messages"]);
    let why = said(&refused);
    assert!(!refused.status.success(), "{why}");
    assert!(
        why.contains(&format!("taken port {port}")) && why.contains("`rally stop`"),
        "{why}"
    );
    assert_eq!(parts()["ports"], before["ports"]);
    drop(taken);
    let back = trial.rally(&["restart", "messages"]);
    assert!(back.status.success(), "{}", said(&back));
    assert_eq!(parts()["ports"], before["ports"]);

    // One closed by hand is the only one brought back, in its own conversation.
    let killed = Command::new("tmux")
        .arg("-S")
        .arg(trial.path("h/sessions/tmux.sock"))
        .args(["kill-session", "-t", "=lamplighter"])
        .status();
    assert!(killed.unwrap().success());
    trial.type_rally("three", "app");
    trial.wait_for(&["lamplighter 0", "team-1 0", "team-2 0", "watchman 2"]);
    let back = trial.starts(6).pop().unwrap();
    assert_eq!(back[0], "lamplighter");
    assert!(back[2].contains("--resume"), "{back:?}");

    // An agent can close the teams, and can't stop Rally.
    let mut agent = trial.command(env!("CARGO_BIN_EXE_rally"), "app");
    let refused = agent
        .env("RALLY_AGENT", "watchman")
        .arg("stop")
        .output()
        .unwrap();
    assert!(!refused.status.success() && said(&refused).contains("Ask them"));
    assert!(trial.rally(&["stop", "--teams"]).status.success());
    trial.wait_for(&["lamplighter 0", "watchman 2"]);
    let none = said(&trial.rally(&["stop", "--teams"]));
    assert_eq!(none.trim(), "No team was running.");
    let which = trial.rally(&["attach"]);
    let wanted = "`rally attach lamplighter`. Running now: lamplighter, watchman.";
    assert!(
        !which.status.success() && said(&which).contains(wanted),
        "{}",
        said(&which)
    );

    let parts = std::fs::read_to_string(trial.path("h/parts/parts.json")).unwrap();
    let parts: serde_json::Value = serde_json::from_str(&parts).unwrap();
    let parts = parts["processes"].as_object().unwrap().clone();
    assert_eq!(parts.len(), rally::parts::NAMES.len(), "{parts:?}");
    // With every agent gone, the parts still run, and `rally stop` stops them.
    for who in ["=lamplighter", "=watchman"] {
        let ended = Command::new("tmux")
            .arg("-S")
            .arg(trial.path("h/sessions/tmux.sock"))
            .args(["kill-session", "-t", who])
            .status();
        assert!(ended.unwrap().success());
    }
    let left = said(&trial.rally(&["status"]));
    assert!(
        left.starts_with("Rally's background parts are running, but none of its agents."),
        "{left}"
    );
    let stopped = trial.rally(&["stop"]);
    assert!(
        said(&stopped).starts_with("Rally is stopped."),
        "{}",
        said(&stopped)
    );
    trial.wait_for(&[]);
    let status = trial.rally(&["status"]);
    assert!(said(&status).contains("isn't running"), "{}", said(&status));
    for (name, part) in parts {
        let there = Command::new("ps")
            .args(["-p", &part["pid"].to_string()])
            .output();
        assert!(
            !there.unwrap().status.success(),
            "the {name} is still running"
        );
    }
    assert!(!said(&status).contains("NOT OK"), "{}", said(&status));
}

/// RAL-335: the teams of an open rally come back, and an agent whose role changed is given the new one, once.
#[test]
fn after_a_stop_the_teams_come_back_and_a_changed_role_is_given_once() {
    const NEW_ROLE: &str = "This one replaces the one you were given before";
    let trial = Trial::new();
    // Starts everything again, and gives what the Watchman, the Lamplighter and the teams were told.
    let again = |terminal: &str, before: usize| -> Vec<Vec<String>> {
        trial.close("one");
        trial.type_rally(terminal, "app");
        trial.starts(before + 2);
        let status = said(&trial.rally(&["status"]));
        assert!(
            status.contains("team-1, team-2 stopped when Rally did")
                && status.contains("start them again (`rally begin --teams-only --teams 2`)"),
            "{status}"
        );
        let begun = trial.rally(&["begin", "--teams-only", "--teams", "2"]);
        assert!(begun.status.success(), "{}", said(&begun));
        let starts = trial.starts(before + 4).split_off(before);
        assert!(
            !said(&trial.rally(&["status"])).contains("stopped when Rally did"),
            "they're back"
        );
        let stopped = trial.rally(&["stop"]);
        assert!(stopped.status.success(), "{}", said(&stopped));
        trial.close(terminal);
        starts
    };
    let told = |starts: &[Vec<String>], who: &str| -> String {
        let start = starts.iter().find(|start| start[0] == who).unwrap();
        assert!(start[2].contains("--resume"), "{start:?}");
        start[2].clone()
    };
    let everyone = ["watchman", "lamplighter", "team-1", "team-2"];

    trial.type_rally("one", "app");
    trial.starts(2);
    let begun = trial.rally(&["begin", "--name", "First", "--project", "APP"]);
    assert!(begun.status.success(), "{}", said(&begun));
    let first = trial.starts(4);
    trial.rally(&["stop"]);

    // As 0.1.0 left it: no word of which role anyone was given. And this start fails before anyone reads it.
    let ours = std::fs::read_dir(trial.path("h/sessions"))
        .unwrap()
        .flatten()
        .find(|entry| entry.path().is_dir())
        .unwrap()
        .path();
    for who in everyone {
        let file = ours.join(format!("{who}.json"));
        let mut started: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert!(started.as_object_mut().unwrap().remove("given").is_some());
        std::fs::write(&file, started.to_string()).unwrap();
    }
    std::fs::write(trial.path("cc/fails"), "").unwrap();
    let failed = again("two", 4);
    std::fs::remove_file(trial.path("cc/fails")).unwrap();
    let read = again("three", 8);
    for starts in [&failed, &read] {
        for who in everyone {
            assert!(told(starts, who).contains(NEW_ROLE), "{who}: {starts:?}");
        }
        assert!(told(starts, "watchman").contains("# You are the Watchman"));
        assert!(told(starts, "watchman").contains("`rally begin --teams-only --teams 2`"));
        assert!(!told(starts, "team-1").contains("--teams-only"));
    }
    for who in ["team-1", "team-2"] {
        let folder = |starts: &[Vec<String>]| {
            let start = starts.iter().find(|start| start[0] == who).unwrap();
            start[1].clone()
        };
        assert_eq!(folder(&first), folder(&read), "its own copy");
    }

    // Read once, it isn't sent again. The teams still are named, while the rally is open.
    let after = again("four", 12);
    for who in everyone {
        assert!(!told(&after, who).contains(NEW_ROLE), "{who}: {after:?}");
    }
    assert!(told(&after, "watchman").contains("team-1, team-2"));

    // Closed, it has no teams to bring back.
    trial.type_rally("five", "app");
    trial.starts(18);
    let mut close = trial.command(env!("CARGO_BIN_EXE_rally"), "app");
    let pairing = trial.path("h/parts/pairing/agent-watchman.json");
    let closed = close
        .args(["close-rally", "--note", "done"])
        .env_remove("RALLY_DB")
        .env("RALLY_CONFIG", pairing)
        .env("RALLY_NAME", "watchman")
        .output()
        .unwrap();
    assert!(closed.status.success(), "{}", said(&closed));
    trial.rally(&["stop"]);
    trial.close("five");
    trial.type_rally("six", "app");
    let last = trial.starts(20).split_off(18);
    assert!(!told(&last, "watchman").contains("team-1"), "{last:?}");
    assert!(!said(&trial.rally(&["status"])).contains("stopped when Rally did"));
}

/// Claude Code asks about a new folder in the Watchman's session, where the person is; until they
/// say yes, no hidden session waits on the same question.
#[test]
fn the_lamplighter_waits_until_the_folder_is_trusted() {
    let trial = Trial::new();
    std::fs::write(trial.path("cc/untrusted"), "").unwrap();
    trial.type_rally("one", "app");
    let watchman = trial.starts(1).remove(0);
    std::thread::sleep(Duration::from_millis(1500));
    trial.wait_for(&["watchman 1"]);
    let words: Vec<&str> = watchman[2].split(' ').collect();
    let id = words[words
        .iter()
        .position(|word| *word == "--session-id")
        .unwrap()
        + 1];
    std::fs::remove_file(trial.path("cc/untrusted")).unwrap();
    std::fs::write(trial.path(&format!("cc/projects/p/{id}.jsonl")), "").unwrap();
    trial.wait_for(&["lamplighter 0", "watchman 1"]);
}

/// RAL-317: after a No the person is back in their own terminal, told what to do, and the next `rally` asks again.
#[test]
fn a_no_to_the_trust_question_says_what_to_do() {
    let trial = Trial::new();
    trial.outer(&[
        "new-session",
        "-d",
        "-s",
        "own",
        "-x",
        "120",
        "-y",
        "50",
        "sh",
    ]);
    let typed = |line: &str| trial.outer(&["send-keys", "-t", "own", line, "Enter"]);
    let screen = |wanted: &str| {
        let until = Instant::now() + Duration::from_secs(60);
        loop {
            let out = trial.outer(&["capture-pane", "-p", "-J", "-t", "own"]);
            let text = String::from_utf8_lossy(&out.stdout).into_owned();
            if text.contains(wanted) {
                return text;
            }
            assert!(Instant::now() < until, "never said {wanted:?}:\n{text}");
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    // Each start says its own name when it ends: the one before can still be on the screen until `clear` has run.
    let start = |name: &str| {
        let rally = env!("CARGO_BIN_EXE_rally");
        typed(&format!("clear; {rally}; echo LEFT-{name}=$?"));
    };
    let tmux = |args: &[&str]| {
        let mut tmux = trial.command("tmux", "app");
        tmux.arg("-S").arg(trial.path("h/sessions/tmux.sock"));
        said(&tmux.args(args).output().unwrap())
    };
    let version = tmux(&["-V"]).trim().to_owned();
    let sessions = || {
        let format = "#{session_name} dead=#{pane_dead} status=[#{pane_dead_status}] signal=[#{pane_dead_signal}]";
        tmux(&["list-panes", "-a", "-F", format])
    };
    // Whether or not it calls a No an error.
    for status in ["1", "0"] {
        std::fs::write(trial.path("cc/no"), status).unwrap();
        start(status);
        let text = screen(&format!("LEFT-{status}=0"));
        assert!(text.contains("choose Yes if you trust it"), "{text}");
        assert!(!text.contains("still running"), "{text}");
        let said = said(&trial.rally(&["status"]));
        let wanted = match status {
            "1" => "closed before it began; type `rally`, and choose Yes",
            _ => "none of its agents. `rally` starts the agents",
        };
        // Ubuntu 24.04's tmux 3.4 sometimes keeps a session whose program ended with 0, dead and with no status: 14 of
        // 300 on 2026-12-30, and none of 300 with 3.8 or with the 3.8b that Rally ships. What a person reads then is
        // still right, so only there it's accepted.
        let kept_by_3_4 = status == "0"
            && version == "tmux 3.4"
            && sessions().contains("watchman dead=1 status=[] signal=[]")
            && said.contains("closed before it began; type `rally`, and choose Yes");
        assert!(
            said.contains(wanted) || kept_by_3_4,
            "{said}\nThe sessions, by {version}:\n{}",
            sessions()
        );
        assert!(!said.contains("lamplighter   running"), "{said}");
    }

    // Asked again, and stopped from elsewhere with the question still open: that isn't a No.
    std::fs::remove_file(trial.path("cc/no")).unwrap();
    std::fs::write(trial.path("cc/untrusted"), "").unwrap();
    start("stopped");
    trial.wait_for(&["watchman 1"]);
    assert!(trial.rally(&["stop"]).status.success());
    let text = screen("LEFT-stopped=0");
    assert!(!text.contains("before it began"), "{text}");

    // And a Yes.
    std::fs::remove_file(trial.path("cc/untrusted")).unwrap();
    start("yes");
    trial.wait_for(&["lamplighter 0", "watchman 1"]);
}

/// RAL-330: teams get a window each unless the person chose the background, or was never asked.
#[test]
fn teams_open_windows_only_when_the_person_wants_them() {
    let trial = Trial::new();
    // Writes down whose window it is, and shows nothing.
    let app = trial.path("bin/xterm");
    std::fs::write(
        &app,
        "#!/bin/sh\necho \"$@\" >> \"$STAND_IN_LOG.windows\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&app, std::fs::Permissions::from_mode(0o755)).unwrap();
    trial.type_rally("one", "app");
    trial.wait_for(&["lamplighter 0", "watchman 1"]);
    let begin = |teams_in: &str| {
        let settings = format!(r#"{{"teams": 1, "terminal": "xterm"{teams_in}}}"#);
        std::fs::write(trial.path("h/settings.json"), settings).unwrap();
        let begun = trial
            .command(env!("CARGO_BIN_EXE_rally"), "app")
            .args(["begin", "--teams-only"])
            .env("DISPLAY", ":none")
            .env_remove("SSH_CONNECTION")
            .output()
            .unwrap();
        assert!(begun.status.success(), "{}", said(&begun));
        let said: serde_json::Value = serde_json::from_slice(&begun.stdout).unwrap();
        assert!(said["to_see_one"].as_str().unwrap().contains("attach"));
        said["windows_opened"].clone()
    };
    assert_eq!(
        begin(r#", "teams_in": "background""#),
        serde_json::json!([])
    );
    trial.wait_for(&["lamplighter 0", "team-1 0", "watchman 1"]);
    assert!(!trial.path("log.windows").exists());
    for asked in [r#", "teams_in": "window""#, ""] {
        assert_eq!(begin(asked), serde_json::json!(["team-1"]), "{asked}");
    }
}

/// RAL-330: Claude Code's own hook tells of a prompt in a hidden team, and `rally status` says how to see it, until the
/// turn ends, and never after a restart.
#[test]
fn a_hidden_team_at_a_prompt_says_so() {
    let trial = Trial::new();
    trial.type_rally("one", "app");
    trial.wait_for(&["lamplighter 0", "watchman 1"]);
    let begun = trial.rally(&["begin", "--teams-only", "--teams", "1"]);
    assert!(begun.status.success(), "{}", said(&begun));
    trial.wait_for(&["lamplighter 0", "team-1 0", "watchman 1"]);
    // As Claude Code runs it: by the shell, with what happened on its input.
    let run = |event: &str, told: &str| {
        let settings = std::fs::read(trial.path("h/parts/agents/team-1.settings.json")).unwrap();
        let settings: serde_json::Value = serde_json::from_slice(&settings).unwrap();
        let ours = settings["hooks"][event].as_array().unwrap().last().unwrap();
        let hook = &ours["hooks"][0];
        assert_eq!(hook["async"], true, "the agent never waits for it");
        let mut sh = trial.command("sh", "app");
        let mut hook = sh
            .args(["-c", hook["command"].as_str().unwrap()])
            .env("RALLY_AGENT", "team-1")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        use std::io::Write as _;
        let _ = hook.stdin.take().unwrap().write_all(told.as_bytes());
        let out = hook.wait_with_output().unwrap();
        assert!(
            out.status.success() && said(&out).is_empty(),
            "{}",
            said(&out)
        );
        ours["matcher"].as_str().unwrap_or_default().to_owned()
    };
    let wanted = "team-1 is waiting for you: `rally attach team-1`";
    let waits = |should: bool| {
        let until = Instant::now() + Duration::from_secs(30);
        loop {
            let status = said(&trial.rally(&["status"]));
            if status.contains(wanted) == should {
                return status;
            }
            assert!(Instant::now() < until, "wanted {should}: {status}");
            std::thread::sleep(Duration::from_millis(100));
        }
    };
    let asked = r#"{"notification_type": "permission_prompt", "message": "Bash: a-secret"}"#;
    let kinds = run("Notification", asked);
    assert!(kinds.split('|').any(|kind| kind == "permission_prompt"));
    let status = waits(true);
    assert!(
        status.contains("waiting for your answer: it asked"),
        "{status}"
    );
    let mark = trial.path("h/parts/agents/team-1.waiting.json");
    let kept = std::fs::read_to_string(&mark).unwrap();
    assert!(!kept.contains("a-secret"), "{kept}");

    // Something that isn't a notification leaves the mark, and the hook still succeeds.
    run("Notification", "not json");
    // The person looks, in a window of another size, and leaves without an answer.
    let rally = env!("CARGO_BIN_EXE_rally");
    trial.outer(&[
        "new-session",
        "-d",
        "-s",
        "look",
        "-x",
        "70",
        "-y",
        "20",
        rally,
        "attach",
        "team-1",
    ]);
    trial.wait_for(&["lamplighter 0", "team-1 1", "watchman 1"]);
    trial.close("look");
    trial.wait_for(&["lamplighter 0", "team-1 0", "watchman 1"]);
    waits(true);

    run("Stop", "{}");
    waits(false);
    run("Notification", asked);
    waits(true);
    // It goes with its session.
    let pid = Command::new("tmux")
        .arg("-S")
        .arg(trial.path("h/sessions/tmux.sock"))
        .args(["kill-session", "-t", "=team-1"])
        .status();
    assert!(pid.unwrap().success());
    waits(false);
    assert!(
        trial
            .rally(&["begin", "--teams-only", "--teams", "1"])
            .status
            .success()
    );
    trial.wait_for(&["lamplighter 0", "team-1 0", "watchman 1"]);
    let kept = std::fs::read_to_string(&mark).unwrap();
    assert!(kept.contains("not_begun"), "{kept}");
}

/// RAL-330: the trust question or a sign-in comes before any hook. This stand-in sits there and never runs one.
#[test]
fn a_team_that_never_begins_says_so() {
    let trial = Trial::new();
    trial.type_rally("one", "app");
    trial.wait_for(&["lamplighter 0", "watchman 1"]);
    std::fs::write(trial.path("cc/untrusted"), "").unwrap();
    let begun = trial.rally(&["begin", "--teams-only", "--teams", "1"]);
    assert!(begun.status.success(), "{}", said(&begun));
    let wanted = "team-1 hasn't begun: it may be asking you something. `rally attach team-1`";
    let status = said(&trial.rally(&["status"]));
    assert!(!status.contains(wanted), "only starting: {status}");
    let until = Instant::now() + Duration::from_secs(60);
    let status = loop {
        let status = said(&trial.rally(&["status"]));
        if status.contains(wanted) {
            break status;
        }
        assert!(Instant::now() < until, "{status}");
        std::thread::sleep(Duration::from_millis(500));
    };
    assert!(status.contains("its session hasn't begun"), "{status}");
    // The Watchman's hooks never ran either, but it has written its conversation: with hooks off nobody is told of it.
    assert!(!status.contains("watchman hasn't begun"), "{status}");
    // The person answers, and its session begins: Claude Code runs what Rally gave it for that.
    let settings = std::fs::read(trial.path("h/parts/agents/team-1.settings.json")).unwrap();
    let settings: serde_json::Value = serde_json::from_slice(&settings).unwrap();
    let ours = settings["hooks"]["SessionStart"]
        .as_array()
        .unwrap()
        .last()
        .unwrap();
    let hook = ours["hooks"][0]["command"].as_str().unwrap();
    let ran = trial
        .command("sh", "app")
        .args(["-c", hook])
        .output()
        .unwrap();
    assert!(ran.status.success(), "{}", said(&ran));
    let status = said(&trial.rally(&["status"]));
    assert!(!status.contains("team-1 hasn't begun"), "{status}");
}

/// RAL-346: each role runs the agent chosen for it, and is told only what's true of that one.
#[test]
fn each_role_runs_its_own_agent() {
    let trial = Trial::new();
    std::fs::copy(trial.path("bin/claude"), trial.path("bin/my-agent")).unwrap();
    std::fs::write(
        trial.path("h/settings.json"),
        r#"{"teams": 1, "terminal": "none", "agents":
            {"lamplighter": {"agent": "other", "command": ["my-agent", "--say", "{start}"]}}}"#,
    )
    .unwrap();
    trial.type_rally("one", "app");
    trial.wait_for(&["lamplighter 0", "watchman 1"]);
    let begun = trial.rally(&["begin", "--teams-only"]);
    assert!(begun.status.success(), "{}", said(&begun));
    trial.wait_for(&["lamplighter 0", "team-1 0", "watchman 1"]);
    for start in trial.starts(3) {
        let own = start[0] == "lamplighter";
        assert_eq!(start[2].starts_with("--say Read "), own, "{start:?}");
        assert_eq!(start[2].contains("--session-id"), !own, "{start:?}");
    }
    let status = said(&trial.rally(&["status", "--json"]));
    let status: serde_json::Value = serde_json::from_str(&status).unwrap();
    for agent in status["agents"].as_array().unwrap() {
        let own = agent["name"] == "lamplighter";
        assert_eq!(agent["address"].is_null(), own, "{agent}");
    }
    let parts = status["parts"].as_array().unwrap();
    let digest = parts.iter().find(|part| part["name"] == "digest").unwrap();
    assert!(
        digest["unsent"].is_null(),
        "the Watchman is sent it: {digest}"
    );
}

/// RAL-360: a role's program that's missing is said before anything starts, and never leaves a rally open.
#[test]
fn a_role_s_missing_program_is_said_before_anything_starts() {
    let trial = Trial::new();
    let settings = |program: &str| {
        let text = format!(
            r#"{{"teams": 1, "terminal": "none", "agents": {{"teams": {{"agent": "other", "command": ["{program}"]}}}}}}"#
        );
        std::fs::write(trial.path("h/settings.json"), text).unwrap();
    };
    let missing = "`not-here` isn't on the PATH";
    settings("not-here");
    // Its last words stay on the screen.
    let typed = format!("{}; sleep 300", env!("CARGO_BIN_EXE_rally"));
    let new = ["new-session", "-d", "-s", "no", "-x", "120", "-y", "40"];
    trial.outer(&[&new[..], &["sh", "-c", &typed]].concat());
    let until = Instant::now() + Duration::from_secs(30);
    loop {
        let shown = said(&trial.outer(&["capture-pane", "-p", "-t", "no"]));
        if shown.contains(missing) {
            break;
        }
        assert!(Instant::now() < until, "{shown}");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(trial.sessions().is_empty() && !trial.path("h/parts/parts.json").exists());

    // It went away after the start.
    std::fs::copy(trial.path("bin/claude"), trial.path("bin/was-here")).unwrap();
    settings("was-here");
    trial.type_rally("one", "app");
    trial.wait_for(&["lamplighter 0", "watchman 1"]);
    settings("not-here");
    let begun = trial.rally(&["begin", "--name", "x", "--project", "APP"]);
    assert!(
        !begun.status.success() && said(&begun).contains(missing),
        "{}",
        said(&begun)
    );
    settings("was-here");
    let begun = trial.rally(&["begin", "--name", "y", "--project", "APP"]);
    assert!(
        begun.status.success(),
        "no rally was left open: {}",
        said(&begun)
    );
    // Its teams run, so nothing has to be started, and the Watchman can still be seen.
    settings("not-here");
    let again = trial.rally(&["begin", "--teams-only"]);
    assert!(again.status.success(), "{}", said(&again));
    trial.type_rally("two", "app");
    trial.wait_for(&["lamplighter 0", "team-1 0", "watchman 2"]);
}

/// RAL-359: a role's own agent can be given its key, whether or not another role's agent takes one.
#[test]
fn a_role_s_own_agent_gets_its_key() {
    let trial = Trial::new();
    std::fs::copy(trial.path("bin/claude"), trial.path("bin/my-agent")).unwrap();
    let own =
        r#"{"agent": "other", "command": ["my-agent", "{start}"], "key_variable": "MY_AGENT_KEY"}"#;
    let settings = |main: &str| {
        let text = format!(
            r#"{{"teams": 1, "terminal": "none", "agent": "{main}", "agents": {{"lamplighter": {own}}}}}"#
        );
        std::fs::write(trial.path("h/settings.json"), text).unwrap();
    };
    let kept = |name: &str| {
        let until = Instant::now() + Duration::from_secs(20);
        let file = trial.path("h/keys").join(name);
        while !file.exists() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(50));
        }
        std::fs::read_to_string(file).unwrap_or_default()
    };
    // Codex takes none, so there's nothing to ask.
    settings("codex");
    trial.type_key("k1", &[("Enter = leave it", "sk-made-up-only")]);
    assert_eq!(kept("other-lamplighter").trim(), "sk-made-up-only");
    std::fs::remove_file(trial.path("h/keys/other-lamplighter")).unwrap();

    settings("claude");
    let key = "sk-made-up-0123456789";
    trial.type_key("k2", &[("Type a number", "2"), ("Enter = leave it", key)]);
    assert_eq!(kept("other-lamplighter").trim(), key);
    assert!(!trial.path("h/keys/claude").exists());
    trial.type_rally("one", "app");
    trial.wait_for(&["lamplighter 0", "watchman 1"]);
    for start in trial.starts(2) {
        let wanted = if start[0] == "lamplighter" { key } else { "" };
        assert_eq!(start[4], wanted, "{start:?}");
    }
}

/// An agent Rally knows nothing about, started by the person's own command.
#[test]
fn another_agent_runs_every_role_from_its_own_command() {
    let trial = Trial::new();
    let program = trial.path("bin/my-agent");
    std::fs::rename(trial.path("bin/claude"), &program).unwrap();
    std::fs::write(
        trial.path("h/settings.json"),
        r#"{"teams": 1, "terminal": "none", "agent": "other", "agent_command": ["my-agent", "--say", "{start}"], "agent_key_variable": "MY_AGENT_KEY"}"#,
    )
    .unwrap();
    let key = "sk-made-up-0123456789";
    std::fs::create_dir_all(trial.path("h/keys")).unwrap();
    std::fs::write(trial.path("h/keys/other"), key).unwrap();
    std::fs::set_permissions(
        trial.path("h/keys/other"),
        std::fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    trial.type_rally("one", "app");
    trial.wait_for(&["lamplighter 0", "watchman 1"]);
    let begun = trial.rally(&["begin", "--teams-only"]);
    assert!(begun.status.success(), "{}", said(&begun));
    trial.wait_for(&["lamplighter 0", "team-1 0", "watchman 1"]);
    for start in trial.starts(3) {
        let role = start[2]
            .strip_prefix("--say Read ")
            .and_then(|rest| rest.strip_suffix(" and do what it says."))
            .unwrap_or_else(|| panic!("{start:?}"));
        assert!(role.ends_with(&format!("/{}.md", start[0])), "{start:?}");
        let role = std::fs::read_to_string(role).unwrap();
        assert!(role.contains("## No messages here"), "{role}");
        assert_eq!((start[3].as_str(), start[4].as_str()), ("", key));
    }
    // It has its key, and tmux, whose command lines others can read, doesn't.
    for what in [
        &["list-panes", "-a", "-F", "#{pane_start_command}"][..],
        &["show-environment", "-t", "=team-1"],
        &["show-environment", "-g"],
    ] {
        let out = Command::new("tmux")
            .arg("-S")
            .arg(trial.path("h/sessions/tmux.sock"))
            .args(what)
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", said(&out));
        assert!(!said(&out).contains(key), "{what:?}");
    }
    // What Rally sends by itself reaches nobody, and no part says it's well (RAL-345).
    let words = said(&trial.rally(&["status"]));
    let digest = words.lines().find(|l| l.trim_start().starts_with("digest"));
    assert!(
        digest.is_some_and(|l| l.contains("NOT SENT: the Watchman's agent can't be sent messages")),
        "{words}"
    );
    // No address to write to, and a stop and start begins afresh with the same words.
    let status = said(&trial.rally(&["status", "--json"]));
    let status: serde_json::Value = serde_json::from_str(&status).unwrap();
    assert!(status["agents"][0]["address"].is_null(), "{status}");
    assert!(trial.rally(&["stop"]).status.success());
    trial.wait_for(&[]);
    trial.type_rally("two", "app");
    trial.wait_for(&["lamplighter 0", "watchman 1"]);
    // The team ran before the stop: the Watchman hasn't started it yet, so it hasn't stopped.
    let not_started = || {
        let status = said(&trial.rally(&["status", "--json"]));
        let status: serde_json::Value = serde_json::from_str(&status).unwrap();
        status["not_started"]["team-1"].clone()
    };
    assert_eq!(not_started(), "waiting");
    let starts = trial.starts(5);
    let told = |starts: &[Vec<String>]| {
        let mut told: Vec<String> = starts.iter().map(|start| start[2].clone()).collect();
        told.sort();
        told
    };
    assert_eq!(told(&starts[..2]), told(&starts[3..]));
    assert!(!said(&trial.rally(&["status"])).contains("paste"));

    // Another choice reaches only the sessions started after it. With no place in the command for
    // the first message, the person is told what to paste.
    std::fs::write(
        trial.path("h/settings.json"),
        r#"{"teams": 1, "terminal": "none", "agent": "other", "agent_command": ["my-agent"]}"#,
    )
    .unwrap();
    assert!(trial.rally(&["begin", "--teams-only"]).status.success());
    trial.wait_for(&["lamplighter 0", "team-1 0", "watchman 1"]);
    let status = said(&trial.rally(&["status"]));
    let lines: Vec<&str> = status
        .lines()
        .filter(|l| l.contains("paste this"))
        .collect();
    assert!(
        lines.len() == 1 && lines[0].ends_with("/team-1.md and do what it says."),
        "{status}"
    );
    std::fs::write(
        trial.path("h/settings.json"),
        r#"{"teams": 1, "terminal": "none"}"#,
    )
    .unwrap();
    let status = said(&trial.rally(&["status", "--json"]));
    let status: serde_json::Value = serde_json::from_str(&status).unwrap();
    for agent in status["agents"].as_array().unwrap() {
        assert!(agent["address"].is_null(), "{status}");
    }

    // Started since, and gone: it has stopped.
    assert!(not_started().is_null());
    let killed = Command::new("tmux")
        .arg("-S")
        .arg(trial.path("h/sessions/tmux.sock"))
        .args(["kill-session", "-t", "=team-1"])
        .output()
        .unwrap();
    assert!(killed.status.success(), "{}", said(&killed));
    trial.wait_for(&["lamplighter 0", "watchman 1"]);
    assert!(not_started().is_null());
}

/// Claude Code would ask about a folder that isn't a worktree of the project, and leave it out.
/// RAL-375: before the first question, and only where teams couldn't have copies.
#[test]
fn setup_says_first_that_teams_need_a_repository() {
    let trial = Trial::new();
    std::fs::remove_file(trial.path("h/settings.json")).unwrap();
    for (folder, wanted) in [("other", true), ("app", false)] {
        trial.type_rally(folder, folder);
        let until = Instant::now() + Duration::from_secs(20);
        let shown = loop {
            let shown = said(&trial.outer(&["capture-pane", "-p", "-t", folder]));
            if shown.contains("1 of 5.") {
                break shown;
            }
            assert!(Instant::now() < until, "{shown}");
            std::thread::sleep(Duration::from_millis(50));
        };
        let said = shown.find("Rally's teams need a git repository with a commit in it");
        assert_eq!(said.is_some(), wanted, "{shown}");
        assert!(said < shown.find("Setting up Rally"), "{shown}");
        trial.close(folder);
    }
}

#[test]
fn a_folder_with_no_repository_starts_without_a_checkout() {
    let trial = Trial::new();
    trial.type_rally("one", "other");
    trial.wait_for(&["lamplighter 0", "watchman 1"]);
    let starts = trial.starts(2);
    assert!(!starts[0][2].contains("--add-dir"), "{starts:?}");
}

/// RAL-322: a person's page first, and everything else one step behind it.
#[test]
fn help_is_one_short_page_and_all_of_it_is_still_there() {
    let trial = Trial::new();
    let help = |words: &[&str]| {
        let out = trial.rally(words);
        assert!(out.status.success(), "{words:?}: {}", said(&out));
        String::from_utf8(out.stdout).unwrap()
    };
    let short = help(&["--help"]);
    assert!(short.starts_with("Rally runs a team of coding agents on your project"));
    assert!(short.lines().count() <= 24, "{short}");
    assert!(short.lines().all(|line| line.len() <= 90), "{short}");
    for same in [&["-h"][..], &["help"], &["--as", "someone", "--help"]] {
        assert_eq!(help(same), short, "{same:?}");
    }

    let all = help(&["--help", "--all"]);
    for same in [
        &["--all", "--help"][..],
        &["help", "--all"],
        &["-h", "--all"],
    ] {
        assert_eq!(help(same), all, "{same:?}");
    }
    for word in [
        "submit",
        "send-back",
        "new-story",
        "wake",
        "restore",
        "--on-behalf",
        "--db ",
    ] {
        assert!(all.contains(&format!("  {word}")), "{word} in {all}");
    }

    // Every command it names is there, and what's only for writing to the ledger isn't in its help.
    let named: Vec<&str> = short
        .lines()
        .filter_map(|line| line.strip_prefix("  rally ")?.split_whitespace().next())
        .filter(|word| word.starts_with(|c: char| c.is_ascii_lowercase()) && *word != "start")
        .collect();
    assert_eq!(named.len(), 8, "{named:?}");
    for command in named {
        let own = help(&[command, "--help"]);
        assert!(own.contains(&format!("Usage: rally {command}")), "{own}");
        assert!(
            !own.contains("--on-behalf") && !own.contains("--request-key"),
            "{own}"
        );
        assert_eq!(help(&["help", command]), own);
        let first = own.lines().next().unwrap();
        assert!(
            first.len() <= 100,
            "{command} opens with one plain line: {first}"
        );
        for ours in ["view-settings.json", "rally web", "pairing"] {
            assert!(!own.contains(ours), "{command} says {ours}: {own}");
        }
    }
    // The agents' commands keep them, and the everyday ones still take them.
    for command in ["submit", "claim", "begin"] {
        let own = help(&[command, "--help"]);
        assert!(
            own.contains("--on-behalf") && own.contains("--request-key"),
            "{own}"
        );
    }
    help(&["status", "--on-behalf"]);
    // The options most people never need are there, after the rest.
    let view = help(&["view", "--help"]);
    // RAL-334: the names people try first mean the same, and no help lists them.
    for other in ["viewer", "dashboard"] {
        assert_eq!(help(&[other, "--help"]), view);
        for list in [help(&["--help"]), help(&["--help", "--all"])] {
            assert!(
                !list.lines().any(|line| {
                    let line = line.trim_start().trim_start_matches("rally ");
                    line.split_whitespace().next() == Some(other)
                }),
                "{other}: {list}"
            );
        }
    }
    let (usual, advanced) = view.split_once("Advanced options:").unwrap();
    for option in [
        "--restart",
        "--stop",
        "--no-open",
        "--browser",
        "--window",
        "--at",
    ] {
        assert!(usual.contains(option), "{option}: {view}");
    }
    for option in [
        "--bind",
        "--projects",
        "--backup-dir",
        "--summaries",
        "--watchman-summaries",
        "--key-file",
    ] {
        assert!(advanced.contains(option), "{option}: {view}");
    }
}

/// RAL-313: a name left out, and Rally stopped, each get an answer, and nothing starts.
#[test]
fn a_name_left_out_or_rally_stopped_says_what_to_do_and_starts_nothing() {
    let trial = Trial::new();
    let asked = |words: &[&str], ok: bool, wanted: &str| {
        let out = trial.rally(words);
        assert_eq!(out.status.success(), ok, "{words:?}: {}", said(&out));
        assert!(said(&out).contains(wanted), "{words:?}: {}", said(&out));
    };
    asked(
        &["attach"],
        false,
        "Rally isn't running. Type `rally` to start it.",
    );
    asked(
        &["restart"],
        false,
        "say which part, such as `rally restart viewer`: they are ",
    );
    asked(
        &["restart", "nonsense"],
        false,
        "there's no part called nonsense",
    );
    asked(
        &["restart", "viewer"],
        false,
        "Rally isn't running. Type `rally` to start it.",
    );
    asked(
        &["status"],
        true,
        "Rally isn't running. Type `rally` to start it.",
    );
    asked(&["stop", "--teams"], true, "No team was running.");
    asked(&["stop"], true, "Nothing was running.");
    assert!(
        !trial.path("h/parts/parts.json").exists(),
        "a part was started"
    );
}

#[test]
fn rally_with_no_terminal_says_so_in_a_few_lines_and_starts_nothing() {
    let trial = Trial::new();
    let before = std::fs::read_dir(trial.path("h")).map(Iterator::count).ok();
    let out = trial.rally(&[]);
    assert_eq!(out.status.code(), Some(2));
    assert!(out.stdout.is_empty(), "{}", said(&out));
    let words = String::from_utf8(out.stderr).unwrap();
    assert!(
        words.starts_with("Rally needs a terminal of its own"),
        "{words}"
    );
    assert!(words.lines().count() <= 12, "{words}");
    for command in ["status", "view", "stop", "setup", "key", "--help"] {
        assert!(words.contains(&format!("  rally {command} ")), "{words}");
    }
    assert!(!trial.path("h/sessions").exists() && !trial.path("h/parts").exists());
    let after = std::fs::read_dir(trial.path("h")).map(Iterator::count).ok();
    assert_eq!(before, after, "it made something");

    // An option with no command is another mistake, and a mistyped one another: a line or two, not a list.
    for words in [&["--as", "someone"][..], &["statsu"]] {
        let out = trial.rally(words);
        assert_eq!(out.status.code(), Some(2), "{words:?}");
        assert!(said(&out).contains("--help"), "{}", said(&out));
        assert!(said(&out).lines().count() <= 8, "{}", said(&out));
    }
}

/// Someone may also have a pairing of their own, with a ledger that isn't this Rally's.
#[test]
fn an_agent_never_falls_back_to_the_person_s_own_pairing() {
    let trial = Trial::new();
    std::fs::create_dir_all(trial.path("home/.config/rally")).unwrap();
    std::fs::write(trial.path("home/.config/rally/client.json"), "{}").unwrap();
    let show = |agent: bool| {
        let mut rally = trial.command(env!("CARGO_BIN_EXE_rally"), "app");
        rally.env("HOME", trial.path("home")).arg("show");
        for name in ["RALLY_CONFIG", "RALLY_DB"] {
            rally.env_remove(name);
        }
        if agent {
            rally.env("RALLY_AGENT", "team-1");
        }
        rally.output().unwrap()
    };
    let refused = show(true);
    assert!(!refused.status.success());
    assert!(
        said(&refused).contains("no pairing with its ledger"),
        "{}",
        said(&refused)
    );
    assert!(!said(&show(false)).contains("no pairing with its ledger"));
}

/// Whatever this account runs, tmux and the agents included, except Marshal's own shim, has no token to show.
#[test]
fn no_session_holds_marshal_s_token_and_an_older_one_isn_t_left_unheard() {
    let trial = Trial::new();
    trial.type_rally("one", "app");
    trial.wait_for(&["lamplighter 0", "watchman 1"]);
    let begin = || trial.rally(&["begin", "--teams-only", "--teams", "1"]);
    assert!(begin().status.success(), "{}", said(&begin()));
    trial.starts(3);
    let own = rally::own_marshal::OwnMarshal::of(&rally::home::Home::at(trial.path("h")));
    let token = own.token().unwrap();
    let mut agents = 0;
    for entry in std::fs::read_dir("/proc").unwrap().flatten() {
        for of in ["cmdline", "environ"] {
            // Another account's, or one that's gone.
            let Ok(text) = std::fs::read(entry.path().join(of)) else {
                continue;
            };
            let text = String::from_utf8_lossy(&text);
            assert!(!text.contains(&token), "{}/{of}", entry.path().display());
            agents += usize::from(of == "environ" && text.contains(own.config().to_str().unwrap()));
        }
    }
    assert!(agents >= 3, "it looked at {agents} of Rally's processes");

    // As if 0.1.0 had opened the Watchman, and its Marshal has gone since.
    let found = Command::new("find")
        .arg(trial.path("h/sessions"))
        .args(["-name", "watchman.json"])
        .output()
        .unwrap();
    let file = said(&found).trim().to_owned();
    let mut started: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    started.as_object_mut().unwrap().remove("has_token");
    std::fs::write(&file, started.to_string()).unwrap();
    for refused in [begin(), trial.rally(&["restart", "messages"])] {
        let words = said(&refused);
        assert!(!refused.status.success(), "{words}");
        assert!(
            words.contains("watchman started with an older Rally"),
            "{words}"
        );
        assert!(words.contains("`rally stop`, then `rally`"), "{words}");
    }
}

#[test]
fn begin_says_what_is_missing() {
    let trial = Trial::new();
    let out = trial.rally(&["begin", "--name", "x", "--project", "APP"]);
    assert!(
        !out.status.success() && said(&out).contains("isn't running"),
        "{}",
        said(&out)
    );
}

/// The code to sign in with is shown in the terminal, and never on the browser's command line.
#[cfg(target_os = "linux")]
#[test]
fn a_start_shows_the_dashboards_code_until_a_browser_is_signed_in() {
    use std::io::{Read as _, Write as _};
    let trial = Trial::new();
    let settings = r#"{"teams": 2, "terminal": "xterm"}"#;
    std::fs::write(trial.path("h/settings.json"), settings).unwrap();
    let start = |terminal: &str| {
        let folder = trial.path("app").display().to_string();
        let begun = trial.outer(&[
            "new-session",
            "-d",
            "-s",
            terminal,
            "-x",
            "120",
            "-y",
            "40",
            "-c",
            &folder,
            "env",
            "DISPLAY=:9",
            env!("CARGO_BIN_EXE_rally"),
        ]);
        assert!(begun.status.success(), "{}", said(&begun));
    };
    let screen = |name: &str| said(&trial.outer(&["capture-pane", "-p", "-J", "-t", name]));
    let opened = || std::fs::read_to_string(trial.path("log.opened")).unwrap_or_default();

    start("one");
    let until = Instant::now() + Duration::from_secs(60);
    while !screen("one").contains("Press Enter") {
        assert!(Instant::now() < until, "{}", screen("one"));
        std::thread::sleep(Duration::from_millis(50));
    }
    let shown = screen("one");
    let code = shown
        .lines()
        .map(str::trim)
        .find(|line| line.len() == 64 && line.chars().all(|c| c.is_ascii_hexdigit()))
        .unwrap_or_else(|| panic!("no code: {shown}"))
        .to_owned();
    // The Lamplighter is there already, or the dashboard would say that it isn't running.
    trial.wait_for(&["lamplighter 0", "watchman 0"]);
    // Rally doesn't wait for the browser, so it may write this after the code is shown.
    while !opened().ends_with('\n') {
        assert!(Instant::now() < until, "the browser was never opened");
        std::thread::sleep(Duration::from_millis(50));
    }
    let given = opened();
    let address = given.trim().strip_prefix("http://").unwrap();
    let address = address
        .strip_suffix('/')
        .expect("the bare address")
        .to_owned();
    assert!(!given.contains("code"), "{given}");

    let body = format!("code={code}");
    let mut viewer = std::net::TcpStream::connect(&address).unwrap();
    write!(
        viewer,
        "POST / HTTP/1.1\r\nHost: {address}\r\nOrigin: http://{address}\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut reply = String::new();
    viewer.read_to_string(&mut reply).unwrap();
    assert!(reply.starts_with("HTTP/1.1 303"), "{reply}");
    trial.outer(&["send-keys", "-t", "one", "Enter"]);
    trial.wait_for(&["lamplighter 0", "watchman 1"]);

    // The next start is on another port, opens the dashboard and asks for nothing.
    assert!(trial.rally(&["stop"]).status.success());
    trial.wait_for(&[]);
    start("two");
    trial.wait_for(&["lamplighter 0", "watchman 1"]);
    let opened = opened();
    let each: Vec<&str> = opened.lines().collect();
    assert_eq!(each.len(), 2, "{opened}");
    assert_ne!(
        each[0], each[1],
        "another account could have used the old port"
    );
}

/// RAL-306: `rally view` opens Rally's own viewer or none, and `rally stop` leaves none.
#[test]
fn the_dashboard_is_rally_s_own_and_ends_with_it() {
    let trial = Trial::new();
    let pairings = trial.path("h/parts/pairing");
    let viewers = || rally::view::find(|args| rally::view::reads_from(args, &pairings));
    let view = |args: &[&str]| {
        let mut command = trial.command(env!("CARGO_BIN_EXE_rally"), "app");
        command.arg("view").args(args).env_remove("RALLY_DB");
        command
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        command.spawn().unwrap()
    };
    let done = |args: &[&str]| view(args).wait_with_output().unwrap();
    let stray = || {
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let bind = port.local_addr().unwrap().to_string();
        drop(port);
        // As 0.1.0's `rally view` started one.
        let child = trial
            .command(env!("CARGO_BIN_EXE_rally"), "app")
            .env_remove("RALLY_DB")
            .arg("--config")
            .arg(pairings.join("viewer.json"))
            .args(["web", "--bind", &bind, "--home"])
            .arg(trial.path("h"))
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let until = Instant::now() + Duration::from_secs(20);
        while !rally::view::answering(&bind) {
            assert!(Instant::now() < until, "the stray never answered");
            std::thread::sleep(Duration::from_millis(50));
        }
        child
    };

    // Set up, and never started.
    let refused = done(&["--no-open"]);
    assert!(!refused.status.success() && said(&refused).contains("Type `rally`"));
    assert!(viewers().is_empty() && !trial.path("h/sessions").exists());

    // While it starts, both wait for it.
    trial.type_rally("one", "app");
    let until = Instant::now() + Duration::from_secs(60);
    while !trial.path("h/sessions/started-at").exists() {
        assert!(Instant::now() < until, "it never began to start");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(!trial.path("h/parts/pairing/viewer.json").exists());
    let (opened, kept) = (view(&["--no-open"]), view(&["--stop"]));
    let opened = opened.wait_with_output().unwrap();
    let kept = kept.wait_with_output().unwrap();
    assert!(
        opened.status.success() && said(&opened).contains("Waiting for it"),
        "{}",
        said(&opened)
    );
    assert!(
        !kept.status.success() && said(&kept).contains("rally restart viewer"),
        "{}",
        said(&kept)
    );
    let own = || {
        let text = std::fs::read_to_string(trial.path("h/parts/parts.json")).unwrap();
        let parts: serde_json::Value = serde_json::from_str(&text).unwrap();
        (
            u32::try_from(parts["processes"]["viewer"]["pid"].as_u64().unwrap()).unwrap(),
            format!("http://127.0.0.1:{}/", parts["ports"]["viewer"]),
        )
    };
    let (first, at) = own();
    assert!(said(&opened).contains(&at), "{}", said(&opened));
    assert_eq!(viewers(), [first]);
    trial.wait_for(&["lamplighter 0", "watchman 1"]);

    // Settings it can't start with aren't kept, and it comes back without them.
    let bad = done(&["--no-open", "--summaries", "APP=/nowhere"]);
    assert!(!bad.status.success(), "{}", said(&bad));
    let (back, _) = own();
    assert_eq!(viewers(), [back]);
    let kept = std::fs::read_to_string(pairings.join("view-settings.json")).unwrap();
    assert!(!kept.contains("nowhere"), "{kept}");

    let folder = trial.path("other").display().to_string();
    // Restarted, given other settings, or gone, it comes back as a part of Rally.
    // The `rally` that started it is still open in a terminal, and never collects an ended one.
    let mut before = back;
    for args in [
        &["--no-open", "--restart"][..],
        &["--no-open", "--watchman-summaries", &folder],
        &["--no-open"],
    ] {
        if args.len() == 1 {
            let killed = Command::new("kill")
                .args(["-KILL", &before.to_string()])
                .status();
            assert!(killed.unwrap().success());
            while viewers().contains(&before) {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        let out = done(args);
        let (now, now_at) = own();
        assert!(
            out.status.success() && said(&out).contains(&now_at),
            "{args:?}: {}",
            said(&out)
        );
        assert_ne!(now, before, "{args:?}: {}", said(&out));
        assert_eq!(viewers(), [now], "{args:?}");
        before = now;
    }
    let same = done(&["--no-open"]);
    assert!(same.status.success() && own().0 == before);
    let moved = done(&["--no-open", "--bind", "127.0.0.1:7399"]);
    assert!(!moved.status.success() && said(&moved).contains("--bind"));
    let status = said(&trial.rally(&["status"]));
    assert!(!status.contains("NOT OK"), "{status}");

    // A setting it can no longer start with is set aside, and said before the Watchman covers it.
    assert!(trial.rally(&["stop"]).status.success());
    trial.wait_for(&[]);
    let gone = trial.path("h/parts/pairing/view-settings.json");
    let mut bad: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&gone).unwrap()).unwrap();
    bad["projects"] = "/nowhere.json".into();
    std::fs::write(&gone, bad.to_string()).unwrap();
    trial.type_rally("two", "app");
    let until = Instant::now() + Duration::from_secs(60);
    let screen = || said(&trial.outer(&["capture-pane", "-p", "-J", "-t", "two"]));
    while !screen().contains("Press Enter") {
        assert!(Instant::now() < until, "{}", screen());
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(screen().contains("set-aside-1.json"), "{}", screen());
    trial.outer(&["send-keys", "-t", "two", "Enter"]);
    trial.wait_for(&["lamplighter 0", "watchman 1"]);

    // One left by 0.1.0 goes with `rally stop`, or `rally view --stop` after it.
    let mut left = stray();
    assert_eq!(viewers().len(), 2);
    let stopped = trial.rally(&["stop"]);
    assert!(stopped.status.success(), "{}", said(&stopped));
    assert_eq!(viewers(), Vec::<u32>::new());
    left.wait().unwrap();
    let refused = done(&["--no-open"]);
    assert!(!refused.status.success() && said(&refused).contains("Type `rally`"));
    assert_eq!(viewers(), Vec::<u32>::new());
    let mut left = stray();
    let ended = done(&["--stop"]);
    assert!(said(&ended).contains("stopped 1"), "{}", said(&ended));
    assert_eq!(viewers(), Vec::<u32>::new());
    left.wait().unwrap();
    assert!(said(&done(&["--stop"])).contains("no viewer was running"));
}
