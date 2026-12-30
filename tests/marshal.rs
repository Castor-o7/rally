//! RAL-199 against a real Marshal daemon: Rally reads the roster as a Myko client of the daemon.
//!
//! Ignored by default, since it needs upstream Marshal's `marshal-daemon` and `marshal-shim`
//! (0.60.2). It starts its own ephemeral daemon on free loopback ports, never the live one. Run it
//! with `cargo test --test marshal -- --ignored --nocapture`; `RALLY_TEST_MARSHAL_DAEMON` and
//! `RALLY_TEST_MARSHAL_SHIM` name the binaries when they aren't on `PATH`.
//!
//! The TLS test (RAL-252) needs a daemon and shim with `--tls` and pairing (MAR-23, MAR-24), and a
//! scratch Postgres for its digest pass. In a network namespace, run it as your own uid, since
//! `initdb` refuses root, with the ids read before entering it: `u=$(id -u) g=$(id -g); unshare -rn
//! sh -c "ip link set lo up; exec unshare -U --map-user=$u --map-group=$g cargo test --test marshal
//! -- --ignored"`.

use std::io::Write as _;
use std::net::TcpListener;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

struct Killed(Child);

impl Drop for Killed {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .expect("a free port")
        .local_addr()
        .expect("its address")
        .port()
}

fn binary(env: &str, name: &str) -> String {
    std::env::var(env).unwrap_or_else(|_| name.to_owned())
}

/// An ephemeral daemon (no Postgres, so it keeps nothing), and its WebSocket address.
fn daemon() -> (Killed, String) {
    let (ws, hook) = (free_port(), free_port());
    let child = Command::new(binary("RALLY_TEST_MARSHAL_DAEMON", "marshal-daemon"))
        .env("MARSHAL_BIND", format!("127.0.0.1:{ws}"))
        .env("MARSHAL_HOOK_BIND", format!("127.0.0.1:{hook}"))
        .env_remove("MYKO_POSTGRES_URL")
        .env_remove("MARSHAL_AUTH_POSTGRES_URL")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("marshal-daemon runs: set RALLY_TEST_MARSHAL_DAEMON");
    let until = Instant::now() + Duration::from_secs(20);
    while std::net::TcpStream::connect(("127.0.0.1", ws)).is_err() {
        assert!(
            Instant::now() < until,
            "the daemon didn't listen on {ws} within 20s"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    (Killed(child), format!("ws://127.0.0.1:{ws}"))
}

/// The session id the throwaway shim is given, so the test never borrows the identity of whoever
/// runs it (a Claude Code session's own `CLAUDE_CODE_SESSION_ID`, which the shim reads first).
const TEST_SESSION_ID: &str = "e2e00199-0000-4000-8000-000000000199";

/// A real shim connected to `address`, as a session would run it, with an empty config directory
/// so no address file on this machine overrides the throwaway daemon's. Nothing of the runner's
/// own session reaches it: every inherited `CLAUDE*`, `MARSHAL_*` and `MYKO_*` variable is removed,
/// and it's given [`TEST_SESSION_ID`].
fn shim(address: &str, config: &std::path::Path, cwd: &std::path::Path) -> Killed {
    let mut command = Command::new(binary("RALLY_TEST_MARSHAL_SHIM", "marshal-shim"));
    for (name, _) in std::env::vars_os() {
        let name = name.to_string_lossy();
        if name.starts_with("CLAUDE") || name.starts_with("MARSHAL_") || name.starts_with("MYKO_") {
            command.env_remove(name.as_ref());
        }
    }
    let mut child = command
        .env("CLAUDE_CODE_SESSION_ID", TEST_SESSION_ID)
        .env("MARSHAL_DAEMON_ADDRESS", address)
        .env("XDG_CONFIG_HOME", config)
        .env("HOME", config)
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("marshal-shim runs: set RALLY_TEST_MARSHAL_SHIM");
    // The MCP handshake a harness sends first, so the shim serves as it would for a session.
    let stdin = child.stdin.as_mut().expect("its stdin");
    let hello = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
        "protocolVersion": "2025-06-18", "capabilities": {},
        "clientInfo": {"name": "rally-e2e", "version": "0"}}});
    writeln!(stdin, "{hello}").expect("the handshake is written");
    Killed(child)
}

fn sessions(roster: &Value) -> Vec<Value> {
    roster["sessions"].as_array().cloned().unwrap_or_default()
}

