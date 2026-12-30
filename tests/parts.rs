//! Rally's own background parts (RAL-274), really started: Postgres, the service and the viewer, with a
//! stand-in for Marshal unless `RALLY_TEST_MARSHAL_BIN` names a folder with the real one.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use rally::home::Home;
use rally::parts::{NAMES, Programs, Set};

/// Listens where `marshal-daemon` would, and says which Postgres it was given.
const STAND_IN: &str = r#"#!/usr/bin/env python3
import os, socket, time
def listen(name):
    host, port = os.environ[name].rsplit(":", 1)
    s = socket.create_server((host, int(port))); return s
a, b = listen("MARSHAL_BIND"), listen("MARSHAL_HOOK_BIND")
print(sorted(k for k in os.environ if k.startswith(("RALLY_", "MARSHAL_", "MYKO_", "PG"))), flush=True)
time.sleep(3600)
"#;

struct Scratch {
    dir: tempfile::TempDir,
    programs: Programs,
}

impl Scratch {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let marshal = std::env::var_os("RALLY_TEST_MARSHAL_BIN").map_or_else(
            || {
                let bin = dir.path().join("bin");
                std::fs::create_dir(&bin).unwrap();
                for name in ["marshal-daemon", "marshal-shim"] {
                    std::fs::write(bin.join(name), STAND_IN).unwrap();
                    std::fs::set_permissions(
                        bin.join(name),
                        std::fs::Permissions::from_mode(0o755),
                    )
                    .unwrap();
                }
                bin
            },
            PathBuf::from,
        );
        let programs = Programs {
            rally: env!("CARGO_BIN_EXE_rally").into(),
            postgres: rally::scratch_pg::bin_dir(),
            marshal_daemon: marshal.join("marshal-daemon"),
            marshal_shim: marshal.join("marshal-shim"),
        };
        Self { dir, programs }
    }

    fn root(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn set(&self, name: &str) -> Set<'_> {
        Set::new(&Home::at(self.root(name)), &self.programs)
    }
}

/// Stops the parts however the test ends.
struct Stop<'a>(Set<'a>);
impl Drop for Stop<'_> {
    fn drop(&mut self) {
        let _ = self.0.stop();
    }
}

/// `rally` as an agent runs it, with only what `wiring` gave.
fn rally(set: &Set, who: &str, args: &[&str]) -> (bool, String) {
    let wiring = set.wiring(who, false).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_rally"));
    for name in wiring.unset {
        command.env_remove(name);
    }
    let out = command.args(args).envs(wiring.env).output().unwrap();
    let text = [out.stdout, out.stderr].concat();
    (
        out.status.success(),
        String::from_utf8_lossy(&text).into_owned(),
    )
}

fn pids(root: &Path) -> serde_json::Value {
    let text = std::fs::read_to_string(root.join("parts/parts.json")).unwrap();
    serde_json::from_str::<serde_json::Value>(&text).unwrap()["processes"].clone()
}

fn all_ok(set: &Set) -> bool {
    set.health().iter().all(|part| part.ok)
}

