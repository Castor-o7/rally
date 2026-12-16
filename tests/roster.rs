//! RAL-207: `rally roster` prints the roster Rally reads, read-only and in `marshal-roster`'s
//! shape, for a reader outside Rally. Fake shims stand in for the sources, and the built-in
//! `marshal` source is pointed at a port nothing listens on, so no test reaches a live daemon.
//! None of it needs a ledger or a pairing.

use std::path::Path;
use std::process::{Command, Output};

use serde_json::{Value, json};

/// A port on loopback that refuses: where the `marshal` source is sent.
const NOWHERE: &str = "ws://127.0.0.1:9";

/// A fake shim at `dir/name`: with `roster`, it prints one session, or fails when `down`.
fn shim(dir: &Path, name: &str, down: bool) -> String {
    let roster = json!({"read_at": 1, "sessions": [{
        "session_id": format!("s-{name}"), "nickname": "deft-pelican", "wake": "channel",
        "declared": {"pid": 7, "activity": "busy"},
        "recorded": {"bound_to_connection": true, "waiting": false, "waiting_until": null},
    }]});
    let answer = if down {
        "echo \"Error: couldn't reach the daemon at ws://localhost:6155 within 10s\" >&2; exit 1"
            .to_owned()
    } else {
        format!("printf '%s' '{roster}'")
    };
    let path = dir.join(name);
    rally::script::write(
        &path,
        format!("#!/bin/sh\ncase \"$1\" in\n  roster) {answer} ;;\n  *) exit 2 ;;\nesac\n"),
    )
    .unwrap();
    path.display().to_string()
}

/// `rally roster` with RALLY_ROSTER_FROM set to `sources`, and nothing of a ledger or pairing.
fn roster(dir: &Path, sources: &[String]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_rally"))
        .arg("roster")
        .env("RALLY_ROSTER_FROM", sources.join(","))
        .env("RALLY_MARSHAL_ADDRESS", NOWHERE)
        .env("RALLY_CONFIG", dir.join("no-pairing.json"))
        .env_remove("RALLY_DB")
        .env_remove("RALLY_HEAD_FILE")
        .env_remove("RALLY_CREDENTIAL")
        .env_remove("RALLY_NAME")
        .output()
        .unwrap()
}

#[test]
fn it_prints_the_merged_roster_in_marshal_roster_s_shape_without_a_pairing() {
    let dir = tempfile::tempdir().unwrap();
    let up = shim(dir.path(), "up-shim", false);
    let down = shim(dir.path(), "down-shim", true);
    let out = roster(dir.path(), &[down.clone(), up.clone()]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let printed: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(
        printed["read_at"].as_i64().is_some_and(|at| at > 1),
        "read_at is when Rally read it: {printed}"
    );
    let sessions = printed["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0]["nickname"], "deft-pelican");
    assert_eq!(sessions[0]["declared"]["activity"], "busy");
    assert_eq!(sessions[0]["recorded"]["bound_to_connection"], true);
    assert_eq!(printed["read_with"], json!([up]));
    assert_eq!(printed["passed_over"][0]["command"], down.as_str());
    assert!(
        printed["passed_over"][0]["reason"]
            .as_str()
            .unwrap()
            .contains("couldn't reach the daemon"),
        "{printed}"
    );
    assert_eq!(printed["stale_sessions"], 0);
}

#[test]
fn no_source_gives_one_so_it_fails_saying_why_for_each() {
    let dir = tempfile::tempdir().unwrap();
    let down = shim(dir.path(), "down-shim", true);
    let out = roster(dir.path(), &["marshal".to_owned(), down.clone()]);
    assert!(!out.status.success());
    assert!(
        out.stdout.is_empty(),
        "nothing on stdout when there's no roster"
    );
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(said.starts_with("rally: no roster: "), "{said}");
    assert!(
        said.contains("marshal: the daemon at ws://127.0.0.1:9 couldn't be reached"),
        "{said}"
    );
    assert!(
        said.contains(&format!("{down}: reported a failure")),
        "{said}"
    );
}

#[test]
fn rally_listed_as_a_source_is_never_run() {
    let dir = tempfile::tempdir().unwrap();
    let up = shim(dir.path(), "up-shim", false);
    let out = roster(dir.path(), &["rally".to_owned(), up.clone()]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let printed: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(printed["read_with"], json!([up]));
    assert_eq!(printed["passed_over"][0]["command"], "rally");
    let alone = roster(dir.path(), &["/usr/local/bin/rally".to_owned()]);
    assert!(!alone.status.success());
    assert!(String::from_utf8_lossy(&alone.stderr).contains("is this command, so it isn't run"));
}
