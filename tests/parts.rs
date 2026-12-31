//! Rally's own background parts (RAL-274), really started: Postgres, the service and the viewer, with a
//! stand-in for Marshal unless `RALLY_TEST_MARSHAL_BIN` names a folder with the real one.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use rally::home::Home;
use rally::own_marshal::OwnMarshal;
use rally::parts::{NAMES, Programs, Set};

const STAND_IN: &str = include_str!("stand_in_marshal.py");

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
    let wiring = set
        .wiring(&rally::agent::Agent::default(), who, false)
        .unwrap();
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

/// Where each part listens, by name.
fn ports(root: &Path) -> serde_json::Value {
    let text = std::fs::read_to_string(root.join("parts/parts.json")).unwrap();
    let written: serde_json::Value = serde_json::from_str(&text).unwrap();
    let at = |(name, port): (&String, &serde_json::Value)| {
        (name.clone(), format!("127.0.0.1:{port}").into())
    };
    written["ports"]
        .as_object()
        .unwrap()
        .iter()
        .map(at)
        .collect::<serde_json::Map<_, _>>()
        .into()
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
    assert_ne!(
        again.viewer, parts.viewer,
        "a page another account left open on the old port would read this Rally through the person's own browser"
    );
    let (_, said) = rally(&set.0, "team-1", &["show", "DEMO-1", "--field", "state"]);
    assert_eq!(said.trim(), "claimed");

    // RAL-353: what the person said and what's in hand, for the person and for whichever agent has the role next.
    for args in [
        &[
            "grant",
            "--team",
            "watchman",
            "--scope",
            "instruction",
            "--direct",
            "--note",
            "ask me before a release",
        ][..],
        &[
            "team-state",
            "watchman",
            "working",
            "--note",
            "checking DEMO-1",
        ],
    ] {
        let (ok, said) = rally(&set.0, "watchman", args);
        assert!(ok, "{said}");
    }
    let (ok, said) = rally(&set.0, "team-1", &["role", "watchman"]);
    let lines: Vec<&str> = said.trim().lines().collect();
    // No agent was chosen in this home, so none is named.
    assert!(ok && lines[0] == "The Watchman", "{said}");
    assert!(
        lines[3].starts_with("- ") && lines[3].ends_with(": \"ask me before a release\""),
        "{said}"
    );
    assert!(
        lines[4].starts_with("Now, as of ") && lines[4].ends_with(": checking DEMO-1"),
        "{said}"
    );
    let (ok, said) = rally(&set.0, "team-1", &["role", "teams"]);
    assert!(!ok && said.contains("name one, such as team-1"), "{said}");

    // Asked for its status over and over, the service refuses to check its records each time. It answered, so
    // it's well, and `rally status` says what it couldn't look at.
    let mut refused = 0;
    for _ in 0..15 {
        let mut status = Command::new(env!("CARGO_BIN_EXE_rally"));
        let out = status
            .args(["status", "--json"])
            .env("RALLY_HOME", &root)
            .env_remove("RALLY_AGENT")
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&out.stdout).into_owned();
        let status: serde_json::Value = serde_json::from_str(&said).unwrap();
        let service = &status["parts"][2];
        assert_eq!(
            (&service["name"], &service["ok"]),
            (&"service".into(), &true.into()),
            "{said}"
        );
        refused += usize::from(service["detail"].as_str().unwrap().contains("too often"));
    }
    assert!(refused > 0, "it never reached the limit");
}