#[test]
#[ignore = "needs upstream Marshal 0.60.2's marshal-daemon and marshal-shim"]
fn rally_reads_a_real_daemon_s_roster_and_puts_no_row_on_it() {
    let (_daemon, address) = daemon();
    let limit = Duration::from_secs(10);

    // An empty daemon gives an empty roster, not an error: Rally's own read adds no row.
    let empty = rally::marshal::roster_at(&address, limit).expect("a roster from the daemon");
    println!("empty roster: {empty}");
    assert_eq!(
        sessions(&empty).len(),
        0,
        "Rally's reading client put a row on the roster"
    );

    let config = tempfile::tempdir().expect("a config dir");
    let cwd = tempfile::tempdir().expect("a session dir");
    let _shim = shim(&address, config.path(), cwd.path());
    let until = Instant::now() + Duration::from_secs(20);
    let roster = loop {
        let roster = rally::marshal::roster_at(&address, limit).expect("a roster from the daemon");
        if !sessions(&roster).is_empty() {
            break roster;
        }
        assert!(
            Instant::now() < until,
            "the shim's session never reached the roster"
        );
        std::thread::sleep(Duration::from_millis(200));
    };
    println!("roster with one shim: {roster:#}");
    let rows = sessions(&roster);
    assert_eq!(rows.len(), 1, "one shim, one row, and none for Rally");
    let row = &rows[0];
    assert_eq!(
        row["session_id"], TEST_SESSION_ID,
        "the shim took the runner's identity"
    );
    assert!(
        row["nickname"]
            .as_str()
            .is_some_and(|name| name.contains('-'))
    );
    assert_eq!(
        row["declared"]["cwd"],
        cwd.path().to_string_lossy().as_ref()
    );
    assert_eq!(row["recorded"]["bound_to_connection"], true);

    // The viewer's reading of it: available, with the session under its labels.
    let shaped = rally::web::shape_roster(&roster, 1);
    println!("as the viewer shapes it: {shaped:#}");
    assert_eq!(shaped["available"], true);
    assert_eq!(shaped["sessions"][0]["nickname"], row["nickname"]);
    assert_eq!(shaped["sessions"][0]["machine_label"], "declared");
    assert_eq!(shaped["sessions"][0]["connection"]["label"], "recorded");
}

#[test]
#[ignore = "needs upstream Marshal 0.60.2's marshal-daemon and marshal-shim"]
fn rally_roster_prints_a_real_daemon_s_roster_in_marshal_roster_s_shape() {
    // RAL-207: what `rally roster` prints, against the throwaway daemon.
    let (_daemon, address) = daemon();
    let config = tempfile::tempdir().expect("a config dir");
    let cwd = tempfile::tempdir().expect("a session dir");
    let _shim = shim(&address, config.path(), cwd.path());
    let until = Instant::now() + Duration::from_secs(20);
    let printed = loop {
        let out = Command::new(env!("CARGO_BIN_EXE_rally"))
            .arg("roster")
            .env("RALLY_MARSHAL_ADDRESS", &address)
            .env_remove("RALLY_ROSTER_FROM")
            .output()
            .expect("rally runs");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let printed: Value = serde_json::from_slice(&out.stdout).expect("JSON");
        if !sessions(&printed).is_empty() {
            break printed;
        }
        assert!(
            Instant::now() < until,
            "the shim's session never reached `rally roster`"
        );
        std::thread::sleep(Duration::from_millis(200));
    };
    println!("rally roster: {printed:#}");
    assert!(printed["read_at"].as_i64().is_some_and(|at| at > 0));
    assert_eq!(printed["read_with"], json!(["marshal"]));
    let rows = sessions(&printed);
    assert_eq!(rows.len(), 1, "one shim, one row, and none for Rally");
    assert_eq!(rows[0]["session_id"], TEST_SESSION_ID);
    assert_eq!(rows[0]["recorded"]["bound_to_connection"], true);
}

#[test]
#[ignore = "part of the RAL-199 e2e run against Marshal"]
fn an_unreachable_daemon_is_said_at_once_and_a_silent_one_within_the_limit() {
    // The system never hands a port this low out, as it may one just freed (RAL-319).
    let started = Instant::now();
    let error = rally::marshal::roster_at("ws://127.0.0.1:1", Duration::from_secs(2)).unwrap_err();
    println!("unreachable: {error} after {:?}", started.elapsed());
    assert!(error.contains("couldn't be reached"), "{error}");
    assert!(started.elapsed() < Duration::from_secs(1));

    // Something that takes the connection but never speaks Myko.
    let silent = TcpListener::bind("127.0.0.1:0").expect("a listener");
    let address = format!("ws://{}", silent.local_addr().expect("its address"));
    let started = Instant::now();
    let error = rally::marshal::roster_at(&address, Duration::from_secs(2)).unwrap_err();
    println!("silent: {error} after {:?}", started.elapsed());
    assert!(error.contains("within 2s"), "{error}");
    assert!(started.elapsed() < Duration::from_secs(4));
}