#[test]
fn one_start_does_it_all_and_the_data_stays() {
    let scratch = Scratch::new();
    let root = scratch.root("one");
    let set = Stop(scratch.set("one"));
    assert!(
        set.0.health().iter().all(|part| !part.ok),
        "nothing runs before a start"
    );
    assert!(!root.exists(), "asking changes nothing");

    let parts = set.0.start().unwrap();
    assert_eq!(parts.started, NAMES);
    assert!(all_ok(&set.0), "{:?}", set.0.health());
    let first = pids(&root);

    // The one command a newcomer's agents need, with no setting but what they were given.
    let (ok, said) = rally(&set.0, "team-1", &["ready", "DEMO-1"]);
    assert!(ok, "{said}");
    let (ok, said) = rally(&set.0, "team-1", &["claim", "DEMO-1", "--team", "team-1"]);
    assert!(ok, "{said}");

    // A second start, and two at once, find the first.
    assert!(set.0.start().unwrap().started.is_empty());
    std::thread::scope(|s| {
        let both = [s.spawn(|| set.0.start()), s.spawn(|| set.0.start())];
        for start in both {
            assert!(start.join().unwrap().unwrap().started.is_empty());
        }
    });
    assert_eq!(pids(&root), first);

    // The viewer can only tick off and answer, and starts with no one else's projects.
    let viewer = std::fs::read_to_string(root.join("parts/ledger/machines.json")).unwrap();
    let machines: serde_json::Value = serde_json::from_str(&viewer).unwrap();
    assert_eq!(machines["viewer"]["viewer"], true, "{machines}");
    let viewer: rally::access::Pairing = serde_json::from_str(
        &std::fs::read_to_string(root.join("parts/pairing/viewer.json")).unwrap(),
    )
    .unwrap();
    let who = rally::client::request(&viewer, "GET", "/v1/whoami", None, &[]).unwrap();
    let who: serde_json::Value = serde_json::from_str(&who.body).unwrap();
    assert_eq!(
        (&who["viewer"], &who["answers"]),
        (&true.into(), &true.into()),
        "{who}"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("parts/pairing/projects.json"))
            .unwrap()
            .trim(),
        "[]"
    );
    // `rally view` finds this one, rather than starting another.
    let (ok, said) = rally(&set.0, "watchman", &["view", "--no-open"]);
    assert!(
        ok && said.contains(parts.viewer.as_ref().unwrap()) && !said.contains("started the viewer"),
        "{said}"
    );

    set.0.stop().unwrap();
    assert!(
        set.0.health().iter().all(|part| !part.ok),
        "{:?}",
        set.0.health()
    );
    for (name, process) in first.as_object().unwrap() {
        let pid = process["pid"].as_u64().unwrap();
        assert!(
            !Path::new(&format!("/proc/{pid}")).exists(),
            "{name} still runs"
        );
    }

    let again = set.0.start().unwrap();
    assert_eq!(again.started, NAMES);
    assert_eq!(again.viewer, parts.viewer, "a listener keeps its port");
    let (_, said) = rally(&set.0, "team-1", &["show", "DEMO-1", "--field", "state"]);
    assert_eq!(said.trim(), "claimed");
}