#[test]
fn a_part_that_died_is_startedagain_and_a_restart_keeps_the_rest() {
    let scratch = Scratch::new();
    let root = scratch.root("one");
    let set = Stop(scratch.set("one"));
    set.0.start().unwrap();
    // `checks` asks the service whether a rally is open as it starts. Killed during that, the service would rightly
    // leave `checks` unwell too, for another minute.
    while set
        .0
        .health()
        .iter()
        .any(|part| part.detail == "is starting")
    {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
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
            .contains("database, messages, service, viewer, digest, checks, backups")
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

/// RAL-325: a port is chosen while it's free, and another program can take it before the part does.
#[test]
fn a_port_taken_just_before_a_part_starts_is_swapped_for_another() {
    for (part, setting) in [
        ("messages", "MARSHAL_BIND"),
        ("messages", "MARSHAL_HOOK_BIND"),
        ("messages", "MARSHAL_MYKO_BIND"),
        ("service", "--bind"),
        ("viewer", "--bind"),
    ] {
        let mut scratch = Scratch::new();
        // In front of the real program: says where it was told to listen, and waits until that's taken.
        let real = match part {
            "messages" => scratch.programs.marshal_daemon.clone(),
            _ => scratch.programs.rally.clone(),
        };
        let (at, go) = (scratch.root("at"), scratch.root("go"));
        let front = scratch.root("front");
        let which = match part {
            "messages" => format!("at=${setting}"),
            "service" => {
                "case \" $* \" in *' serve '*) all=$*; at=${all#*--bind }; at=${at%% *};; esac"
                    .to_owned()
            }
            _ => "case \" $* \" in *' web '*) all=$*; at=${all#*--bind }; at=${at%% *};; esac"
                .to_owned(),
        };
        let text = format!(
            "#!/bin/sh\nat=\n{which}\nif [ -n \"$at\" ] && [ ! -e '{at}' ]; then\n  echo \"$at\" >'{at}.new'; mv '{at}.new' '{at}'\n  \
             while [ ! -e '{go}' ]; do sleep 0.02; done\nfi\nexec '{real}' \"$@\"\n",
            at = at.display(),
            go = go.display(),
            real = real.display()
        );
        std::fs::write(&front, text).unwrap();
        std::fs::set_permissions(&front, std::fs::Permissions::from_mode(0o755)).unwrap();
        match part {
            "messages" => scratch.programs.marshal_daemon = front,
            _ => scratch.programs.rally = front,
        }
        let set = Stop(scratch.set("one"));
        let taken = std::thread::scope(|s| {
            let start = s.spawn(|| set.0.start());
            let until = std::time::Instant::now() + std::time::Duration::from_secs(60);
            while !at.exists() {
                assert!(
                    std::time::Instant::now() < until && !start.is_finished(),
                    "{part} never started"
                );
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            let first = std::fs::read_to_string(&at).unwrap().trim().to_owned();
            let taken = std::net::TcpListener::bind(&first).unwrap();
            std::fs::write(&go, "").unwrap();
            start.join().unwrap().unwrap();
            taken
        });
        let first = taken.local_addr().unwrap().to_string();
        assert!(all_ok(&set.0), "{part}: {:?}", set.0.health());
        let now = ports(&scratch.root("one"));
        assert!(
            now.as_object()
                .unwrap()
                .values()
                .all(|port| *port != first.as_str()),
            "{part}: {first} is another program's, in {now}"
        );
        assert!(rally(&set.0, "team-1", &["ready", "DEMO-1"]).0, "{part}");
    }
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
        set.0
            .wiring(&rally::agent::Agent::default(), "team-1", false)
            .is_err(),
        "nothing to wire before a start"
    );
    set.0.start().unwrap();
    let wiring = set
        .0
        .wiring(&rally::agent::Agent::default(), "team-1", false)
        .unwrap();
    let env: std::collections::HashMap<_, _> = wiring.env.into_iter().collect();
    assert!(
        !env.contains_key("RALLY_DB"),
        "with it, every write goes past the service (RAL-269)"
    );
    assert_eq!(env["RALLY_NAME"], "team-1");
    let other: std::collections::HashMap<_, _> = set
        .0
        .wiring(&rally::agent::Agent::default(), "team-2", false)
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
    let mcp = read(wiring.files.paths["mcp"].clone());
    let server = &mcp["mcpServers"]["marshal"];
    assert_eq!(server["args"][0], rally::own_marshal::SHIM_COMMAND);
    // The shim reads this file before the person's own `~/.config/marshal/daemon-address`.
    let marshal = OwnMarshal::of(&Home::at(scratch.root("one")));
    let address = marshal.address().unwrap();
    assert!(address.starts_with("wss://"), "{address}");
    assert_eq!(address, env["MARSHAL_DAEMON_ADDRESS"]);
    assert_eq!(address, env["RALLY_MARSHAL_ADDRESS"]);
    let token = marshal.token().unwrap();
    assert!(
        env.values().all(|value| !value.contains(&token)),
        "tmux gets these on its command line"
    );
    let denied = [
        "Bash(*rally* read-key*)".to_owned(),
        format!("Read(/{}/keys/**)", scratch.root("one").display()),
    ];
    let settings = read(wiring.files.paths["settings"].clone());
    assert_eq!(settings["permissions"], serde_json::json!({"deny": denied}));
    assert!(
        settings["apiKeyHelper"].is_null(),
        "it would come before the person's own sign-in"
    );
    let allowed = read(
        set.0
            .wiring(&rally::agent::Agent::default(), "team-1", true)
            .unwrap()
            .files
            .paths["settings"]
            .clone(),
    );
    assert_eq!(
        allowed["permissions"],
        serde_json::json!({"deny": denied, "allow": rally::agent::Agent::default().allowed_rules("team-1")})
    );
    for bad in ["", "../x", "Team 1", "a;b", "rally", "viewer", "you"] {
        assert!(
            set.0
                .wiring(&rally::agent::Agent::default(), bad, false)
                .is_err(),
            "{bad:?}"
        );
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
        let wiring = set
            .wiring(&rally::agent::Agent::default(), who, false)
            .unwrap();
        let mcp: serde_json::Value =
            serde_json::from_slice(&std::fs::read(wiring.files.paths["mcp"].clone()).unwrap())
                .unwrap();
        let server = &mcp["mcpServers"]["marshal"];
        let mut command = Command::new(server["command"].as_str().unwrap());
        for arg in server["args"].as_array().unwrap() {
            command.arg(arg.as_str().unwrap());
        }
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
            .env("HOME", someone_with_a_marshal(scratch))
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
            serde_json::from_slice(&std::fs::read(wiring.files.paths["settings"].clone()).unwrap())
                .unwrap();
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
            .env("HOME", someone_with_a_marshal(scratch))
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
    fn heard(self) -> String {
        self.read(None)
    }

    /// What came, once something did. Then the session has read `message`, by its shim, and ends.
    fn read(mut self, message: Option<&str>) -> String {
        use std::io::Write;
        let out = self.wait.wait_with_output().unwrap();
        if let Some(message) = message {
            let ack = serde_json::json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {
                "name": "ack_messages", "arguments": {"message_ids": [message]}}});
            writeln!(self.shim.stdin.as_mut().unwrap(), "{ack}").unwrap();
            std::thread::sleep(std::time::Duration::from_secs(2));
        }
        let _ = self.shim.kill();
        let _ = self.shim.wait();
        String::from_utf8_lossy(&[out.stdout, out.stderr].concat()).into_owned()
    }
}

/// The home of someone who uses a Marshal of their own, with a pairing that's no good for ours.
fn someone_with_a_marshal(scratch: &Scratch) -> PathBuf {
    let home = scratch.root("person");
    let theirs = home.join(".config/marshal");
    std::fs::create_dir_all(&theirs).unwrap();
    let pin = "ab".repeat(32);
    let code = Command::new("python3")
        .args(["-c", "import base64,sys;print(base64.urlsafe_b64encode(sys.argv[1].encode()).decode().rstrip('='))"])
        .arg(serde_json::json!({"address": "127.0.0.1:9", "hooks": "127.0.0.1:9", "fingerprint": pin,
                                "token": "theirs", "name": "theirs"}).to_string())
        .output()
        .unwrap();
    let code = String::from_utf8(code.stdout).unwrap();
    for (name, text) in [
        ("pairing", format!("marshal-pairing-v1:{code}")),
        ("daemon-address", "wss://127.0.0.1:9\n".to_owned()),
        ("tls-pin", format!("{pin}\n")),
    ] {
        std::fs::write(theirs.join(name), text).unwrap();
    }
    home
}

/// An agent's program, started as its files from `wiring` say, by someone with a Marshal of their own.
fn as_agent(scratch: &Scratch, set: &Set, who: &str, id: &str, what: AsAgent) -> Command {
    let wiring = set
        .wiring(&rally::agent::Agent::default(), who, false)
        .unwrap();
    let read = |path: &Path| -> serde_json::Value {
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
    };
    let mut command = match what {
        AsAgent::Tools => {
            let server = read(&wiring.files.paths["mcp"])["mcpServers"]["marshal"].clone();
            let mut command = Command::new(server["command"].as_str().unwrap());
            for arg in server["args"].as_array().unwrap() {
                command.arg(arg.as_str().unwrap());
            }
            for (name, value) in server["env"].as_object().unwrap() {
                command.env(name, value.as_str().unwrap());
            }
            command
        }
        AsAgent::Hook(event) => {
            let hooks =
                read(&wiring.files.paths["settings"])["hooks"][event][0]["hooks"][0].clone();
            let mut command = Command::new("sh");
            command.arg("-c").arg(hooks["command"].as_str().unwrap());
            command
        }
        AsAgent::Rally(args) => {
            let mut command = Command::new(env!("CARGO_BIN_EXE_rally"));
            command.args(args);
            command
        }
    };
    for name in wiring.unset {
        command.env_remove(name);
    }
    command
        .envs(wiring.env)
        .env("CLAUDE_CODE_SESSION_ID", id)
        .env("HOME", someone_with_a_marshal(scratch))
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    command
}

enum AsAgent<'a> {
    Tools,
    Hook(&'a str),
    Rally(&'a [&'a str]),
}