/// Every message the daemon at `address` holds, read as a Myko client, or why not.
fn messages(address: &str) -> Result<Vec<std::sync::Arc<marshal_entities::Message>>, String> {
    use myko::prelude::Gettable as _;
    marshal_entities::link();
    let client = myko::client::MykoClient::new_with_auto_reconnect(false);
    let watch = client
        .watch_query_state::<marshal_entities::GetAllMessages>(marshal_entities::GetAllMessages {});
    client.set_address(Some(address.to_owned()));
    let until = Instant::now() + Duration::from_secs(10);
    let result = loop {
        if let Some(error) = watch.error().get() {
            break Err(error);
        }
        if watch.ready().get() {
            break Ok(watch.items().get());
        }
        if Instant::now() >= until {
            break Err("no answer".into());
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    client.close();
    result
}

#[test]
#[ignore = "needs upstream Marshal 0.60.2's marshal-daemon and marshal-shim"]
fn rally_sends_as_its_own_service_session_and_leaves_no_row() {
    let (_daemon, address) = daemon();
    let limit = Duration::from_secs(10);
    let config = tempfile::tempdir().expect("a config dir");
    let cwd = tempfile::tempdir().expect("a session dir");
    let _shim = shim(&address, config.path(), cwd.path());
    let until = Instant::now() + Duration::from_secs(20);
    let watchman = loop {
        let roster = rally::marshal::roster_at(&address, limit).expect("a roster");
        if let Some(row) = sessions(&roster).into_iter().next() {
            break row;
        }
        assert!(
            Instant::now() < until,
            "the shim's session never reached the roster"
        );
        std::thread::sleep(Duration::from_millis(200));
    };
    let nickname = watchman["nickname"]
        .as_str()
        .expect("a nickname")
        .to_owned();
    let id = watchman["session_id"].as_str().expect("an id").to_owned();
    assert_eq!(id, TEST_SESSION_ID, "the shim took the runner's identity");

    // To someone who isn't there: nothing is sent, and another source may be tried.
    let absent = rally::marshal::send_at(
        &address,
        "rally-digest@test",
        "/state",
        "no-such-team",
        "x",
        limit,
    );
    println!("to an absent team: {absent:?}");
    assert!(matches!(absent, rally::marshal::Sent::NotHere(ref why) if why.contains("isn't on")));

    let body = "<rally_digest>RAL-199 e2e: from Rally's digest</rally_digest>";
    let sent = rally::marshal::send_at(
        &address,
        "rally-digest@test",
        "/state",
        &nickname,
        body,
        limit,
    );
    println!("to {nickname}: {sent:?}");
    let rally::marshal::Sent::Delivered {
        to_session_id,
        message_id,
    } = sent
    else {
        panic!("not delivered: {sent:?}");
    };
    assert_eq!(to_session_id, id);

    // By the session's id, as `rally wake` sends to a team's one session (RAL-199 part 3): the
    // same session, so a team found by its Marshal project name is still reached.
    let by_id = rally::marshal::send_at(
        &address,
        "rally-wake@test",
        "/state",
        &id,
        "<rally_wake>e2e</rally_wake>",
        limit,
    );
    println!("by id {id}: {by_id:?}");
    assert!(
        matches!(by_id, rally::marshal::Sent::Delivered { ref to_session_id, .. } if *to_session_id == id),
        "{by_id:?}"
    );

    // The daemon holds it, from Rally's own session, never the recipient's or an agent's.
    match messages(&address) {
        Ok(all) => {
            let held = all
                .iter()
                .find(|m| m.id.0.as_ref() == message_id)
                .expect("the daemon holds the message");
            println!(
                "held: from {} to {:?}: {}",
                held.from_session_id.0, held.to_session_id, held.body
            );
            assert_eq!(held.from_session_id.0.as_ref(), "rally-digest@test");
            assert_eq!(held.body, body);
        }
        Err(why) => println!(
            "the daemon wouldn't list messages to a reader ({why}); delivery rests on its answer"
        ),
    }

    // Rally's session is gone again: only the shim's row, and no service row left behind.
    let after = rally::marshal::roster_at(&address, limit).expect("a roster");
    println!("roster after: {after}");
    assert_eq!(sessions(&after).len(), 1);
    assert_eq!(
        after["service_sessions"], 0,
        "Rally's service session was left behind"
    );
}

/// The members the daemon at `address` holds for `room`, by session id, read as a Myko client.
fn room_members(address: &str, room: &str) -> Vec<String> {
    use myko::prelude::Gettable as _;
    marshal_entities::link();
    let client = myko::client::MykoClient::new_with_auto_reconnect(false);
    let watch = client.watch_query_state::<marshal_entities::GetAllRoomMembers>(
        marshal_entities::GetAllRoomMembers {},
    );
    client.set_address(Some(address.to_owned()));
    let until = Instant::now() + Duration::from_secs(10);
    let members = loop {
        if watch.ready().get() {
            break watch.items().get();
        }
        assert!(Instant::now() < until, "no room members from the daemon");
        std::thread::sleep(Duration::from_millis(20));
    };
    client.close();
    let mut ids: Vec<String> = members
        .iter()
        .filter(|m| m.room_id.0.as_ref() == room)
        .map(|m| m.session_id.0.to_string())
        .collect();
    ids.sort();
    ids
}

/// RAL-233 against MAR-110: Rally's keeper puts a rally's live team in `rally:<seq>` and nobody
/// else, a second pass changes nothing, a broadcast reaches the team, and the close removes the
/// room. Rally's own session is gone after each, and the daemon refuses a room that isn't a
/// rally's. (Waking the member is MAR-108's, tested once both are on Marshal's main.)
#[test]
#[ignore = "needs Marshal's marshal-daemon and marshal-shim with MAR-110"]
fn the_rally_s_room_holds_its_live_team_and_is_closed_at_close() {
    use rally::rally_room::{Keeper, Rooms as _};
    let (_daemon, address) = daemon();
    let limit = Duration::from_secs(10);
    let config = tempfile::tempdir().expect("a config dir");
    let cwd = tempfile::tempdir().expect("a session dir");
    let _shim = shim(&address, config.path(), cwd.path());
    let until = Instant::now() + Duration::from_secs(20);
    let team = loop {
        let roster = rally::marshal::roster_at(&address, limit).expect("a roster");
        if let Some(row) = sessions(&roster).into_iter().next() {
            break row;
        }
        assert!(
            Instant::now() < until,
            "the shim's session never reached the roster"
        );
        std::thread::sleep(Duration::from_millis(200));
    };
    let nickname = team["nickname"].as_str().expect("a nickname").to_owned();
    let id = team["session_id"].as_str().expect("an id").to_owned();
    assert_eq!(id, TEST_SESSION_ID, "the shim took the runner's identity");
    let rooms = rally::marshal::DaemonRooms {
        address: address.clone(),
        id: "rally-rooms@test".into(),
        cwd: "/state".into(),
        limit,
    };
    let no_service_row = || {
        let roster = rally::marshal::roster_at(&address, limit).expect("a roster");
        assert_eq!(
            roster["service_sessions"], 0,
            "Rally's session was left behind: {roster}"
        );
    };

    let mut keeper = Keeper::default();
    let open = json!({"seq": 40, "name": "e2e", "teams": [nickname, "absent-team"]});
    let said = keeper.pass(&rooms, Some(&open), None, 0);
    println!("open: {said}");
    assert!(said.get("error").is_none(), "{said}");
    assert_eq!(said["did"][0]["set"], "rally:40", "{said}");
    assert_eq!(said["did"][0]["answer"]["created"], true, "{said}");
    assert_eq!(said["did"][0]["answer"]["added"], json!([id]), "{said}");
    assert!(
        said["wanted"]["left_out"]["absent-team"].is_string(),
        "{said}"
    );
    assert_eq!(
        room_members(&address, "rally:40"),
        std::slice::from_ref(&id)
    );
    no_service_row();

    // Set again as is: the daemon changes nothing.
    let same = rooms
        .set_members("rally:40", "rally e2e", &[id.clone()].into())
        .expect("set again");
    println!("again: {same}");
    assert_eq!(same["created"], false);
    assert_eq!(same["added"], json!([]));
    assert_eq!(same["removed"], json!([]));

    let sent = rooms
        .broadcast("rally:40", "<rally_broadcast>RAL-233 e2e</rally_broadcast>")
        .expect("a broadcast");
    println!("broadcast: {sent}");
    assert_eq!(sent["recipients"], 1, "{sent}");
    no_service_row();

    let closed = keeper.pass(&rooms, None, Some(40), 1000);
    println!("close: {closed}");
    assert_eq!(closed["did"][0]["closed"], "rally:40", "{closed}");
    assert_eq!(closed["did"][0]["was_there"], true, "{closed}");
    assert!(room_members(&address, "rally:40").is_empty());
    assert_eq!(
        rooms.close("rally:40"),
        Ok(false),
        "a second close finds nothing"
    );
    no_service_row();

    // Neither side lets Rally touch another room: Rally refuses before calling, and the daemon
    // refuses when Rally's check is skipped.
    let refused = rooms.set_members("design", "design", &[id.clone()].into());
    println!("not a rally room, by Rally: {refused:?}");
    assert!(
        matches!(refused, Err(ref why) if why.contains("only touches its own rooms")),
        "{refused:?}"
    );
    for room in ["design", "everyone", "RALLY-40"] {
        let refused = rooms.set_members_unchecked(room, room, &[id.clone()].into());
        println!("not a rally room, by the daemon: {refused:?}");
        assert!(
            matches!(refused, Err(ref why) if why.contains("isn't a Rally room")),
            "{refused:?}"
        );
    }
    assert!(room_members(&address, "design").is_empty());
    no_service_row();
}

/// [`daemon`], with its hook port too, for a test that sends hooks as a harness would.
fn daemon_with_hooks() -> (Killed, String, u16) {
    let (ws, hook) = (free_port(), free_port());
    let child = Command::new(binary("RALLY_TEST_MARSHAL_DAEMON", "marshal-daemon"))
        .env("MARSHAL_BIND", format!("127.0.0.1:{ws}"))
        .env("MARSHAL_HOOK_BIND", format!("127.0.0.1:{hook}"))
        .env_remove("MYKO_POSTGRES_URL")
        .env_remove("MARSHAL_AUTH_POSTGRES_URL")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("marshal-daemon runs: set RALLY_TEST_MARSHAL_DAEMON");
    let until = Instant::now() + Duration::from_secs(20);
    for port in [ws, hook] {
        while std::net::TcpStream::connect(("127.0.0.1", port)).is_err() {
            assert!(
                Instant::now() < until,
                "the daemon didn't listen on {port} within 20s"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    (Killed(child), format!("ws://127.0.0.1:{ws}"), hook)
}

/// POSTs `body` to the daemon's hook `path`, as a harness's hook does, and gives the status line.
fn hook(port: u16, path: &str, body: &Value) -> String {
    use std::io::Read as _;
    let body = body.to_string();
    let mut stream = std::net::TcpStream::connect(("127.0.0.1", port)).expect("the hook port");
    write!(
        stream,
        "POST {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .expect("the hook is sent");
    let mut answer = String::new();
    let _ = stream.read_to_string(&mut answer);
    answer.lines().next().unwrap_or("").to_owned()
}

/// RAL-258, against a daemon built from Marshal's MAR-165 (`RALLY_TEST_MARSHAL_DAEMON`): a session
/// whose turn ended on its usage limit (`/hook/stop-failure`, `error: rate_limit`) reads `wake:
/// limited` with its reset on Rally's roster, beside a session that isn't. A team of it alone is
/// `limited` to `rally wake` and `usage_limited` in the stall table; a team of both is woken
/// through the other. A message to it is still delivered, held by Marshal; its next prompt clears
/// the limit. Run it in a netns, as the TLS test's header says, since a hook binds a port.
#[test]
#[ignore = "needs Marshal's marshal-daemon with MAR-165"]
fn a_session_at_its_usage_limit_reads_limited_through_rally() {
    let (_daemon, address, hooks) = daemon_with_hooks();
    let limit = Duration::from_secs(10);
    let (lim, fresh) = (
        "e2e00258-0000-4000-8000-00000000a258",
        "e2e00258-0000-4000-8000-00000000b258",
    );
    let cwd = tempfile::tempdir().expect("a session dir");
    let cwd = cwd.path().to_string_lossy().into_owned();
    for sid in [lim, fresh] {
        let status = hook(
            hooks,
            "/hook/session-start",
            &json!({"session_id": sid, "cwd": cwd, "hook_event_name": "SessionStart"}),
        );
        assert!(status.contains(" 200"), "session-start: {status}");
    }
    let resets = rally::digest_loop::now_ms() + 125 * 60_000;
    let status = hook(
        hooks,
        "/hook/stop-failure",
        &json!({"session_id": lim, "error": "rate_limit", "until": resets,
                "hook_event_name": "StopFailure"}),
    );
    assert!(status.contains(" 200"), "stop-failure: {status}");

    let roster = rally::marshal::roster_at(&address, limit).expect("a roster from the daemon");
    println!("roster: {roster:#}");
    let row = |sid: &str| {
        sessions(&roster)
            .into_iter()
            .find(|r| r["session_id"] == sid)
            .unwrap_or_else(|| panic!("{sid} on the roster"))
    };
    assert_eq!(row(lim)["wake"], "limited");
    assert_eq!(row(lim)["recorded"]["usage_limited"]["until"], resets);
    assert!(
        row(lim)["recorded"]["usage_limited"]["since"]
            .as_i64()
            .is_some()
    );
    assert_ne!(row(fresh)["wake"], "limited");
    assert_eq!(row(fresh)["recorded"]["usage_limited"], Value::Null);
    let shaped = rally::web::shape_roster(&roster, 1);
    let viewed = shaped["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["session_id"] == lim)
        .unwrap()
        .clone();
    assert_eq!(viewed["wake_label"], "recorded");
    assert_eq!(viewed["connection"]["usage_limited"]["until"], resets);

    let nick = |sid: &str| row(sid)["nickname"].as_str().unwrap().to_owned();
    let team = |names: Vec<String>| rally::wake::Team {
        name: "rally".into(),
        sessions: rally::wake::sessions_of(&roster, &names),
        status: None,
        pick: json!({"next": {"story": "RAL-1"}}),
        claims: Vec::new(),
        last_woken_ms: None,
        answered: false,
    };
    let times = rally::wake::Times {
        quiet_after_ms: None,
        interval_ms: Some(60_000),
    };
    let alone = team(vec![nick(lim)]);
    let decided = rally::wake::decide(&alone, times, rally::digest_loop::now_ms());
    println!("alone: {decided:?}");
    assert_eq!(decided, rally::wake::Decision::Limited(Some(resets)));
    let facts = rally::stall::Facts {
        name: "rally".into(),
        sessions: alone.sessions.clone(),
        claims: vec![("RAL-1".into(), rally::digest_loop::now_ms())],
        ..Default::default()
    };
    let flagged = rally::stall::flags(&facts, None, rally::digest_loop::now_ms());
    println!("stalls: {flagged:#?}");
    let rows: Vec<&str> = flagged.iter().filter_map(|f| f["row"].as_str()).collect();
    assert_eq!(rows, ["usage_limited"]);
    let both = team(vec![nick(lim), nick(fresh)]);
    assert_eq!(rally::wake::wake_target(&both), fresh);

    // Still the session its name means: delivered, and Marshal holds it until it runs.
    let sent = rally::marshal::send_at(
        &address,
        "rally-e2e258",
        &cwd,
        &nick(lim),
        "RAL-258's e2e",
        limit,
    );
    println!("sent: {sent:?}");
    assert!(
        matches!(&sent, rally::marshal::Sent::Delivered { to_session_id, .. } if to_session_id == lim),
        "{sent:?}"
    );

    // Its next prompt means it runs again: no longer limited.
    let status = hook(
        hooks,
        "/hook/prompt-submit",
        &json!({"session_id": lim, "cwd": cwd, "prompt": "go on",
                "hook_event_name": "UserPromptSubmit"}),
    );
    assert!(status.contains(" 200"), "prompt-submit: {status}");
    let roster = rally::marshal::roster_at(&address, limit).expect("a roster from the daemon");
    let again = sessions(&roster)
        .into_iter()
        .find(|r| r["session_id"] == lim)
        .unwrap();
    assert_ne!(again["wake"], "limited");
    assert_eq!(again["recorded"]["usage_limited"], Value::Null);
}

/// RAL-252: a `marshal-daemon --tls` on free loopback ports, its state and config in `dir`, and
/// its `wss://` address. Its config directory gets the host's `local-token` from the daemon, and
/// here the `tls-pin` and `daemon-address` a session on its host has.
fn tls_daemon(dir: &std::path::Path) -> (Killed, String, String) {
    let (ws, hook) = (free_port(), free_port());
    let state = dir.join("state");
    let mut command = Command::new(binary("RALLY_TEST_MARSHAL_DAEMON", "marshal-daemon"));
    for (name, _) in std::env::vars_os() {
        let name = name.to_string_lossy();
        if name.starts_with("MARSHAL_") || name.starts_with("MYKO_") {
            command.env_remove(name.as_ref());
        }
    }
    let child = command
        .arg("--tls")
        .env("MARSHAL_BIND", format!("127.0.0.1:{ws}"))
        .env("MARSHAL_HOOK_BIND", format!("127.0.0.1:{hook}"))
        .env("MARSHAL_STATE_DIR", &state)
        .env("HOME", dir)
        .env("XDG_CONFIG_HOME", dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("marshal-daemon runs: set RALLY_TEST_MARSHAL_DAEMON");
    let daemon = Killed(child);
    let until = Instant::now() + Duration::from_secs(20);
    while std::net::TcpStream::connect(("127.0.0.1", ws)).is_err()
        || !state.join("tls/fingerprint").exists()
    {
        assert!(
            Instant::now() < until,
            "the --tls daemon didn't listen on {ws} within 20s"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    let pin = std::fs::read_to_string(state.join("tls/fingerprint")).expect("the fingerprint");
    let address = format!("wss://127.0.0.1:{ws}");
    std::fs::write(dir.join("marshal/tls-pin"), &pin).expect("the pin is written");
    std::fs::write(dir.join("marshal/daemon-address"), format!("{address}\n"))
        .expect("the address");
    assert!(
        dir.join("marshal/local-token").exists(),
        "the daemon wrote no local-token"
    );
    (daemon, address, pin.trim().to_owned())
}

/// `rally` with `args`, as a process on the TLS daemon's host: its config directory is `config`,
/// and nothing of the runner's own Marshal setup reaches it.
fn rally_on(config: &std::path::Path, address: &str, args: &[&str]) -> std::process::Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_rally"));
    for (name, _) in std::env::vars_os() {
        let name = name.to_string_lossy();
        if name.starts_with("MARSHAL_") || name.starts_with("MYKO_") || name.starts_with("RALLY_") {
            command.env_remove(name.as_ref());
        }
    }
    command
        .args(args)
        .env("RALLY_MARSHAL_ADDRESS", address)
        .env("RALLY_ROSTER_FROM", "marshal")
        .env("HOME", config)
        .env("XDG_CONFIG_HOME", config)
        .output()
        .expect("rally runs")
}

#[test]
#[ignore = "needs Marshal's marshal-daemon and marshal-shim with --tls (MAR-23, MAR-24)"]
fn rally_reads_and_digests_through_a_tls_daemon_and_names_a_bad_pin_s_file() {
    let config = tempfile::tempdir().expect("a config dir");
    std::fs::create_dir_all(config.path().join("marshal")).expect("marshal's config dir");
    let (_daemon, address, pin) = tls_daemon(config.path());
    let cwd = tempfile::tempdir().expect("a session dir");
    // The shim, on the daemon's host: the pin and the local token from the same config.
    let _shim = shim(&address, config.path(), cwd.path());

    // `rally roster` reads the shim's session through the pinned tunnel, with the local token.
    let until = Instant::now() + Duration::from_secs(20);
    let roster = loop {
        let out = rally_on(config.path(), &address, &["roster"]);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let printed: Value = serde_json::from_slice(&out.stdout).expect("JSON");
        if !sessions(&printed).is_empty() {
            break printed;
        }
        assert!(
            Instant::now() < until,
            "the shim's session never reached `rally roster` over TLS"
        );
        std::thread::sleep(Duration::from_millis(200));
    };
    println!("rally roster over TLS: {roster:#}");
    let rows = sessions(&roster);
    assert_eq!(rows.len(), 1, "one shim, one row, and none for Rally");
    assert_eq!(rows[0]["session_id"], TEST_SESSION_ID);
    let nickname = rows[0]["nickname"].as_str().expect("a nickname").to_owned();

    // A digest pass sends to that session as Rally's own, over TLS.
    let db = rally::scratch_pg::shared().database();
    let head = config.path().join("ledger.head");
    let ledger = |args: &[&str]| {
        let mut all = vec![
            "--db",
            &db.url,
            "--head-file",
            head.to_str().unwrap(),
            "--credential",
            "a1",
            "--as",
            "tester",
        ];
        all.extend_from_slice(args);
        let out = rally_on(config.path(), &address, &all);
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice::<Value>(&out.stdout).expect("JSON")
    };
    ledger(&["ready", "RAL-10"]);
    let state = config.path().join("digest.json");
    // As of before the record above, so this pass has something new for the watchman.
    std::fs::write(
        &state,
        json!({ nickname.as_str(): {"head": 0, "seen_to": 0} }).to_string(),
    )
    .expect("digest state");
    let pass = || {
        ledger(&[
            "digest",
            "--quiet",
            "1s",
            "--max",
            "1s",
            "--watchman",
            &nickname,
            "--state-file",
            state.to_str().unwrap(),
        ])
    };
    let first = pass();
    println!("first pass: {first}");
    std::thread::sleep(Duration::from_millis(1200));
    let report = pass();
    println!("digest over TLS: {report}");
    let row = &report["watchmen"][0];
    assert_eq!(row["decision"], "sent", "{report}");
    assert!(
        row["sent_by"]
            .as_str()
            .is_some_and(|by| by.ends_with("marshal")),
        "{report}"
    );

    // A wrong pin: said before connecting, naming the file it came from.
    let pin_file = config.path().join("marshal/tls-pin");
    std::fs::write(&pin_file, format!("{}\n", "0".repeat(64))).expect("a wrong pin");
    let out = rally_on(config.path(), &address, &["roster"]);
    let said = String::from_utf8_lossy(&out.stderr);
    println!("wrong pin: {said}");
    assert!(!out.status.success());
    assert!(said.contains("isn't the pin"), "{said}");
    assert!(said.contains(pin_file.to_str().unwrap()), "{said}");

    // No pin at all: the message says where to put one.
    std::fs::remove_file(&pin_file).expect("the pin is removed");
    let out = rally_on(config.path(), &address, &["roster"]);
    let said = String::from_utf8_lossy(&out.stderr);
    println!("no pin: {said}");
    assert!(!out.status.success());
    assert!(said.contains("no TLS pin for"), "{said}");
    assert!(said.contains(pin_file.to_str().unwrap()), "{said}");

    // The pin by MARSHAL_TLS_PIN instead of the file still works.
    let out = {
        let mut command = Command::new(env!("CARGO_BIN_EXE_rally"));
        for (name, _) in std::env::vars_os() {
            let name = name.to_string_lossy();
            if name.starts_with("MARSHAL_")
                || name.starts_with("MYKO_")
                || name.starts_with("RALLY_")
            {
                command.env_remove(name.as_ref());
            }
        }
        command
            .arg("roster")
            .env("RALLY_MARSHAL_ADDRESS", &address)
            .env("MARSHAL_TLS_PIN", &pin)
            .env("HOME", config.path())
            .env("XDG_CONFIG_HOME", config.path())
            .output()
            .expect("rally runs")
    };
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// RAL-284, against a real daemon: an answer reaches the live session that asked, or the one
/// recorded as succeeding it, and one for a name that isn't there is said to be nowhere, so it's
/// tried again. Run it in a netns, as the TLS test's header says, since a hook binds a port.
#[test]
#[ignore = "needs Marshal's marshal-daemon"]
fn an_answer_reaches_the_session_that_asked_through_a_real_daemon() {
    let (_daemon, address, hooks) = daemon_with_hooks();
    let sid = "e2e00284-0000-4000-8000-00000000a284";
    let cwd = tempfile::tempdir().expect("a session dir");
    let status = hook(
        hooks,
        "/hook/session-start",
        &json!({"session_id": sid, "cwd": cwd.path().to_string_lossy(),
                "hook_event_name": "SessionStart"}),
    );
    assert!(status.contains(" 200"), "session-start: {status}");
    let roster = rally::marshal::roster_at(&address, Duration::from_secs(10)).expect("a roster");
    let rows = sessions(&roster);
    let row = rows.iter().find(|row| row["session_id"] == sid);
    let name = row.expect("the session")["nickname"]
        .as_str()
        .expect("a name")
        .to_owned();

    let send = |names: &[&str], open: &Value| {
        let names: Vec<String> = names.iter().map(|name| (*name).to_owned()).collect();
        let asker = rally::answers::Asker { names, at_ms: 0 };
        rally::answers::through_marshal(&address, None, &asker, open, "The answer: blue")
    };
    let reached = |sent: rally::marshal::Sent| match sent {
        rally::marshal::Sent::Delivered { to_session_id, .. } => to_session_id,
        other => panic!("not delivered: {other:?}"),
    };
    assert_eq!(reached(send(&["not-there", &name], &Value::Null)), sid);
    let open = json!({"sessions": [{"seq": 9, "session": name, "succeeds": "old-otter"}]});
    assert_eq!(reached(send(&["old-otter"], &open)), sid);
    assert!(matches!(
        send(&["not-there"], &Value::Null),
        rally::marshal::Sent::NotHere(_)
    ));
}