#[test]
fn a_part_that_died_is_started_again_and_a_restart_keeps_the_rest() {
    let scratch = Scratch::new();
    let root = scratch.root("one");
    let set = Stop(scratch.set("one"));
    set.0.start().unwrap();
    let before = pids(&root);
    let service = before["service"]["pid"].to_string();
    assert!(
        Command::new("kill")
            .args(["-KILL", &service])
            .status()
            .unwrap()
            .success()
    );
    while set.0.health().iter().all(|part| part.ok) {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let health = set.0.health();
    assert_eq!(
        health
            .iter()
            .filter(|part| !part.ok)
            .map(|part| part.name.as_str())
            .collect::<Vec<_>>(),
        ["service"]
    );
    assert_eq!(set.0.start().unwrap().started, ["service"]);

    set.0.restart("viewer").unwrap();
    let after = pids(&root);
    assert_ne!(after["viewer"], before["viewer"]);
    assert_eq!(after["database"], before["database"]);
    set.0.restart("database").unwrap();
    assert!(all_ok(&set.0), "{:?}", set.0.health());
    assert!(
        set.0
            .restart("postgres")
            .unwrap_err()
            .contains("database, messages, service, viewer, digest, backups")
    );
}

#[test]
fn two_rallies_on_one_machine_never_meet() {
    let scratch = Scratch::new();
    // Long, and with a space and a quote in it: too much for a socket's path, and for a careless shell.
    let long = format!("it's {}", "a long folder name/".repeat(8));
    let (one, two) = (Stop(scratch.set("one")), Stop(scratch.set(&long)));
    one.0.start().unwrap();
    two.0.start().unwrap();
    assert!(rally(&one.0, "a", &["ready", "ONE-1"]).0);
    let (ok, said) = rally(&two.0, "a", &["show", "ONE-1"]);
    assert!(!ok && said.contains("isn't in the ledger"), "{said}");
    one.0.stop().unwrap();
    assert!(
        all_ok(&two.0),
        "stopping one leaves the other: {:?}",
        two.0.health()
    );
}

#[test]
fn data_it_cant_read_is_left_alone() {
    let scratch = Scratch::new();
    let set = Stop(scratch.set("one"));
    set.0.start().unwrap();
    set.0.stop().unwrap();
    let data = scratch.root("one").join("parts/postgres");
    let version = data.join("PG_VERSION");
    let was = std::fs::read_to_string(&version).unwrap();

    std::fs::write(&version, "9\n").unwrap();
    let why = set.0.start().unwrap_err();
    assert!(
        why.contains("made by Postgres 9") && why.contains("Nothing was changed"),
        "{why}"
    );
    std::fs::write(&version, was).unwrap();

    std::fs::rename(&data, data.with_extension("away")).unwrap();
    let why = set.0.start().unwrap_err();
    assert!(why.contains("is gone"), "{why}");
    assert!(
        !data.exists(),
        "a lost database isn't quietly replaced by an empty one"
    );
    std::fs::rename(data.with_extension("away"), &data).unwrap();
    assert_eq!(set.0.start().unwrap().started, NAMES);
}

#[test]
fn an_agent_gets_this_marshal_and_only_the_permission_it_was_given() {
    let scratch = Scratch::new();
    let set = Stop(scratch.set("one"));
    assert!(
        set.0.wiring("team-1", false).is_err(),
        "nothing to wire before a start"
    );
    set.0.start().unwrap();
    let wiring = set.0.wiring("team-1", false).unwrap();
    let env: std::collections::HashMap<_, _> = wiring.env.into_iter().collect();
    assert!(
        !env.contains_key("RALLY_DB"),
        "with it, every write goes past the service (RAL-269)"
    );
    assert_eq!(env["RALLY_NAME"], "team-1");
    let other: std::collections::HashMap<_, _> = set
        .0
        .wiring("team-2", false)
        .unwrap()
        .env
        .into_iter()
        .collect();
    assert_ne!(
        env["RALLY_CONFIG"], other["RALLY_CONFIG"],
        "each has its own allowance of writes"
    );
    let read = |path: PathBuf| -> serde_json::Value {
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
    };
    let mcp = read(wiring.mcp_config.unwrap());
    let shim = &mcp["mcpServers"]["marshal"]["env"];
    // The shim reads this file before the person's own `~/.config/marshal/daemon-address`.
    let file = Path::new(shim["XDG_CONFIG_HOME"].as_str().unwrap()).join("marshal/daemon-address");
    let address = std::fs::read_to_string(file).unwrap();
    assert_eq!(address.trim(), env["MARSHAL_DAEMON_ADDRESS"]);
    assert_eq!(address.trim(), env["RALLY_MARSHAL_ADDRESS"]);
    assert_eq!(
        read(wiring.settings.unwrap())["permissions"],
        serde_json::Value::Null
    );
    let allowed = read(set.0.wiring("team-1", true).unwrap().settings.unwrap());
    assert_eq!(
        allowed["permissions"],
        serde_json::json!({"allow": rally::settings::allowed_rules("team-1")})
    );
    for bad in ["", "../x", "Team 1", "a;b", "rally", "viewer", "you"] {
        assert!(set.0.wiring(bad, false).is_err(), "{bad:?}");
    }
}

/// An agent's session with the real Marshal, as `rally` and Claude Code start one, idle until a message comes.
struct Listening {
    shim: std::process::Child,
    wait: std::process::Child,
}

impl Listening {
    /// `who`, working in `<root>/../project` with the session `id`, which the launcher wrote down.
    fn start(scratch: &Scratch, set: &Set, root: &Path, who: &str, id: &str) -> Self {
        use std::io::Write;
        // As `rally begin` leaves it.
        let project = scratch.root("project");
        std::fs::create_dir_all(&project).unwrap();
        let hash = <sha2::Sha256 as sha2::Digest>::digest(project.as_os_str().as_encoded_bytes());
        let sessions = Home::at(root).sessions().unwrap();
        let ours = sessions.join(format!("project-{}", hex::encode(&hash[..4])));
        std::fs::create_dir_all(&ours).unwrap();
        std::fs::write(
            sessions.join("project.json"),
            serde_json::json!({"project": project}).to_string(),
        )
        .unwrap();
        std::fs::write(ours.join(format!("{who}.id")), id).unwrap();
        assert_eq!(
            rally::launch::address(&Home::at(root), who).as_deref(),
            Some(id)
        );

        // A session's own shim, as Claude Code starts it from the files `wiring` wrote.
        let wiring = set.wiring(who, false).unwrap();
        let mcp: serde_json::Value =
            serde_json::from_slice(&std::fs::read(wiring.mcp_config.unwrap()).unwrap()).unwrap();
        let server = &mcp["mcpServers"]["marshal"];
        let mut command = Command::new(server["command"].as_str().unwrap());
        let (env, unset) = (wiring.env, wiring.unset);
        for name in &unset {
            command.env_remove(name);
        }
        command.envs(env.clone());
        for (name, value) in server["env"].as_object().unwrap() {
            command.env(name, value.as_str().unwrap());
        }
        let mut shim = command
            .env("CLAUDE_CODE_SESSION_ID", id)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let to = shim.stdin.as_mut().unwrap();
        for line in [
            serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
                "protocolVersion": "2025-06-18", "capabilities": {},
                "clientInfo": {"name": "rally-e2e", "version": "0"}}}),
            serde_json::json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        ] {
            writeln!(to, "{line}").unwrap();
        }
        // Claude Code hears through the `Stop` hook in the settings `wiring` wrote: it waits, and says what came.
        let settings: serde_json::Value =
            serde_json::from_slice(&std::fs::read(wiring.settings.unwrap()).unwrap()).unwrap();
        let hook = settings["hooks"]["Stop"][0]["hooks"][0]["command"]
            .as_str()
            .unwrap()
            .to_owned();
        let mut wait = Command::new("timeout");
        wait.args(["90", "sh", "-c", &hook]);
        for name in unset {
            wait.env_remove(name);
        }
        let mut wait = wait
            .envs(env)
            .env("CLAUDE_CODE_SESSION_ID", id)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let input =
            serde_json::json!({"session_id": id, "hook_event_name": "Stop", "cwd": project});
        write!(wait.stdin.take().unwrap(), "{input}").unwrap();
        Self { shim, wait }
    }

    /// What came, once something did.
    fn heard(mut self) -> String {
        let out = self.wait.wait_with_output().unwrap();
        let _ = self.shim.kill();
        let _ = self.shim.wait();
        String::from_utf8_lossy(&[out.stdout, out.stderr].concat()).into_owned()
    }
}