/// What a program that's given `input` says, once it ends.
fn told(mut command: Command, input: &str) -> String {
    use std::io::Write;
    let mut child = command.spawn().unwrap();
    let _ = child.stdin.take().unwrap().write_all(input.as_bytes());
    let out = child.wait_with_output().unwrap();
    String::from_utf8_lossy(&[out.stdout, out.stderr].concat()).into_owned()
}

/// An agent's Marshal tools, as Claude Code keeps them.
struct Tools {
    child: std::process::Child,
    said: std::sync::mpsc::Receiver<serde_json::Value>,
}

impl Tools {
    fn start(mut command: Command) -> Self {
        use std::io::BufRead;
        let mut child = command.stderr(std::process::Stdio::null()).spawn().unwrap();
        let from = std::io::BufReader::new(child.stdout.take().unwrap());
        let (to, said) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in from.lines().map_while(Result::ok) {
                let _ = to.send(serde_json::from_str(&line).unwrap_or_default());
            }
        });
        let mut tools = Self { child, said };
        tools.ask(
            "initialize",
            serde_json::json!({"protocolVersion": "2025-06-18", "capabilities": {},
                               "clientInfo": {"name": "rally-e2e", "version": "0"}}),
        );
        tools
    }

    fn ask(&mut self, method: &str, params: serde_json::Value) -> serde_json::Value {
        use std::io::Write;
        let to = self.child.stdin.as_mut().unwrap();
        let ask =
            serde_json::json!({"jsonrpc": "2.0", "id": method, "method": method, "params": params});
        writeln!(to, "{ask}").unwrap();
        loop {
            let limit = std::time::Duration::from_secs(40);
            let said = self
                .said
                .recv_timeout(limit)
                .expect("no answer from the tools");
            if said["id"] == method {
                return said;
            }
        }
    }

    /// Sends once the other session has joined.
    fn send(&mut self, to: &str, body: &str) {
        let mut last = serde_json::Value::Null;
        for _ in 0..20 {
            last = self.ask(
                "tools/call",
                serde_json::json!({"name": "send_message", "arguments": {"to": to, "body": body}}),
            );
            if last["result"]["content"][0]["text"]
                .as_str()
                .is_some_and(|text| text.contains("message_id"))
            {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
        panic!("it couldn't send: {last}");
    }
}

impl Drop for Tools {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The ports a process listens on.
fn listens_on(pid: &str) -> Vec<String> {
    let out = Command::new("ss").arg("-ltnpH").output().unwrap();
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|line| line.contains(&format!("pid={pid},")))
        .map(|line| line.split_whitespace().nth(3).unwrap().to_owned())
        .collect()
}

/// The first line a caller with no token gets, over plain HTTP.
fn asked_plainly(at: &str, request: &str) -> String {
    use std::io::{Read, Write};
    let mut to = std::net::TcpStream::connect(at).unwrap();
    to.set_read_timeout(Some(std::time::Duration::from_secs(5)))
        .unwrap();
    let _ = write!(
        to,
        "{request}\r\nHost: {at}\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
    );
    let mut got = Vec::new();
    let _ = to.read_to_end(&mut got);
    let got = String::from_utf8_lossy(&got).into_owned();
    got.lines().next().unwrap_or_default().to_owned()
}

fn detail(set: &Set, name: &str) -> (bool, String) {
    let health = set.health();
    let part = health.iter().find(|part| part.name == name).unwrap();
    (part.ok, part.detail.clone())
}

/// Every way in to our Marshal asks for a token that's only in its own file.
#[test]
fn no_one_gets_in_to_marshal_without_the_token_and_it_shows_nowhere() {
    let scratch = Scratch::new();
    let root = scratch.root("one");
    let set = Stop(scratch.set("one"));
    set.0.start().unwrap();
    let own = OwnMarshal::of(&Home::at(&root));
    let token = own.token().unwrap();
    for who in ["watchman", "team-1"] {
        set.0
            .wiring(&rally::agent::Agent::default(), who, true)
            .unwrap();
    }
    assert_eq!(holding(&root, &token), [own.file("local-token")]);
    let processes = pids(&root);
    for (name, process) in processes.as_object().unwrap() {
        for of in ["cmdline", "environ"] {
            let text = std::fs::read(format!("/proc/{}/{of}", process["pid"])).unwrap();
            let text = String::from_utf8_lossy(&text).into_owned();
            assert!(!text.contains(&token), "{name}'s {of} has it");
        }
    }

    // Someone with a token of their own, and what anyone may know: the ports, and the certificate.
    let other = Home::at(scratch.root("other"));
    let theirs = OwnMarshal::of(&other);
    std::fs::create_dir_all(theirs.file("")).unwrap();
    std::fs::write(theirs.file("local-token"), "made-up\n").unwrap();
    std::fs::copy(own.file("tls-pin"), theirs.file("tls-pin")).unwrap();
    let at = |name: &str| ports(&root)[name].as_str().unwrap().to_owned();
    own.takes_messages(&at("messages")).unwrap();
    own.takes_hooks(&at("hooks")).unwrap();
    for refused in [
        theirs.takes_messages(&at("messages")),
        theirs.takes_hooks(&at("hooks")),
    ] {
        let why = refused.unwrap_err();
        assert!(why.contains("refused Rally's token"), "{why}");
    }
    // The two it shows and the two behind them.
    let listening = listens_on(&processes["messages"]["pid"].to_string());
    let real = std::env::var_os("RALLY_TEST_MARSHAL_BIN").is_some();
    assert_eq!(listening.len(), if real { 4 } else { 3 }, "{listening:?}");
    for at in listening {
        for request in [
            "GET /myko HTTP/1.1\r\nUpgrade: websocket\r\nConnection: Upgrade",
            "POST /hook/prompt-submit HTTP/1.1",
        ] {
            let said = asked_plainly(&at, request);
            assert!(
                ["", "HTTP/1.1 401 ", "HTTP/1.1 404 ", "HTTP/1.1 405 "]
                    .iter()
                    .any(|no| if no.is_empty() {
                        !said.starts_with("HTTP")
                    } else {
                        said.starts_with(no)
                    }),
                "{at} answered {request:?} with {said:?}"
            );
        }
    }
}

/// What went wrong is said apart, and nothing is started, or left, open instead.
#[test]
fn a_token_that_cant_be_used_is_said_in_plain_words() {
    let scratch = Scratch::new();
    let root = scratch.root("one");
    let set = Stop(scratch.set("one"));
    set.0.start().unwrap();
    let file = OwnMarshal::of(&Home::at(&root)).file("local-token");
    let kept = std::fs::read_to_string(&file).unwrap();
    let mode = |mode| {
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    let before = pids(&root);

    mode(0o000);
    let (ok, why) = detail(&set.0, "messages");
    assert!(
        !ok && why.starts_with("Rally can't read its Marshal token"),
        "{why}"
    );
    assert_eq!(set.0.start().unwrap_err(), why);
    let agent = rally::agent::Agent::default();
    assert_eq!(set.0.wiring(&agent, "team-1", false).unwrap_err(), why);
    assert_eq!(pids(&root), before, "the agents it let in still use it");
    mode(0o600);
    assert!(detail(&set.0, "messages").0);

    std::fs::write(&file, "another\n").unwrap();
    let (ok, why) = detail(&set.0, "messages");
    assert!(!ok && why.contains("refused Rally's token"), "{why}");
    assert_eq!(set.0.start().unwrap_err(), why);
    assert_eq!(set.0.restart("messages").unwrap_err(), why);
    assert_eq!(
        pids(&root),
        before,
        "agents with the old token still use it"
    );
    std::fs::write(&file, &kept).unwrap();

    set.0.stop().unwrap();
    mode(0o000);
    let why = set.0.start().unwrap_err();
    assert!(
        why.starts_with("Rally can't read its Marshal token"),
        "{why}"
    );
    assert!(pids(&root)["messages"].is_null());
    mode(0o600);
    set.0.start().unwrap();
    assert_eq!(std::fs::read_to_string(&file).unwrap(), kept);
}

/// 0.1.0's Marshal asked for no token, and agents that were opened with it have none.
#[test]
fn a_marshal_an_older_rally_started_is_left_alone_until_a_stop() {
    let scratch = Scratch::new();
    let root = scratch.root("one");
    let set = Stop(scratch.set("one"));
    set.0.start().unwrap();
    // As 0.1.0 wrote it.
    let file = root.join("parts/parts.json");
    let mut written: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    written.as_object_mut().unwrap().remove("messages_ask");
    std::fs::write(&file, written.to_string()).unwrap();
    let before = pids(&root);

    let said = rally::parts::OPEN_MARSHAL;
    assert_eq!(detail(&set.0, "messages"), (false, said.to_owned()));
    assert_eq!(set.0.start().unwrap_err(), said);
    for part in ["messages", "viewer", "database"] {
        assert_eq!(set.0.restart(part).unwrap_err(), said);
    }
    let agent = rally::agent::Agent::default();
    assert_eq!(set.0.wiring(&agent, "team-1", false).unwrap_err(), said);
    let none = rally::view::Settings::default();
    let (_, notes) = set.0.dashboard(&none, false).unwrap();
    assert!(notes.is_empty(), "it's as it was: {notes:?}");
    assert_eq!(set.0.dashboard(&none, true).unwrap_err(), said);
    assert_eq!(pids(&root), before);

    set.0.stop().unwrap();
    set.0.start().unwrap();
    assert!(all_ok(&set.0), "{:?}", set.0.health());
}

/// Needs the real Marshal: a message each way by an agent's tools, its hooks and `rally`, for someone whose own
/// Marshal Rally's must not be mixed up with, and one that waits in Postgres through a restart.
#[test]
fn agents_hear_each_other_and_a_restart_loses_nothing() {
    if no_real_marshal() {
        return;
    }
    let scratch = Scratch::new();
    let root = scratch.root("one");
    let set = Stop(scratch.set("one"));
    set.0.start().unwrap();
    let ids = [
        "e2e00011-0000-4000-8000-000000000001",
        "e2e00011-0000-4000-8000-000000000002",
    ];
    let [watchman, team] = ids;
    let agent = |who: &str, id: &str, what: AsAgent| as_agent(&scratch, &set.0, who, id, what);
    let event = |id: &str, name: &str| {
        serde_json::json!({"session_id": id, "hook_event_name": name, "cwd": scratch.dir.path(),
                           "source": "startup", "prompt": "go on"})
        .to_string()
    };
    let mut tools = [("watchman", watchman), ("team-1", team)].map(|(who, id)| {
        told(
            agent(who, id, AsAgent::Hook("SessionStart")),
            &event(id, "SessionStart"),
        );
        Tools::start(agent(who, id, AsAgent::Tools))
    });
    let hears = |who: &str, id: &str| {
        told(
            agent(who, id, AsAgent::Hook("UserPromptSubmit")),
            &event(id, "UserPromptSubmit"),
        )
    };

    tools[0].send(team, "from the watchman's tools");
    let heard = hears("team-1", team);
    assert!(heard.contains("from the watchman's tools"), "{heard}");
    tools[1].send(watchman, "from the team's tools");
    let heard = hears("watchman", watchman);
    assert!(heard.contains("from the team's tools"), "{heard}");
    let roster = told(agent("team-1", team, AsAgent::Rally(&["roster"])), "");
    assert!(
        roster.contains(watchman) && roster.contains(team),
        "{roster}"
    );

    let own = OwnMarshal::of(&Home::at(&root));
    let (token, pin) = (own.token().unwrap(), own.pin().unwrap());
    tools[0].send(team, "sent before the restart");
    set.0.restart("messages").unwrap();
    assert_eq!((own.token().unwrap(), own.pin().unwrap()), (token, pin));
    let heard = hears("team-1", team);
    assert!(heard.contains("sent before the restart"), "{heard}");
    // The tools that were open all along find it again.
    tools[1].send(watchman, "sent after the restart");
    let heard = hears("watchman", watchman);
    assert!(heard.contains("sent after the restart"), "{heard}");
}

fn no_real_marshal() -> bool {
    let missing = std::env::var_os("RALLY_TEST_MARSHAL_BIN").is_none();
    if missing {
        eprintln!("skipped: RALLY_TEST_MARSHAL_BIN isn't set");
    }
    missing
}

/// The files under `dir` that hold `text`.
fn holding(dir: &Path, text: &str) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut folders = vec![dir.to_owned()];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(folder).unwrap().flatten() {
            let kind = entry.file_type().unwrap();
            if kind.is_dir() {
                folders.push(entry.path());
            } else if kind.is_file() {
                // One that went while we looked, as the database's do, holds nothing.
                let bytes = std::fs::read(entry.path()).unwrap_or_default();
                if bytes.windows(text.len()).any(|w| w == text.as_bytes()) {
                    found.push(entry.path());
                }
            }
        }
    }
    found
}

/// Types at a program in a real terminal. Its arguments are pairs, what to wait for and then what to
/// type, and the program's own after `--`. It prints all that the terminal showed.
const TYPIST: &str = r#"
import os, pty, select, sys
split = sys.argv.index("--")
turns, program = sys.argv[1:split], sys.argv[split + 1:]
pid, terminal = pty.fork()
if pid == 0:
    os.execv(program[0], program)
at = 0
seen = b""
def more():
    global seen
    if not select.select([terminal], [], [], 30)[0]:
        sys.exit("it went quiet: " + seen.decode())
    try:
        got = os.read(terminal, 4096)
    except OSError:
        got = b""
    seen += got
    return got
for wait, answer in zip(turns[::2], turns[1::2]):
    while wait.encode() not in seen[at:]:
        if not more():
            sys.exit("it ended: " + seen.decode())
    at = seen.index(wait.encode(), at) + len(wait)
    os.write(terminal, answer.encode().decode("unicode_escape").encode())
while more():
    pass
os.waitpid(pid, 0)
sys.stdout.write(seen.decode())
"#;

/// Runs `rally` in a real terminal for a person whose Claude Code, a stand-in, isn't signed in.
fn typed(scratch: &Scratch, root: &Path, turns: &[&str], args: &[&str]) -> String {
    let bin = scratch.root("agent");
    std::fs::create_dir_all(&bin).unwrap();
    let claude = bin.join("claude");
    std::fs::write(&claude, "#!/bin/sh\necho '{\"loggedIn\": false}'\n").unwrap();
    std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::var_os("PATH").unwrap();
    let path = std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(&path)));
    let out = Command::new("python3")
        .args(["-c", TYPIST])
        .args(turns)
        .arg("--")
        .arg(env!("CARGO_BIN_EXE_rally"))
        .args(args)
        .env("PATH", path.unwrap())
        .env("RALLY_HOME", root)
        .env_remove("ANTHROPIC_API_KEY")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn stopping_setup_says_so_and_keeps_the_answers_and_a_key_can_be_changed() {
    let scratch = Scratch::new();
    let root = scratch.root("one");
    let home = Home::at(&root);
    // Before an agent is chosen there's nothing to keep, and the next time none is taken for theirs (RAL-369).
    let turns = ["number > ", "\\n", "number > ", "q\\n"];
    let shown = typed(&scratch, &root, &turns, &[]);
    assert!(
        shown.contains("Rally hasn't started. Type `rally`"),
        "{shown}"
    );
    assert!(!root.join("setup-unfinished").exists());
    // Ctrl+D, q, and Ctrl+C where typing is hidden.
    for (turns, args) in [
        (
            &[
                "number > ",
                "1\\n",
                "no key > ",
                "\\n",
                "window > ",
                "background\\n",
                "4 background > ",
                "\\x04",
            ][..],
            &[][..],
        ),
        (
            &["1 > ", "\\n", "no key > ", "\\n", "background > ", "q\\n"],
            &[],
        ),
        (&["1 > ", "\\n", "no key > ", "\\x03"], &[]),
    ] {
        let shown = typed(&scratch, &root, turns, args);
        assert!(
            shown.contains("Rally hasn't started. Your answers so far are kept"),
            "{shown}"
        );
        assert!(!root.join("settings.json").exists());
    }
    // Finished, but with no way in for the agent, nothing starts.
    let all = [
        "1 > ",
        "\\n",
        "no key > ",
        "\\n",
        "background > ",
        "\\n",
        "4 background > ",
        "2\\n",
        "no > ",
        "\\n",
    ];
    let shown = typed(&scratch, &root, &all, &[]);
    assert!(
        shown.contains("still needs a way in, so Rally hasn't started"),
        "{shown}"
    );
    assert!(root.join("settings.json").exists() && !root.join("parts").exists());

    // Nor the next time, when there's nothing left to ask.
    let shown = typed(&scratch, &root, &[], &[]);
    assert!(
        shown.contains("so Rally hasn't started") && !shown.contains("1 of"),
        "{shown}"
    );
    assert!(!root.join("parts").exists());

    let kept = || {
        rally::key::read(&home, "claude")
            .unwrap()
            .map(|key| key.reveal().to_owned())
    };
    let asks = "it is > ";
    let shown = typed(&scratch, &root, &[asks, "sk-made-up-1\\n"], &["key"]);
    assert!(
        !shown.contains("sk-made-up-1") && shown.contains("Key taken"),
        "{shown}"
    );
    assert_eq!(kept().as_deref(), Some("sk-made-up-1"));
    typed(&scratch, &root, &[asks, "\\n"], &["key"]);
    typed(&scratch, &root, &[asks, "sk-made-up-2\\n"], &["key"]);
    assert_eq!(kept().as_deref(), Some("sk-made-up-2"));
    let shown = typed(&scratch, &root, &[asks, "remove\\n"], &["key"]);
    assert!(shown.contains("removed") && kept().is_none(), "{shown}");
    let shown = typed(&scratch, &root, &[], &["key", "sk-made-up-3"]);
    assert!(
        shown.contains("alone") && !shown.contains("sk-made-up-3"),
        "{shown}"
    );
}