fn no_real_marshal() -> bool {
    let missing = std::env::var_os("RALLY_TEST_MARSHAL_BIN").is_none();
    if missing {
        eprintln!("skipped: RALLY_TEST_MARSHAL_BIN isn't set");
    }
    missing
}

/// Needs the real Marshal: the digest goes to the session the launcher wrote down for the Watchman.
#[test]
fn the_watchman_hears_what_a_team_records() {
    if no_real_marshal() {
        return;
    }
    let scratch = Scratch::new();
    let root = scratch.root("one");
    let set = Stop(scratch.set("one"));
    set.0.start().unwrap();
    let id = "e2e00274-0000-4000-8000-000000000274";
    let watchman = Listening::start(&scratch, &set.0, &root, "watchman", id);
    let (ok, why) = rally(&set.0, "team-1", &["ready", "DEMO-1"]);
    assert!(ok, "{why}");
    let all = watchman.heard();
    let log = std::fs::read_to_string(root.join("logs/digest.log")).unwrap_or_default();
    assert!(
        all.contains("Rally ledger, records 1–1"),
        "never heard. The hook said: {all}\nThe digest: {log}"
    );
}

/// Sends one request to the viewer at `at`, and gives its status and all it answered.
fn ask_viewer(at: &str, method: &str, path: &str, headers: &str, body: &str) -> (u16, String) {
    use std::io::{Read, Write};
    let mut stream = std::net::TcpStream::connect(at).unwrap();
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nHost: {at}\r\nOrigin: http://{at}\r\nConnection: close\r\n\
         Content-Length: {}\r\n{headers}\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut text = String::new();
    stream.read_to_string(&mut text).unwrap();
    let status = text.split_whitespace().nth(1).unwrap().parse().unwrap();
    (status, text)
}

/// RAL-289, with the real Marshal: a question from a team `rally` started is answered on its dashboard, and the
/// answer reaches that team's idle session within seconds.
#[test]
fn a_team_hears_the_answer_given_on_the_dashboard() {
    if no_real_marshal() {
        return;
    }
    let scratch = Scratch::new();
    let root = scratch.root("one");
    let set = Stop(scratch.set("one"));
    set.0.start().unwrap();
    let id = "e2e00289-0000-4000-8000-000000000289";
    let team = Listening::start(&scratch, &set.0, &root, "team-1", id);
    let ask = [
        "block",
        "--team",
        "team-1",
        "--on-team",
        "operator",
        "--note",
        "which colour?",
    ];
    let (ok, why) = rally(&set.0, "team-1", &ask);
    assert!(ok, "{why}");

    // Signed in as a browser is.
    let run: serde_json::Value =
        serde_json::from_slice(&std::fs::read(root.join("parts/pairing/view-run.json")).unwrap())
            .unwrap();
    let at = run["settings"]["bind"].as_str().unwrap();
    let login = Command::new(env!("CARGO_BIN_EXE_rally"))
        .arg("--config")
        .arg(root.join("parts/pairing/viewer.json"))
        .args(["web", "--bind", at, "--login"])
        .output()
        .unwrap();
    let said: serde_json::Value = serde_json::from_slice(&login.stdout)
        .unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&login.stderr)));
    let code = said["open"]
        .as_str()
        .unwrap()
        .split_once("code=")
        .unwrap()
        .1;
    let (status, text) = ask_viewer(
        at,
        "POST",
        "/",
        "Content-Type: application/x-www-form-urlencoded\r\n",
        &format!("code={code}"),
    );
    assert_eq!(status, 303, "{text}");
    let cookie = text.split_once("rally_view=").unwrap().1;
    let cookie = format!(
        "Cookie: rally_view={}\r\n",
        cookie.split(';').next().unwrap()
    );
    let mut status = serde_json::Value::Null;
    for _ in 0..100 {
        let (_, text) = ask_viewer(at, "GET", "/api/status", &cookie, "");
        let body = text.split_once("\r\n\r\n").unwrap().1;
        let body = &body[body.find('{').unwrap()..=body.rfind('}').unwrap()];
        status = serde_json::from_str(body).unwrap_or_default();
        if status["ledger"]["inbox"]["open"] == 1 && status["answers"]["available"] == true {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let token = status["tick"]["token"]
        .as_str()
        .unwrap_or_else(|| panic!("{status}"));
    let item = &status["ledger"]["inbox"]["items"][0]["seq"];
    let since = std::time::Instant::now();
    let (code, text) = ask_viewer(
        at,
        "POST",
        "/api/answer",
        &format!("{cookie}x-rally-tick: {token}\r\n"),
        &serde_json::json!({"item": item, "answer": "the blue one"}).to_string(),
    );
    assert_eq!(code, 200, "{text}");
    assert!(text.contains(r#""delivery":"sent""#), "{text}");
    let all = team.heard();
    let took = since.elapsed();
    let log = std::fs::read_to_string(root.join("logs/viewer.log")).unwrap_or_default();
    assert!(
        all.contains("The answer: the blue one") && all.contains("no permission"),
        "never heard. The hook said: {all}\nThe viewer: {log}"
    );
    assert!(
        took < std::time::Duration::from_secs(10),
        "it took {took:?}"
    );
    println!("heard after {took:?}: {all}");
}

#[test]
fn a_stop_leaves_a_backup_that_restores() {
    let scratch = Scratch::new();
    let root = scratch.root("one");
    let set = Stop(scratch.set("one"));
    set.0.start().unwrap();
    let said = |set: &Set| {
        set.health()
            .into_iter()
            .find(|part| part.name == "backups")
            .unwrap()
    };
    assert_eq!(said(&set.0).detail, "nothing to back up yet");
    assert!(rally(&set.0, "team-1", &["ready", "DEMO-1"]).0);
    // Eight older days, of which the oldest go.
    let backups = root.join("backups");
    set.0.stop().unwrap();
    let days = || {
        let mut names: Vec<String> = std::fs::read_dir(&backups)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    };
    let today = days().pop().unwrap();
    assert_eq!(days(), std::slice::from_ref(&today));
    for n in 1..=8 {
        let old = backups.join(format!("2020-01-0{n}"));
        std::fs::create_dir(&old).unwrap();
        for name in ["records.jsonl", "head.json"] {
            std::fs::copy(backups.join(&today).join(name), old.join(name)).unwrap();
        }
    }
    set.0.start().unwrap();
    assert!(
        said(&set.0).ok && said(&set.0).detail.contains("less than an hour ago"),
        "{:?}",
        said(&set.0)
    );
    assert!(rally(&set.0, "team-1", &["claim", "DEMO-1", "--team", "team-1"]).0);
    set.0.stop().unwrap();
    assert_eq!(days().len(), 7);
    assert_eq!(days()[0], "2020-01-03");

    // One command, from a stopped Rally, using nothing but what it brings.
    let restore = |from: &str| {
        let at = std::time::Instant::now();
        let said = set.0.restore(from);
        println!("restore {from}: {:?}", at.elapsed());
        said
    };
    let state = |set: &Set| {
        set.start().unwrap();
        rally(set, "team-1", &["show", "DEMO-1", "--field", "state"])
            .1
            .trim()
            .to_owned()
    };
    assert!(
        set.0
            .backups_said()
            .contains(&format!("{today}  2 records")),
        "{}",
        set.0.backups_said()
    );
    let said = restore("2020-01-03").unwrap();
    assert!(
        said.contains("as it was in 2020-01-03, at record 1"),
        "{said}"
    );
    assert!(
        set.0.health().iter().all(|part| !part.ok),
        "it was stopped, so it's stopped again"
    );
    assert_eq!(state(&set.0), "ready");
    // The ledger goes on from there, and so do its backups.
    assert!(rally(&set.0, "team-1", &["ready", "DEMO-2"]).0);
    set.0.stop().unwrap();

    // And back again, while Rally runs. The agents' pairings still work.
    let before = days()
        .into_iter()
        .find(|name| name.starts_with("before-"))
        .unwrap();
    set.0.start().unwrap();
    let said = restore(&before).unwrap();
    assert!(
        said.contains("at record 2") && said.contains("rally restore --from before-"),
        "{said}"
    );
    assert!(all_ok(&set.0), "{:?}", set.0.health());
    assert_eq!(state(&set.0), "claimed");
    assert!(!rally(&set.0, "team-1", &["show", "DEMO-2"]).0);
    set.0.stop().unwrap();

    // A ledger the service won't open is still set aside, and the backup restored.
    // With fewer records than its newest backup, it isn't let near that backup: the database is kept instead.
    for name in ["records.jsonl", "head.json"] {
        std::fs::copy(backups.join(&today).join(name), root.join(name)).unwrap();
    }
    restore("2020-01-03").unwrap();
    for name in ["records.jsonl", "head.json"] {
        std::fs::copy(root.join(name), backups.join(&today).join(name)).unwrap();
    }
    let said = restore("2020-01-04").unwrap();
    assert!(
        said.contains("so it's kept in the database before_"),
        "{said}"
    );
    set.0.stop().unwrap();

    // Its head file says records are missing from the end.
    let head = serde_json::json!({"seq": 99, "hash": "ab".repeat(32)}).to_string();
    std::fs::write(root.join("parts/ledger/ledger.head"), head).unwrap();
    let why = set.0.start().unwrap_err();
    assert!(
        why.contains("records were removed") && why.contains("`rally restore`"),
        "{why}"
    );
    let health = set.0.health();
    let bad: Vec<_> = health
        .iter()
        .filter(|part| !part.ok)
        .map(|part| part.name.as_str())
        .collect();
    assert_eq!(bad, ["service"]);
    restore("2020-01-04").unwrap();
    assert_eq!(state(&set.0), "ready");

    // A damaged or missing backup changes nothing.
    std::fs::write(backups.join("2020-01-05/records.jsonl"), "{}\n").unwrap();
    for bad in ["2020-01-05", "2019-01-01", "..", ""] {
        let why = restore(bad).unwrap_err();
        assert!(
            why.contains("Nothing was changed") || why.contains("no backup called"),
            "{why}"
        );
    }
    assert_eq!(state(&set.0), "ready");
}

/// The Watchman writes down a plan while everyone else works, and nobody's writes are held up (RAL-271).
#[test]
fn six_agents_at_once_dont_hold_each_other_up() {
    let scratch = Scratch::new();
    let set = Stop(scratch.set("one"));
    set.0.start().unwrap();
    let slowest = std::sync::Mutex::new(Vec::new());
    let run = |who: &str, args: &[&str]| {
        let at = std::time::Instant::now();
        let (ok, said) = rally(&set.0, who, args);
        assert!(ok, "{who} {args:?}: {said}");
        slowest
            .lock()
            .unwrap()
            .push((at.elapsed(), who.to_owned(), args.join(" ")));
    };
    std::thread::scope(|s| {
        s.spawn(|| (0..60).for_each(|n| run("watchman", &["ready", &format!("PLAN-{n}")])));
        for (at, who) in ["lamplighter", "team-1", "team-2", "team-3", "team-4"]
            .into_iter()
            .enumerate()
        {
            let run = &run;
            s.spawn(move || {
                for n in 0..8 {
                    let story = format!("{}-{n}", ["LAMP", "ONE", "TWO", "THREE", "FOUR"][at]);
                    run(who, &["ready", &story]);
                    run(who, &["claim", &story, "--team", who]);
                    run(who, &["release", &story, "--team", who]);
                }
            });
        }
    });
    let mut all = slowest.into_inner().unwrap();
    all.sort();
    let (longest, who, what) = all.last().unwrap();
    println!(
        "{} writes, the slowest {longest:?}: {who} {what}",
        all.len()
    );
    // One that's told to wait waits at least a second, and then some.
    assert!(longest.as_secs() < 5, "{who} waited {longest:?} for {what}");
}