/// A key given to setup is in its own file and nowhere else in a Rally that ran, was backed up and
/// stopped (RAL-291).
#[test]
fn an_agents_key_is_found_in_its_own_file_only() {
    const MADE_UP: &str = "sk-made-up-for-the-leak-search-8261";
    let scratch = Scratch::new();
    let root = scratch.root("one");
    let home = Home::at(&root);
    let set = Stop(scratch.set("one"));
    let key = format!("{MADE_UP}\\n");
    let turns = [
        "number > ",
        "1\\n",
        "no key > ",
        &key,
        "window > ",
        "\\n",
        "4 background > ",
        "\\n",
        "no > ",
        "yes\\n",
    ];
    let shown = typed(&scratch, &root, &turns, &["setup"]);
    assert!(
        shown.contains("Saved.") && !shown.contains(MADE_UP),
        "{shown}"
    );
    set.0.start().unwrap();
    let wiring = set
        .0
        .wiring(&rally::agent::Agent::default(), "team-1", true)
        .unwrap();
    for (name, value) in &wiring.env {
        assert!(!value.contains(MADE_UP), "{name}");
    }
    let settings: serde_json::Value =
        serde_json::from_slice(&std::fs::read(wiring.files.paths["settings"].clone()).unwrap())
            .unwrap();
    // As Claude Code runs it: through the shell, wherever it is.
    let helper = settings["apiKeyHelper"].as_str().unwrap();
    let ran = |line: &str| {
        let out = Command::new("sh")
            .args(["-c", line])
            .env_clear()
            .output()
            .unwrap();
        let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
        (out.status.success(), text(&out.stdout), text(&out.stderr))
    };
    assert_eq!(ran(helper), (true, format!("{MADE_UP}\n"), String::new()));
    // A key typed where a name goes isn't said back.
    let (ok, out, err) = ran(&format!("{helper}{MADE_UP}_X"));
    assert!(
        !ok && !out.contains(MADE_UP) && !err.contains(MADE_UP),
        "{out}{err}"
    );

    // Another agent finds it in the variable it reads, and nothing but its name is on a command line.
    let run = format!(
        "{}; true",
        helper.replace("read-key claude", "with-key claude MY_KEY -- /usr/bin/env")
    );
    let (_, out, _) = ran(&run);
    assert!(out.contains(&format!("MY_KEY={MADE_UP}")), "{out}");

    // Something recorded, and every part given the time to write what it writes.
    assert!(rally(&set.0, "team-1", &["records"]).0);
    set.0.restart("service").unwrap();
    set.0.restart("viewer").unwrap();
    let mut looked = 0;
    for process in pids(&root).as_object().unwrap().values() {
        let pid = &process["pid"];
        for file in ["cmdline", "environ"] {
            let bytes = std::fs::read(format!("/proc/{pid}/{file}")).unwrap_or_default();
            looked += usize::from(!bytes.is_empty());
            assert!(
                !String::from_utf8_lossy(&bytes).contains(MADE_UP),
                "{pid} {file}"
            );
        }
    }
    if cfg!(target_os = "linux") {
        assert!(looked > NAMES.len(), "it read the processes: {looked}");
    }
    set.0.stop().unwrap();
    assert_eq!(holding(&root, MADE_UP), [root.join("keys/claude")]);

    assert!(rally::key::remove(&home, "claude").unwrap());
    let (ok, out, err) = ran(helper);
    assert!(!ok && out.is_empty() && err.contains("rally key"), "{err}");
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

/// RAL-294, with the real Marshal and the clock put forward: an idle Watchman hears that its check is due, and
/// gets no second one until it has read the first.
#[test]
fn the_watchman_hears_when_its_check_is_due() {
    if no_real_marshal() {
        return;
    }
    let scratch = Scratch::new();
    let root = scratch.root("one");
    let home = Home::at(&root);
    let set = Stop(scratch.set("one"));
    set.0.start().unwrap();
    let look = |minutes: i64| {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        rally::checks::look(&home, now + minutes * 60_000).unwrap()
    };
    // Its session takes a moment to join.
    let sent_after = |minutes: i64, before: Option<&rally::checks::Last>| {
        for _ in 0..30 {
            let kept = look(minutes);
            if kept.last.get("watchman") != before {
                return kept.last["watchman"].clone();
            }
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
        panic!("nothing was sent: {:?}", look(minutes));
    };
    let id = "e2e00294-0000-4000-8000-000000000294";
    let watchman = Listening::start(&scratch, &set.0, &root, "watchman", id);
    assert!(look(60).last.is_empty(), "no rally is open");
    let open = [
        "open-rally",
        "--name=one",
        "--project=DEMO",
        "--team=team-1",
    ];
    let (ok, why) = rally(&set.0, "watchman", &open);
    assert!(ok, "{why}");
    assert!(look(5).last.is_empty(), "it isn't due yet");
    let first = sent_after(11, None);
    assert_eq!(
        look(60).last["watchman"],
        first,
        "the first is still unread"
    );
    let heard = watchman.read(first.message.as_deref());
    assert_eq!(heard.matches("Your check is due").count(), 1, "{heard}");
    let again = Listening::start(&scratch, &set.0, &root, "watchman", id);
    let second = sent_after(60, Some(&first));
    assert_ne!(second.message, first.message);
    assert!(again.heard().contains("Your check is due"));
}

/// The kernel stopping a program is the one shortage a test can stage without causing it: what's kept says one fewer
/// than the kernel's own count.
#[test]
fn the_lamplighter_hears_that_memory_ran_short() {
    if no_real_marshal() || !cfg!(target_os = "linux") {
        return;
    }
    let scratch = Scratch::new();
    let root = scratch.root("one");
    let home = Home::at(&root);
    let set = Stop(scratch.set("one"));
    set.0.start().unwrap();
    let id = "e2e00328-0000-4000-8000-000000000328";
    let lamplighter = Listening::start(&scratch, &set.0, &root, "lamplighter", id);
    let open = [
        "open-rally",
        "--name=one",
        "--project=DEMO",
        "--team=team-1",
    ];
    let (ok, why) = rally(&set.0, "watchman", &open);
    assert!(ok, "{why}");
    let look = || {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap();
        rally::checks::look(&home, now.as_millis() as i64).unwrap()
    };
    look();
    let file = root.join("parts/checks.json");
    let mut kept: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    let count = kept["room"]["killed"]["count"].as_u64().unwrap();
    if count == 0 {
        return; // None since this computer started, so there's no fewer to say.
    }
    kept["room"]["killed"]["count"] = (count - 1).into();
    std::fs::write(&file, kept.to_string()).unwrap();
    // Its session takes a moment to join, and until then it's told at a later look.
    let told = (0..30).any(|_| {
        let kept = serde_json::to_value(look()).unwrap();
        let told = !kept["room"]["killed"]["told_ms"].is_null();
        if !told {
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
        told
    });
    assert!(told, "{:?}", look());
    look();
    let heard = lamplighter.heard();
    let news = "for lack of memory in the last";
    assert_eq!(heard.matches(news).count(), 1, "{heard}");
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

/// What `rally view` was given can't stop Rally from starting (RAL-309).
#[test]
fn settings_the_viewer_cant_start_with_are_set_aside_and_good_ones_kept() {
    let mut scratch = Scratch::new();
    // This `rally`, whose viewer fails while the file `broken` is there, whatever it's given.
    let broken = scratch.root("broken");
    let program = scratch.root("bin").join("rally");
    std::fs::create_dir_all(program.parent().unwrap()).unwrap();
    let script = format!(
        "#!/bin/sh\ncase \" $* \" in *' web '*) [ ! -e '{}' ] || {{ echo 'rally: broken' >&2; exit 1; }} ;; esac\nexec '{}' \"$@\"\n",
        broken.display(),
        env!("CARGO_BIN_EXE_rally")
    );
    std::fs::write(&program, script).unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    scratch.programs.rally = program;
    let root = scratch.root("one");
    let pairings = root.join("parts/pairing");
    let set = Stop(scratch.set("one"));
    set.0.start().unwrap();

    let kept = |name: &str| {
        let text = std::fs::read(pairings.join(name)).unwrap();
        serde_json::from_slice::<serde_json::Value>(&text).unwrap()
    };
    let asides = || {
        std::fs::read_dir(&pairings)
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().contains("set-aside"))
            .count()
    };
    // `rally restart viewer`, as the person types it.
    let restart = || {
        let out = Command::new(env!("CARGO_BIN_EXE_rally"))
            .args(["restart", "viewer"])
            .env("RALLY_HOME", &root)
            .env_remove("RALLY_AGENT")
            .env("RALLY_POSTGRES_BIN", &scratch.programs.postgres)
            .env(
                "RALLY_MARSHAL_BIN",
                scratch.programs.marshal_daemon.parent().unwrap(),
            )
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stderr).into_owned();
        (out.status.success(), text)
    };
    let folder = scratch.dir.path().display().to_string();
    let missing = scratch.root("none.json").display().to_string();

    // Given on the command line, then as found in a Rally that was already stuck.
    for (n, flag, value, field, reason) in [
        (
            1,
            "--summaries",
            format!("APP={folder}"),
            "summaries",
            "APP, which isn't a listed project",
        ),
        (2, "--projects", missing, "projects", "No such file"),
    ] {
        let (ok, said) = rally(&set.0, "watchman", &["view", "--no-open", flag, &value]);
        assert!(!ok && said.contains(reason), "{said}");
        // Not remembered, and the dashboard is back without it (RAL-306).
        assert!(all_ok(&set.0), "{:?}", set.0.health());
        let mut stuck = kept("view-settings.json");
        assert!(!stuck.to_string().contains(&value), "{stuck}");
        set.0.stop().unwrap();
        // As 0.1.0 before RAL-309 left it, which stopped every later start.
        stuck[field] = match field {
            "summaries" => vec![value.clone()].into(),
            _ => value.clone().into(),
        };
        std::fs::write(pairings.join("view-settings.json"), stuck.to_string()).unwrap();
        set.0.start().unwrap();
        assert!(all_ok(&set.0), "{:?}", set.0.health());
        assert_eq!(asides(), n);
        let aside = format!("view-settings.set-aside-{n}.json");
        assert!(kept(&aside)[field].to_string().contains(&value));
        let now = kept("view-settings.json");
        assert!(!now.to_string().contains(&value), "{now}");

        // It says what it did, once.
        std::fs::copy(pairings.join(&aside), pairings.join("view-settings.json")).unwrap();
        std::fs::remove_file(pairings.join(&aside)).unwrap();
        let (ok, said) = restart();
        assert!(ok, "{said}");
        let line = said.lines().find(|l| l.contains("set-aside")).unwrap();
        assert!(line.contains(&aside) && line.contains(reason), "{said}");
        assert!(!restart().1.contains("set-aside"));
    }

    // Good ones stay, also when its port is taken, and when it can't start for another reason.
    let mut good = kept("view-settings.json");
    good["watchman_summaries"] = folder.clone().into();
    std::fs::write(pairings.join("view-settings.json"), good.to_string()).unwrap();
    set.0.restart("viewer").unwrap();
    set.0.stop().unwrap();
    let taken = std::net::TcpListener::bind(ports(&root)["viewer"].as_str().unwrap()).unwrap();
    set.0.start().unwrap();
    drop(taken);
    assert_eq!(kept("view-settings.json")["watchman_summaries"], folder);
    set.0.stop().unwrap();
    std::fs::write(&broken, "").unwrap();
    let why = set.0.start().unwrap_err();
    assert!(why.contains("rally: broken"), "{why}");
    assert_eq!(kept("view-settings.json")["watchman_summaries"], folder);
    std::fs::remove_file(&broken).unwrap();
    set.0.start().unwrap();
    assert_eq!(kept("view-settings.json")["watchman_summaries"], folder);
    assert_eq!(asides(), 2);
}

/// RAL-303: after a long stop, the digest is never shown as failing while it starts, and one that ends is.
#[test]
fn a_digest_started_after_a_long_stop_isnt_shown_as_stopped() {
    let scratch = Scratch::new();
    let root = scratch.root("one");
    let set = Stop(scratch.set("one"));
    let digest = || {
        let parts = set.0.health();
        parts
            .into_iter()
            .find(|part| part.name == "digest")
            .unwrap()
    };
    let looks = root.join("parts/pairing/digest.json");
    set.0.start().unwrap();
    let until = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while !std::fs::read_to_string(&looks).is_ok_and(|text| text.contains("last_pass_ms")) {
        assert!(std::time::Instant::now() < until, "it never looked");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    set.0.stop().unwrap();
    let mut kept: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&looks).unwrap()).unwrap();
    let last = kept["watchman"]["last_pass_ms"].as_i64().unwrap();
    kept["watchman"]["last_pass_ms"] = (last - 3_600_000).into();
    std::fs::write(&looks, kept.to_string()).unwrap();

    let mut red = Vec::new();
    std::thread::scope(|s| {
        let start = s.spawn(|| scratch.set("one").start().unwrap());
        while !start.is_finished() {
            let part = digest();
            // Until it's launched, it isn't running.
            if !part.ok && part.detail != "not running" {
                red.push(part.detail);
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    });
    assert!(red.is_empty(), "{red:?}");
    assert!(digest().ok, "{:?}", digest());

    let pid = pids(&root)["digest"]["pid"].to_string();
    let killed = Command::new("kill").args(["-KILL", &pid]).status();
    assert!(killed.unwrap().success());
    let until = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while digest().ok {
        assert!(
            std::time::Instant::now() < until,
            "it's gone, and shown as well"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert_eq!(digest().detail, "not running");
}
