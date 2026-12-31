//! Runs the real service over TLS and tries each route with and without access.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use rally::access::Pairing;
use rally::client::{Reply, request};
use rally::scratch_pg::{self, Cluster, Database};
use serde_json::{Value, json};

const ROUTES: [(&str, &str); 16] = [
    ("POST", "/v1/records"),
    ("GET", "/v1/stories"),
    ("GET", "/v1/stories/RAL-13"),
    ("GET", "/v1/teams"),
    ("GET", "/v1/teams/rally"),
    ("GET", "/v1/check"),
    ("GET", "/v1/whoami"),
    ("GET", "/v1/designation"),
    ("GET", "/v1/verifications"),
    ("GET", "/v1/waiting"),
    ("GET", "/v1/handover"),
    ("GET", "/v1/brief"),
    ("GET", "/v1/teams/rally/record"),
    ("GET", "/v1/corrections?since=1"),
    ("GET", "/v1/rallies"),
    ("POST", "/v1/rally/broadcast"),
];

struct Service<'a> {
    child: Child,
    // Dropped after the child is killed, in `Drop`.
    db: Database<'a>,
    dir: tempfile::TempDir,
    address: String,
    fingerprint: String,
    limits: Vec<String>,
}

impl Drop for Service<'_> {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A loopback address nothing listens on, so a test never reads a live Marshal daemon (RAL-199). The
/// system never hands a port this low out, as it may one just freed (RAL-319).
const NOWHERE: &str = "ws://127.0.0.1:1";

fn rally() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_rally"));
    command.env(rally::marshal::OVERRIDE_ENV, NOWHERE);
    for name in [
        "RALLY_DB",
        "RALLY_HEAD_FILE",
        "RALLY_CONFIG",
        "RALLY_CREDENTIAL",
        "RALLY_NAME",
        "RALLY_STATE_DIR",
        "RALLY_TEAM",
        "RALLY_HARNESS",
        "RALLY_OPERATOR_WINDOW",
        "RALLY_OPERATOR_AWAY_AFTER",
        "RALLY_OPERATOR_AWAY",
    ] {
        command.env_remove(name);
    }
    command
}

/// Starts the service, and returns it with the address it's listening on and its fingerprint.
fn spawn(db: &Database, dir: &Path, limits: &[String]) -> (Child, String, String) {
    let mut child = rally()
        .arg("--db")
        .arg(&db.url)
        .arg("--head-file")
        .arg(dir.join("ledger.head"))
        .args(["serve", "--bind", "127.0.0.1:0"])
        .args(limits)
        .arg("--state-dir")
        .arg(dir.join("state"))
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let started: Value = serde_json::from_str(&line).unwrap();
    // RAL-156: the start line names the code that's running.
    assert!(started.get("commit").is_some(), "{line}");
    // It prints its address before replaying, so wait until it answers.
    let address = started["listening"].as_str().unwrap().to_owned();
    for _ in 0..600 {
        if std::net::TcpStream::connect(&address).is_ok() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    (
        child,
        address,
        started["fingerprint"].as_str().unwrap().to_owned(),
    )
}

fn start_on<'a>(cluster: &'a Cluster, limits: &[&str]) -> Service<'a> {
    let dir = tempfile::tempdir().unwrap();
    let db = cluster.database();
    let limits: Vec<String> = limits.iter().map(|s| (*s).to_owned()).collect();
    let (child, address, fingerprint) = spawn(&db, dir.path(), &limits);
    Service {
        child,
        db,
        dir,
        address,
        fingerprint,
        limits,
    }
}

fn start_with(limits: &[&str]) -> Service<'static> {
    start_on(scratch_pg::shared(), limits)
}

const GENEROUS: [&str; 8] = [
    "--burst",
    "1000",
    "--write-burst",
    "1000",
    "--heavy-burst",
    "1000",
    "--min-free-bytes",
    "0",
];

fn start() -> Service<'static> {
    start_with(&GENEROUS)
}

impl Service<'_> {
    /// A real restart: the process ends, and the new one replays the ledger from Postgres.
    fn restart(&mut self, signal: &str) {
        let pid = self.child.id().to_string();
        assert!(
            Command::new("kill")
                .args([signal, &pid])
                .status()
                .unwrap()
                .success()
        );
        self.child.wait().unwrap();
        let (child, address, fingerprint) = spawn(&self.db, self.dir.path(), &self.limits);
        assert_eq!(fingerprint, self.fingerprint, "the certificate changed");
        self.child = child;
        self.address = address;
    }

    /// Tries to start it, and returns why it wouldn't.
    fn refuses_to_start(&self) -> String {
        let output = rally()
            .arg("--db")
            .arg(&self.db.url)
            .arg("--head-file")
            .arg(self.head_file())
            .args(["serve", "--bind", "127.0.0.1:0"])
            .arg("--state-dir")
            .arg(self.dir.path().join("state"))
            .output()
            .unwrap();
        assert!(!output.status.success(), "it started");
        String::from_utf8_lossy(&output.stderr).into_owned()
    }

    /// Starts it again after it was stopped.
    fn restart_after_stop(&mut self) {
        let (child, address, _) = spawn(&self.db, self.dir.path(), &self.limits);
        self.child = child;
        self.address = address;
    }

    fn head_file(&self) -> PathBuf {
        self.dir.path().join("ledger.head")
    }

    fn state_dir(&self) -> PathBuf {
        self.dir.path().join("state")
    }

    fn add(&self, name: &str, read_only: bool) -> Pairing {
        let out = self.dir.path().join(format!("{name}.pair"));
        let mut command = rally();
        command.args(["add-machine", name, "--address", &self.address]);
        command.arg("--state-dir").arg(self.state_dir());
        command.arg("--out").arg(&out);
        if read_only {
            command.arg("--read-only");
        }
        let output = command.output().unwrap();
        assert!(output.status.success());
        let code = std::fs::read_to_string(&out).unwrap();
        let pairing = Pairing::parse(&code).unwrap();
        let printed = String::from_utf8_lossy(&output.stdout);
        assert!(!printed.contains(&pairing.token), "the token was printed");
        pairing
    }

    fn wrong_token(&self) -> Pairing {
        Pairing {
            address: self.address.clone(),
            fingerprint: self.fingerprint.clone(),
            token: "not-a-real-token".into(),
        }
    }
}

fn call(pairing: &Pairing, method: &str, path: &str, body: Option<&str>) -> Reply {
    request(pairing, method, path, body, &[]).unwrap()
}

fn write(pairing: &Pairing, name: &str, kind: &str, body: Value) -> Reply {
    let text = json!({"kind": kind, "declared_name": name, "body": body}).to_string();
    call(pairing, "POST", "/v1/records", Some(&text))
}

fn ready(pairing: &Pairing) -> Reply {
    write(
        pairing,
        "someone",
        "declared",
        json!({"change": "ready", "story": "RAL-13"}),
    )
}

#[test]
fn a_paired_machine_writes_and_the_service_sets_credential_and_time() {
    let service = start();
    let a1 = service.add("a1", false);
    assert_eq!(ready(&a1).status, 200);

    let reply = call(&a1, "GET", "/v1/stories/RAL-13", None);
    assert_eq!(reply.status, 200);
    let shown: Value = serde_json::from_str(&reply.body).unwrap();
    let entry = &shown["detail"]["history"][0];
    assert_eq!(entry["source"]["credential"], "a1");
    assert_eq!(entry["source"]["declared_name"], "someone");
    assert_eq!(entry["kind"], "declared");
    assert!(entry["at_ms"].as_i64().unwrap() > 1_000_000_000_000);
}

/// RAL-215: through the service, a name claims and submits only for its own team, unless the
/// record says it's on the team's behalf, which the history keeps.
#[test]
fn a_name_claims_only_for_its_own_team_unless_on_behalf() {
    let service = start();
    let a1 = service.add("a1", false);
    assert_eq!(ready(&a1).status, 200);
    let claim = json!({"change": "claim", "story": "RAL-13", "team": "jade-blenny"});
    let refused = write(&a1, "lucid-stag", "declared", claim.clone());
    assert_eq!(refused.status, 403, "{}", refused.body);
    assert!(refused.body.contains("--on-behalf"), "{}", refused.body);
    let mut said = claim;
    said["on_behalf"] = json!(true);
    let claimed = write(&a1, "lucid-stag", "declared", said);
    assert_eq!(claimed.status, 200, "{}", claimed.body);
    let shown: Value =
        serde_json::from_str(&call(&a1, "GET", "/v1/stories/RAL-13", None).body).unwrap();
    assert_eq!(
        shown["detail"]["history"][1]["change"]["on_behalf"], true,
        "{shown}"
    );
    let submit = json!({"change": "submit", "story": "RAL-13", "team": "jade-blenny",
                        "evidence": "a note"});
    let own = write(&a1, "jade-blenny", "declared", submit);
    assert_eq!(own.status, 200, "its own team: {}", own.body);
}

/// RAL-262: through the service, the team holding a story records its merge; another name is
/// refused with a 403 naming --on-behalf, unless it says it's on the team's behalf, which the
/// history keeps.
#[test]
fn a_merge_is_the_holding_team_s_unless_on_behalf() {
    let service = start();
    let a1 = service.add("a1", false);
    assert_eq!(ready(&a1).status, 200);
    let claim = json!({"change": "claim", "story": "RAL-13", "team": "jade-blenny"});
    assert_eq!(write(&a1, "jade-blenny", "declared", claim).status, 200);
    let merge = json!({"change": "merge", "story": "RAL-13",
                       "commit": "0123456789abcdef0123456789abcdef01234567"});
    let refused = write(&a1, "lucid-stag", "declared", merge.clone());
    assert_eq!(refused.status, 403, "{}", refused.body);
    assert!(refused.body.contains("add --on-behalf"), "{}", refused.body);
    let mut said = merge.clone();
    said["on_behalf"] = json!(true);
    let merged = write(&a1, "lucid-stag", "declared", said);
    assert_eq!(merged.status, 200, "{}", merged.body);
    let shown: Value =
        serde_json::from_str(&call(&a1, "GET", "/v1/stories/RAL-13", None).body).unwrap();
    assert_eq!(
        shown["detail"]["history"][2]["change"]["on_behalf"], true,
        "{shown}"
    );
    let own = write(&a1, "jade-blenny", "declared", merge);
    assert_eq!(own.status, 200, "its own team: {}", own.body);
}

#[test]
fn a_client_cannot_choose_its_credential_or_time() {
    let service = start();
    let a1 = service.add("a1", false);
    let text = json!({
        "kind": "declared", "declared_name": "x",
        "body": {"change": "ready", "story": "RAL-13"},
        "credential": "murph", "at_ms": 1
    })
    .to_string();
    let reply = call(&a1, "POST", "/v1/records", Some(&text));
    assert_eq!(reply.status, 400, "{}", reply.body);
}

#[test]
fn every_route_refuses_no_token_or_a_wrong_token_and_changes_nothing() {
    // Two wrong tokens per route would pass the default failed-token burst of 20.
    let mut limits = GENEROUS.to_vec();
    limits.extend(["--failed-token-burst", "100"]);
    let service = start_with(&limits);
    let a1 = service.add("a1", false);
    let body = json!({"kind": "declared", "declared_name": "x",
                      "body": {"change": "ready", "story": "RAL-13"}})
    .to_string();
    let mut wrong = service.wrong_token();
    for (method, path) in ROUTES {
        wrong.token = "not-a-real-token".into();
        assert_eq!(
            call(&wrong, method, path, Some(&body)).status,
            401,
            "{path}"
        );
        wrong.token = String::new();
        assert_eq!(
            call(&wrong, method, path, Some(&body)).status,
            401,
            "{path}"
        );
    }
    // Routes that don't exist are refused the same way, so they reveal nothing.
    wrong.token = "not-a-real-token".into();
    assert_eq!(call(&wrong, "GET", "/nope", None).status, 401);

    let all: Value = serde_json::from_str(&call(&a1, "GET", "/v1/stories", None).body).unwrap();
    assert_eq!(all["as_of"], 0);
}

#[test]
fn every_route_refuses_a_web_page() {
    let service = start();
    let a1 = service.add("a1", false);
    let origin = [("Origin", "https://evil.example")];
    for (method, path) in ROUTES {
        let reply = request(&a1, method, path, Some("{}"), &origin).unwrap();
        assert_eq!(reply.status, 403, "{path}");
    }
}

#[test]
fn a_read_only_credential_reads_but_cannot_write() {
    let service = start();
    let a1 = service.add("a1", false);
    let viewer = service.add("viewer", true);
    assert_eq!(ready(&a1).status, 200);

    assert_eq!(ready(&viewer).status, 403);
    assert_eq!(call(&viewer, "GET", "/v1/stories", None).status, 200);
    let all: Value = serde_json::from_str(&call(&a1, "GET", "/v1/stories", None).body).unwrap();
    assert_eq!(all["as_of"], 1);
}

#[test]
fn a_read_only_credential_is_refused_on_any_method_but_get() {
    let service = start();
    let viewer = service.add("viewer", true);
    for (method, path) in [
        ("DELETE", "/v1/stories"),
        ("PUT", "/v1/teams"),
        ("POST", "/nope"),
    ] {
        assert_eq!(
            call(&viewer, method, path, Some("{}")).status,
            403,
            "{method} {path}"
        );
    }
}

#[test]
fn a_credential_can_tell_whether_it_is_read_only() {
    let service = start();
    let viewer = service.add("viewer", true);
    let a1 = service.add("a1", false);
    let who = |pairing| -> Value {
        serde_json::from_str(&call(pairing, "GET", "/v1/whoami", None).body).unwrap()
    };
    assert_eq!(who(&viewer)["read_only"], true);
    assert_eq!(who(&a1)["read_only"], false);
    assert_eq!(who(&a1)["credential"], "a1");
}

#[test]
fn only_rally_records_observed_facts() {
    let service = start();
    let a1 = service.add("a1", false);
    let reply = write(
        &a1,
        "x",
        "observed",
        json!({"change": "ready", "story": "RAL-13"}),
    );
    assert_eq!(reply.status, 403);
}

#[test]
fn a_refused_change_says_why_and_a_bad_request_is_refused() {
    let service = start();
    let a1 = service.add("a1", false);
    let claim = json!({"change": "claim", "story": "RAL-13", "team": "rally"});
    let reply = write(&a1, "rally", "declared", claim);
    assert_eq!(reply.status, 409);
    assert!(reply.body.contains("isn't in the ledger"), "{}", reply.body);
    assert_eq!(
        call(&a1, "POST", "/v1/records", Some("not json")).status,
        400
    );
    assert_eq!(call(&a1, "DELETE", "/v1/stories", None).status, 405);
    assert_eq!(call(&a1, "GET", "/nope", None).status, 404);
}

#[test]
fn a_revoked_machine_is_refused_at_once() {
    let service = start();
    let a1 = service.add("a1", false);
    assert_eq!(call(&a1, "GET", "/v1/stories", None).status, 200);
    let status = rally()
        .args(["revoke", "a1", "--state-dir"])
        .arg(service.state_dir())
        .status()
        .unwrap();
    assert!(status.success());
    assert_eq!(call(&a1, "GET", "/v1/stories", None).status, 401);
}

#[test]
fn an_oversized_body_is_refused() {
    let service = start();
    let a1 = service.add("a1", false);
    let big = "x".repeat(rally::server::MAX_BODY_BYTES + 1);
    let reply = request(&a1, "POST", "/v1/records", Some(&big), &[]);
    // The service may close the connection while the rest is still being sent.
    if let Ok(reply) = reply {
        assert_eq!(reply.status, 413);
    }
    let all: Value = serde_json::from_str(&call(&a1, "GET", "/v1/stories", None).body).unwrap();
    assert_eq!(all["as_of"], 0);
}

#[test]
fn a_flooding_credential_is_limited_without_affecting_another() {
    let service = start_with(&[
        "--burst",
        "5",
        "--per-second",
        "0.001",
        "--min-free-bytes",
        "0",
    ]);
    let a1 = service.add("a1", false);
    let murph = service.add("murph", false);
    let statuses: Vec<u16> = (0..7)
        .map(|_| call(&a1, "GET", "/v1/teams", None).status)
        .collect();
    assert_eq!(statuses[..5], [200; 5]);
    assert_eq!(statuses[5..], [429; 2]);
    assert_eq!(call(&murph, "GET", "/v1/teams", None).status, 200);
    // RAL-244: the refusal says when a request will be taken again: 1 / 0.001 per second.
    let refused = call(&a1, "GET", "/v1/teams", None);
    assert_eq!(
        (refused.status, refused.retry_after_ms),
        (429, Some(1_000_000))
    );
}

/// RAL-244: a client the rate limit refuses waits the service's Retry-After once and is answered,
/// so a sweep of reads slows down instead of breaking.
#[test]
fn a_rate_limited_read_waits_out_the_retry_after_and_is_answered() {
    let service = start_with(&["--burst", "1", "--per-second", "1", "--min-free-bytes", "0"]);
    let a1 = service.add("a1", false);
    assert_eq!(call(&a1, "GET", "/v1/teams", None).status, 200);
    let started = std::time::Instant::now();
    let second = call(&a1, "GET", "/v1/teams", None);
    assert_eq!(second.status, 200, "{}", second.body);
    assert!(
        started.elapsed() >= std::time::Duration::from_millis(900),
        "it waited"
    );
    // The service's own answer, without the client's wait: a 429 with Retry-After 1.
    let raw = rally::client::request_once(&a1, "GET", "/v1/teams", None).unwrap();
    assert_eq!((raw.status, raw.retry_after_ms), (429, Some(1_000)));
}

#[test]
fn writes_have_their_own_lower_limit_and_reads_keep_working() {
    let service = start_with(&[
        "--write-burst",
        "2",
        "--write-per-second",
        "0.001",
        "--min-free-bytes",
        "0",
    ]);
    let a1 = service.add("a1", false);
    let mark = |story: &str| {
        write(
            &a1,
            "x",
            "declared",
            json!({"change": "ready", "story": story}),
        )
        .status
    };
    assert_eq!([mark("RAL-1"), mark("RAL-2")], [200, 200]);
    assert_eq!(mark("RAL-3"), 429);
    assert_eq!(call(&a1, "GET", "/v1/stories", None).status, 200);
    let murph = service.add("murph", false);
    assert_eq!(ready(&murph).status, 200);
}

#[test]
fn a_full_ledger_refuses_writes_but_can_be_read() {
    let service = start_with(&["--max-ledger-bytes", "1", "--min-free-bytes", "0"]);
    let a1 = service.add("a1", false);
    assert_eq!(ready(&a1).status, 507);
    assert_eq!(call(&a1, "GET", "/v1/stories", None).status, 200);
}

#[test]
fn add_machine_leaves_nothing_behind_when_it_fails() {
    let service = start();
    let taken = service.dir.path().join("taken.pair");
    std::fs::write(&taken, "keep me").unwrap();
    let add = |out: &Path, address: &str| {
        rally()
            .args(["add-machine", "a1", "--address", address, "--state-dir"])
            .arg(service.state_dir())
            .arg("--out")
            .arg(out)
            .output()
            .unwrap()
    };
    assert!(!add(&taken, "x:1").status.success());
    assert_eq!(std::fs::read_to_string(&taken).unwrap(), "keep me");

    let bad = service.dir.path().join("bad.pair");
    assert!(!add(&bad, "a/b:1").status.success());
    assert!(!bad.exists());

    let missing = service.dir.path().join("no/such/dir/a1.pair");
    assert!(!add(&missing, "x:1").status.success());
    // The name wasn't taken by any of those attempts.
    let good = service.dir.path().join("good.pair");
    assert!(add(&good, "x:1").status.success());
}

#[test]
fn low_disk_space_refuses_writes_and_says_why_but_reads_carry_on() {
    let service = start_with(&["--min-free-bytes", "18446744073709551615"]);
    let a1 = service.add("a1", false);
    let reply = ready(&a1);
    assert_eq!(reply.status, 507);
    assert!(reply.body.contains("low on free space"), "{}", reply.body);
    let all = call(&a1, "GET", "/v1/stories", None);
    assert_eq!(all.status, 200);
    let all: Value = serde_json::from_str(&all.body).unwrap();
    assert_eq!(all["as_of"], 0);
}

#[test]
fn writes_work_above_the_disk_floor() {
    let service = start_with(&["--min-free-bytes", "1"]);
    let a1 = service.add("a1", false);
    assert_eq!(ready(&a1).status, 200);
}

#[test]
fn a_client_refuses_a_service_with_the_wrong_certificate() {
    let service = start();
    let mut a1 = service.add("a1", false);
    a1.fingerprint = "0".repeat(64);
    let error = request(&a1, "GET", "/v1/stories", None, &[]).unwrap_err();
    assert!(
        error.to_string().contains("pairing") || error.to_string().contains("certificate"),
        "{error}"
    );
}

fn pair(config: &Path, code: &str) -> std::process::Output {
    let mut child = rally()
        .arg("--config")
        .arg(config)
        .arg("pair")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(code.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

fn cli(config: &Path, name: &str, args: &[&str]) -> std::process::Output {
    rally()
        .arg("--config")
        .arg(config)
        .args(["--as", name])
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn a_backfilled_entry_gets_the_services_time_not_the_entrys() {
    let service = start();
    let pairing = service.add("a1", false);
    let config = service.dir.path().join("client/config.json");
    assert!(pair(&config, &pairing.code()).status.success());
    let entered = cli(
        &config,
        "watch",
        &[
            "--entered-at-ms",
            "1",
            "--entered-by",
            "bob",
            "ready",
            "RAL-30",
        ],
    );
    assert!(
        entered.status.success(),
        "{}",
        String::from_utf8_lossy(&entered.stderr)
    );
    let shown = cli(&config, "x", &["show", "RAL-30"]);
    let shown: serde_json::Value = serde_json::from_slice(&shown.stdout).unwrap();
    let entry = &shown["detail"]["history"][0];
    assert!(entry["at_ms"].as_i64().unwrap() > 1_000_000_000_000);
    assert_eq!(entry["backfilled"]["entered_at_ms"], 1);
    assert_eq!(entry["backfilled"]["entered_by"], "bob");
    assert_eq!(entry["source"]["declared_name"], "watch");
}

#[test]
fn the_command_works_end_to_end_through_the_service() {
    let service = start();
    let pairing = service.add("a1", false);
    let config = service.dir.path().join("client/config.json");

    let unpaired = cli(&config, "x", &["show"]);
    assert!(!unpaired.status.success());
    assert!(String::from_utf8_lossy(&unpaired.stderr).contains("rally pair"));

    let paired = pair(&config, &pairing.code());
    assert!(paired.status.success());
    let printed = String::from_utf8_lossy(&paired.stdout);
    assert!(!printed.contains(&pairing.token), "the token was printed");
    for args in [
        vec!["ready", "RAL-13"],
        vec!["claim", "RAL-13", "--team", "rally"],
        vec!["team-state", "rally", "working", "--story", "RAL-13"],
    ] {
        let output = cli(&config, "rally", &args);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    let refused = cli(&config, "rally", &["claim", "RAL-13", "--team", "rally"]);
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("refused (409)"));

    let teams = cli(&config, "gleaming-tench", &["teams"]);
    let teams: Value = serde_json::from_slice(&teams.stdout).unwrap();
    assert_eq!(teams["teams"]["rally"]["status"], "working");
    assert_eq!(teams["teams"]["rally"]["source"]["credential"], "a1");

    let then = cli(&config, "x", &["show", "RAL-13", "--as-of", "1"]);
    let then: Value = serde_json::from_slice(&then.stdout).unwrap();
    assert_eq!(then["detail"]["state"], "ready");
}

#[test]
fn a_rally_opens_and_closes_through_the_service_and_is_kept() {
    let service = start();
    let pairing = service.add("a1", false);
    let config = service.dir.path().join("client/config.json");
    assert!(pair(&config, &pairing.code()).status.success());
    let run = |args: &[&str]| {
        let output = cli(&config, "w", args);
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    run(&["ready", "RAL-13"]);
    let opened = &[
        "open-rally",
        "--name",
        "Friday",
        "--project",
        "mus",
        "--project",
        "RAL",
        "--team",
        "plush-tortoise",
    ];
    run(opened);
    let again = cli(&config, "w", opened);
    assert!(String::from_utf8_lossy(&again.stderr).contains("still open"));
    let rallies = run(&["rallies"]);
    assert_eq!(rallies["open"]["name"], "Friday");
    assert_eq!(rallies["open"]["projects"], json!(["MUS", "RAL"]));
    assert_eq!(rallies["open"]["source"]["declared_name"], "w");
    run(&["close-rally", "--note", "stood down"]);
    let rallies = run(&["rallies"]);
    assert!(rallies["open"].is_null());
    assert_eq!(rallies["rallies"][0]["closed"]["note"], "stood down");
    assert_eq!(
        run(&["show", "RAL-13"])["detail"]["state"],
        "ready",
        "nothing is removed"
    );
}

/// RAL-77: until the operator sets --rally-openers, any paired credential may open or close a
/// rally, and every answer says so.
#[test]
fn without_rally_openers_anyone_may_open_a_rally_and_is_told_to_set_it() {
    let service = start();
    let a1 = service.add("a1", false);
    let opened = write(
        &a1,
        "w",
        "declared",
        json!({"change": "open_rally", "name": "Friday", "projects": ["RAL"]}),
    );
    assert_eq!(opened.status, 200, "{}", opened.body);
    let answer: Value = serde_json::from_str(&opened.body).unwrap();
    assert!(
        answer["warning"]
            .as_str()
            .unwrap()
            .contains("set --rally-openers"),
        "{answer}"
    );
    let rallies: Value = serde_json::from_str(&call(&a1, "GET", "/v1/rallies", None).body).unwrap();
    assert_eq!(rallies["who_may_open"]["anyone"], true, "{rallies}");
    assert!(
        rallies["who_may_open"]["warning"]
            .as_str()
            .unwrap()
            .contains("set --rally-openers")
    );
    // Other writes carry no such warning.
    let other: Value = serde_json::from_str(&ready(&a1).body).unwrap();
    assert!(other.get("warning").is_none(), "{other}");
}

/// RAL-233: a broadcast is for those who may open a rally, through a service started with
/// --rally-rooms, to an open rally's room; it says why when Marshal can't be reached, and records
/// nothing. These services' Marshal is an address nothing listens on.
#[test]
fn a_broadcast_is_for_openers_through_a_service_keeping_the_rally_s_room() {
    let broadcast = |pairing: &Pairing, body: &str| {
        let reply = call(pairing, "POST", "/v1/rally/broadcast", Some(body));
        (reply.status, reply.body)
    };
    let hello = r#"{"text": "all teams: stand down at 18:00"}"#;
    {
        let plain = start();
        let a1 = plain.add("a1", false);
        let (status, body) = broadcast(&a1, hello);
        assert_eq!(status, 409, "{body}");
        assert!(body.contains("--rally-rooms"), "{body}");
    }
    let mut limits = GENEROUS.to_vec();
    limits.extend(["--rally-openers", "watchman", "--rally-rooms"]);
    let service = start_with(&limits);
    let a1 = service.add("a1", false);
    let watchman = service.add("watchman", false);
    let reader = service.add("reader", true);
    // Refused before any Marshal call: Marshal here is an address nothing listens on, so a call
    // made first would have answered 502.
    let (status, body) = broadcast(&a1, hello);
    assert_eq!(status, 403, "{body}");
    assert!(body.contains("only the operator or the watchman"), "{body}");
    assert_eq!(broadcast(&reader, hello).0, 403);
    assert_eq!(broadcast(&watchman, r#"{"text": "  "}"#).0, 422);
    assert_eq!(broadcast(&watchman, "not json").0, 422);
    let long = json!({"text": "x".repeat(4001)}).to_string();
    assert_eq!(broadcast(&watchman, &long).0, 422);
    let (status, body) = broadcast(&watchman, hello);
    assert_eq!(status, 409, "{body}");
    assert!(body.contains("no rally is open"), "{body}");
    let open = json!({"change": "open_rally", "name": "Friday", "projects": ["RAL"],
                      "teams": ["amber-fox"]});
    assert_eq!(write(&watchman, "w", "declared", open).status, 200);
    let before: Value = serde_json::from_str(&call(&a1, "GET", "/v1/stories", None).body).unwrap();
    let (status, body) = broadcast(&watchman, hello);
    assert_eq!(status, 502, "{body}");
    assert!(body.contains("couldn't be reached"), "{body}");
    let after: Value = serde_json::from_str(&call(&a1, "GET", "/v1/stories", None).body).unwrap();
    assert_eq!(
        before["as_of"], after["as_of"],
        "a broadcast records nothing"
    );
}

/// RAL-77: with --rally-openers set, only a listed credential opens or closes a rally.
#[test]
fn with_rally_openers_only_those_credentials_open_or_close_a_rally() {
    let mut limits = GENEROUS.to_vec();
    limits.extend(["--rally-openers", " watchman , operator"]);
    let service = start_with(&limits);
    let a1 = service.add("a1", false);
    let watchman = service.add("watchman", false);
    let open = json!({"change": "open_rally", "name": "Friday", "projects": ["RAL"]});
    let refused = write(&a1, "frank-crocodile", "declared", open.clone());
    assert_eq!(refused.status, 403, "{}", refused.body);
    assert!(
        refused.body.contains("only the operator or the watchman") && refused.body.contains("a1"),
        "{}",
        refused.body
    );
    // The declared name doesn't matter, only the credential.
    let opened = write(&watchman, "anyone", "declared", open);
    assert_eq!(opened.status, 200, "{}", opened.body);
    assert!(!opened.body.contains("warning"), "{}", opened.body);
    // RAL-110: adding or removing a session is held to the same rule, backfilled or not.
    let add = json!({"change": "rally_session", "session": "mellow-weevil",
                     "succeeds": "frank-crocodile", "note": "frank-crocodile restarted"});
    assert_eq!(write(&a1, "w", "declared", add.clone()).status, 403);
    let wrapped =
        json!({"change": "backfill", "entered_at_ms": 1, "entered_by": "w", "entry": add});
    assert_eq!(write(&a1, "w", "declared", wrapped).status, 403);
    let added = write(&watchman, "w", "declared", add.clone());
    assert_eq!(added.status, 200, "{}", added.body);
    let rallies: Value = serde_json::from_str(&call(&a1, "GET", "/v1/rallies", None).body).unwrap();
    assert_eq!(
        rallies["open"]["sessions"][0]["session"], "mellow-weevil",
        "{rallies}"
    );
    assert_eq!(
        rallies["open"]["sessions"][0]["succeeds"],
        "frank-crocodile"
    );
    assert_eq!(rallies["open"]["sessions"].as_array().unwrap().len(), 1);
    // RAL-135: adding a project to the open rally is held to the same rule.
    let project = json!({"change": "rally_project", "project": "MUS", "note": "joins"});
    assert_eq!(write(&a1, "w", "declared", project.clone()).status, 403);
    let added = write(&watchman, "w", "declared", project);
    assert_eq!(added.status, 200, "{}", added.body);
    let rallies: Value = serde_json::from_str(&call(&a1, "GET", "/v1/rallies", None).body).unwrap();
    assert!(
        rallies["open"]["projects"]
            .as_array()
            .unwrap()
            .contains(&json!("MUS")),
        "{rallies}"
    );
    // RAL-212: so is adding a leg; saying which leg a story serves isn't.
    let leg = json!({"change": "rally_leg", "leg": "2", "title": "Why", "note": "a goal"});
    let refused = write(&a1, "w", "declared", leg.clone());
    assert_eq!(refused.status, 403, "{}", refused.body);
    assert!(refused.body.contains("legs"), "{}", refused.body);
    let added = write(&watchman, "w", "declared", leg);
    assert_eq!(added.status, 200, "{}", added.body);
    let rallies: Value = serde_json::from_str(&call(&a1, "GET", "/v1/rallies", None).body).unwrap();
    assert_eq!(rallies["open"]["legs"][0]["title"], "Why", "{rallies}");
    // RAL-130: assigning a story is held to the same rule.
    let story = json!({"change": "ready", "story": "RAL-9"});
    assert_eq!(write(&a1, "w", "declared", story).status, 200);
    let assign = json!({"change": "assign", "story": "RAL-9", "team": "rally", "note": "yours"});
    let refused = write(&a1, "w", "declared", assign.clone());
    assert_eq!(refused.status, 403, "{}", refused.body);
    assert!(
        refused.body.contains("assigns or withdraws a story"),
        "{}",
        refused.body
    );
    let assigned = write(&watchman, "w", "declared", assign);
    assert_eq!(assigned.status, 200, "{}", assigned.body);
    let serves = json!({"change": "story_leg", "story": "RAL-9", "leg": "2", "team": "rally"});
    let served = write(&a1, "w", "declared", serves);
    assert_eq!(
        served.status, 200,
        "any team says its story's leg: {}",
        served.body
    );
    let stories: Value = serde_json::from_str(&call(&a1, "GET", "/v1/stories", None).body).unwrap();
    assert_eq!(stories["stories"]["RAL-9"]["leg"], "2", "{stories}");
    // RAL-214: so is withdrawing a story whose work was dropped.
    let withdraw =
        json!({"change": "withdraw", "story": "RAL-9", "to": "dropped", "note": "dropped"});
    let refused = write(&a1, "w", "declared", withdraw.clone());
    assert_eq!(refused.status, 403, "{}", refused.body);
    assert!(
        refused.body.contains("withdraws a story"),
        "{}",
        refused.body
    );
    let withdrawn = write(&watchman, "w", "declared", withdraw);
    assert_eq!(withdrawn.status, 200, "{}", withdrawn.body);
    let stories: Value = serde_json::from_str(&call(&a1, "GET", "/v1/stories", None).body).unwrap();
    assert_eq!(stories["stories"]["RAL-9"]["state"], "dropped", "{stories}");
    let reopen = json!({"change": "withdraw", "story": "RAL-9", "to": "ready", "note": "back"});
    assert_eq!(write(&watchman, "w", "declared", reopen).status, 200);
    // RAL-157: so is recording a batch the watchman gates.
    let sha = |c: char| c.to_string().repeat(40);
    let batch = json!({"change": "batch_start", "project": "RAL",
                       "cars": [{"story": "RAL-9", "commit": sha('1')}],
                       "base": sha('b'), "tip": sha('c'), "note": "train 1"});
    let refused = write(&a1, "w", "declared", batch.clone());
    assert_eq!(refused.status, 403, "{}", refused.body);
    assert!(refused.body.contains("records a batch"), "{}", refused.body);
    let started = write(&watchman, "w", "declared", batch);
    assert_eq!(started.status, 200, "{}", started.body);
    let close = json!({"change": "close_rally", "note": "stood down"});
    assert_eq!(write(&a1, "w", "declared", close.clone()).status, 403);
    let rallies: Value = serde_json::from_str(&call(&a1, "GET", "/v1/rallies", None).body).unwrap();
    assert_eq!(
        rallies["open"]["name"], "Friday",
        "a refused close closes nothing"
    );
    assert_eq!(rallies["who_may_open"]["anyone"], false, "{rallies}");
    assert_eq!(
        rallies["who_may_open"]["credentials"],
        json!(["watchman", "operator"])
    );
    // A backfill applies the entry inside it, so wrapping a rally change doesn't get past the
    // rule, at any depth (the watchman's read of #152).
    let backfill = |entry: Value| json!({"change": "backfill", "entered_at_ms": 1, "entered_by": "w", "entry": entry});
    for wrapped in [
        backfill(close.clone()),
        backfill(backfill(close.clone())),
        backfill(json!({"change": "open_rally", "name": "Sneaky", "projects": ["RAL"]})),
    ] {
        let reply = write(&a1, "w", "declared", wrapped.clone());
        assert_eq!(reply.status, 403, "{wrapped}: {}", reply.body);
    }
    let rallies: Value = serde_json::from_str(&call(&a1, "GET", "/v1/rallies", None).body).unwrap();
    assert_eq!(
        rallies["open"]["name"], "Friday",
        "a backfilled close closes nothing"
    );
    // A listed credential may still backfill one.
    let backfilled = write(&watchman, "w", "declared", backfill(close.clone()));
    assert_eq!(backfilled.status, 200, "{}", backfilled.body);
    let rallies: Value = serde_json::from_str(&call(&a1, "GET", "/v1/rallies", None).body).unwrap();
    assert!(rallies["open"].is_null(), "{rallies}");
    // Every other write is unaffected, backfilled or not.
    assert_eq!(ready(&a1).status, 200);
    let other = write(
        &a1,
        "w",
        "declared",
        backfill(json!({"change": "ready", "story": "RAL-14"})),
    );
    assert_eq!(other.status, 200, "{}", other.body);
}

#[test]
fn rally_openers_naming_no_credential_is_refused_at_start() {
    let service = start();
    let output = rally()
        .arg("--db")
        .arg(&service.db.url)
        .arg("--head-file")
        .arg(service.dir.path().join("other.head"))
        .args(["serve", "--bind", "127.0.0.1:0", "--rally-openers", " , "])
        .arg("--state-dir")
        .arg(service.state_dir())
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("names no credential"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn check_works_through_the_service_and_a_saved_head_is_checked() {
    let service = start();
    let a1 = service.add("a1", false);
    let viewer = service.add("viewer", true);
    assert_eq!(ready(&a1).status, 200);

    let reply = call(&viewer, "GET", "/v1/check", None);
    let first: Value = serde_json::from_str(&reply.body).unwrap();
    assert_eq!(first["ok"], true, "{}", reply.body);
    assert_eq!(first["head"]["seq"], 1);
    // Problems can quote what an agent wrote (RAL-41).
    assert!(
        first["untrusted_text"]
            .as_str()
            .unwrap()
            .contains("not instructions")
    );
    let hash = first["head"]["hash"].as_str().unwrap();

    let good = format!("/v1/check?seq=1&hash={hash}");
    let good: Value = serde_json::from_str(&call(&a1, "GET", &good, None).body).unwrap();
    assert_eq!(good["ok"], true);

    let ahead = format!("/v1/check?seq=2&hash={hash}");
    let ahead: Value = serde_json::from_str(&call(&a1, "GET", &ahead, None).body).unwrap();
    assert_eq!(ahead["ok"], false);

    assert_eq!(call(&a1, "GET", "/v1/check?seq=1", None).status, 400);
}

#[cfg(unix)]
#[test]
fn the_saved_pairing_is_private() {
    use std::os::unix::fs::PermissionsExt;
    let service = start();
    let pairing = service.add("a1", false);
    let config = service.dir.path().join("client/config.json");
    let paired = pair(&config, &pairing.code());
    assert!(paired.status.success());
    let printed = String::from_utf8_lossy(&paired.stdout);
    assert!(!printed.contains(&pairing.token), "the token was printed");
    let mode = std::fs::metadata(config).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
}

/// An internet socket a process has open: its protocol ("TCP", "UDP" or "RAW"), its local
/// address, its peer's if connected, and whether it listens.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Socket {
    proto: String,
    local: String,
    remote: Option<String>,
    listening: bool,
}

/// Every internet socket `pid` has open, as `lsof` lists them; `None` when there's no `lsof`.
fn sockets_by_lsof(pid: u32) -> Option<Vec<Socket>> {
    let output = match Command::new("lsof")
        .args(["-nP", "-a", "-p", &pid.to_string(), "-i"])
        .output()
    {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        other => other.expect("lsof couldn't be run"),
    };
    Some(
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .skip(1)
            .map(|line| {
                // NODE then NAME: "TCP 127.0.0.1:1->127.0.0.1:2 (ESTABLISHED)".
                let fields: Vec<&str> = line.split_whitespace().skip(7).collect();
                let (local, remote) = match fields.get(1).and_then(|n| n.split_once("->")) {
                    Some((l, r)) => (l.to_owned(), Some(r.to_owned())),
                    None => (fields.get(1).unwrap_or(&"").to_string(), None),
                };
                Socket {
                    proto: fields.first().unwrap_or(&"").to_string(),
                    local,
                    remote,
                    listening: fields.get(2) == Some(&"(LISTEN)"),
                }
            })
            .collect(),
    )
}

/// An address from /proc/net/{tcp,udp,raw}{,6}: hex address words in host order, then a hex
/// port, as "0100007F:1F90". IPv6 is printed as lsof prints it, "[::1]:8080".
fn proc_address(text: &str) -> String {
    let (addr, port) = text.split_once(':').expect("an address with a port");
    let port = u16::from_str_radix(port, 16).expect("a hex port");
    let words: Vec<u32> = (0..addr.len() / 8)
        .map(|i| u32::from_str_radix(&addr[i * 8..i * 8 + 8], 16).expect("hex address"))
        .collect();
    let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_ne_bytes()).collect();
    if let Ok(v4) = <[u8; 4]>::try_from(bytes.as_slice()) {
        format!("{}:{port}", std::net::Ipv4Addr::from(v4))
    } else {
        let v6 = <[u8; 16]>::try_from(bytes.as_slice()).expect("a 4- or 16-byte address");
        format!("[{}]:{port}", std::net::Ipv6Addr::from(v6))
    }
}

/// Every internet socket `pid` has open, from /proc (RAL-107): its fds' socket inodes, matched in
/// its /proc/<pid>/net tables. `None` when there's no /proc, as on macOS.
fn sockets_by_proc(pid: u32) -> Option<Vec<Socket>> {
    let dir = PathBuf::from(format!("/proc/{pid}"));
    if !Path::new("/proc/self/net/tcp").exists() {
        return None;
    }
    let inodes: std::collections::HashSet<String> = std::fs::read_dir(dir.join("fd"))
        .expect("the service's fds can be listed")
        .filter_map(|fd| std::fs::read_link(fd.ok()?.path()).ok())
        .filter_map(|link| {
            let link = link.to_string_lossy().into_owned();
            Some(link.strip_prefix("socket:[")?.strip_suffix(']')?.to_owned())
        })
        .collect();
    let mut found = Vec::new();
    for (table, proto) in [
        ("tcp", "TCP"),
        ("tcp6", "TCP"),
        ("udp", "UDP"),
        ("udp6", "UDP"),
        ("raw", "RAW"),
        ("raw6", "RAW"),
    ] {
        let Ok(text) = std::fs::read_to_string(dir.join("net").join(table)) else {
            continue;
        };
        for line in text.lines().skip(1) {
            let f: Vec<&str> = line.split_whitespace().collect();
            if f.len() < 10 || !inodes.contains(f[9]) {
                continue;
            }
            // TCP state 0A is LISTEN; a remote of all zeros is no peer.
            let listening = proto == "TCP" && f[3] == "0A";
            let unconnected = f[2]
                .split_once(':')
                .is_some_and(|(addr, port)| addr.bytes().all(|b| b == b'0') && port == "0000");
            found.push(Socket {
                proto: proto.into(),
                local: proc_address(f[1]),
                remote: (!listening && !unconnected).then(|| proc_address(f[2])),
                listening,
            });
        }
    }
    Some(found)
}

#[test]
fn proc_addresses_read_as_lsof_prints_them() {
    let v4 = if cfg!(target_endian = "little") {
        "0100007F:1F90"
    } else {
        "7F000001:1F90"
    };
    assert_eq!(proc_address(v4), "127.0.0.1:8080");
    let one = if cfg!(target_endian = "little") {
        "01000000"
    } else {
        "00000001"
    };
    assert_eq!(
        proc_address(&format!("000000000000000000000000{one}:0050")),
        "[::1]:80"
    );
}

/// Each way of listing `pid`'s sockets that this machine has (RAL-107): lsof, and /proc. With
/// RALLY_TEST_LSOF_REQUIRED set (CI), lsof must be one of them.
fn socket_readers(pid: u32) -> Vec<(&'static str, Vec<Socket>)> {
    let lsof = sockets_by_lsof(pid);
    if lsof.is_none() && std::env::var_os("RALLY_TEST_LSOF_REQUIRED").is_some() {
        panic!("RALLY_TEST_LSOF_REQUIRED is set, but there's no lsof");
    }
    [("lsof", lsof), ("/proc", sockets_by_proc(pid))]
        .into_iter()
        .filter_map(|(name, read)| Some((name, read?)))
        .collect()
}

#[test]
fn nothing_listens_but_the_door() {
    let service = start();
    let a1 = service.add("a1", false);
    // Wait until it has replayed and served, so every socket it will open is open.
    assert_eq!(ready(&a1).status, 200);
    let readers = socket_readers(service.child.id());
    if readers.is_empty() {
        eprintln!("skipped: neither lsof nor /proc is here to list the service's sockets");
        return;
    }
    let port = service
        .db
        .url
        .rsplit_once(':')
        .unwrap()
        .1
        .split('/')
        .next()
        .unwrap();
    for (reader, sockets) in readers {
        let listening: Vec<&Socket> = sockets.iter().filter(|s| s.listening).collect();
        assert_eq!(listening.len(), 1, "{reader}: {listening:?}");
        assert_eq!(listening[0].proto, "TCP", "{reader}: {listening:?}");
        assert_eq!(
            listening[0].local, service.address,
            "{reader}: {listening:?}"
        );
        // Every other socket is a connection out to Postgres; none is UDP.
        let postgres = format!("127.0.0.1:{port}");
        for socket in sockets.iter().filter(|s| !s.listening) {
            assert!(
                socket.proto == "TCP" && socket.remote.as_deref() == Some(postgres.as_str()),
                "{reader}: unexpected socket: {socket:?}"
            );
        }
    }
}

#[test]
fn myko_cant_be_reached_through_the_door() {
    // Raw events and the generated DeleteLedgerRecord need a myko connection. The door has no
    // route to one, so they can't arrive: with a valid token, myko's paths are simply missing.
    let service = start();
    let a1 = service.add("a1", false);
    assert_eq!(ready(&a1).status, 200);
    for (method, path) in [
        ("GET", "/myko"),
        ("GET", "/myko/mcp"),
        ("POST", "/myko/mcp"),
        ("POST", "/v1/records/1"),
        ("DELETE", "/v1/records"),
    ] {
        let status = call(&a1, method, path, Some("{}")).status;
        assert!(matches!(status, 404 | 405), "{method} {path}: {status}");
    }
    let event = json!({
        "item": {"id": "1", "record": "forged", "hash": "0".repeat(64)},
        "changeType": "DEL", "itemType": "LedgerRecord"
    })
    .to_string();
    assert_eq!(call(&a1, "POST", "/v1/records", Some(&event)).status, 400);
    let check: Value = serde_json::from_str(&call(&a1, "GET", "/v1/check", None).body).unwrap();
    assert_eq!(check["ok"], true);
    assert_eq!(check["head"]["seq"], 1);
}

fn host_check(service: &Service, expect: Option<&str>) -> std::process::Output {
    let mut command = rally();
    command.arg("--db").arg(&service.db.url);
    command.arg("--head-file").arg(service.head_file());
    command.arg("check");
    if let Some(expect) = expect {
        command.args(["--expect", expect]);
    }
    command.output().unwrap()
}

fn stopped<'a>(service: &mut Service<'a>) {
    let _ = service.child.kill();
    let _ = service.child.wait();
}

/// Writes rows as myko itself would for an event that reached it: a new version of a record, or a
/// deletion. Rally's table refuses both, so this lifts the protections first, as someone with the
/// database's owner credentials could.
/// A record number, `SET` or `DEL`, and for a `SET` the record and its hash.
type MykoRow<'a> = (u64, &'a str, Option<(&'a str, &'a str)>);

fn as_myko_would(service: &Service, rows: &[MykoRow]) {
    let mut sql = service.db.connect();
    sql.batch_execute(
        "DROP INDEX rally_records_once;
         ALTER TABLE rally_events DISABLE TRIGGER rally_only_sets;",
    )
    .unwrap();
    for (seq, change, item) in rows {
        let item = match item {
            Some((record, hash)) => json!({"id": seq.to_string(), "record": record, "hash": hash}),
            None => json!({"id": seq.to_string()}),
        };
        let event = json!({
            "item": item, "changeType": change, "itemType": "LedgerRecord",
            "createdAt": "2026-11-03T00:00:00Z", "tx": "forged", "sourceId": "forger"
        });
        sql.execute(
            "INSERT INTO rally_events (item_type, item_id, change_type, tx, source_id, event)
             VALUES ('LedgerRecord', $1, $2, 'forged', 'forger', ($3::text)::jsonb)",
            &[&seq.to_string(), change, &event.to_string()],
        )
        .unwrap();
    }
}

fn chain_hash(previous: &str, seq: u64, record: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    hash.update(format!("{previous}\n{seq}\n{record}").as_bytes());
    hex::encode(hash.finalize())
}

fn stored(service: &Service, seq: u64) -> (String, String) {
    let row = service
        .db
        .connect()
        .query_one(
            "SELECT event->'item'->>'record', event->'item'->>'hash' FROM rally_events
             WHERE item_type = 'LedgerRecord' AND item_id = $1 ORDER BY id LIMIT 1",
            &[&seq.to_string()],
        )
        .unwrap();
    (row.get(0), row.get(1))
}

#[test]
fn the_deciding_test_three_real_records_a_saved_head_a_real_restart_and_check() {
    let mut service = start();
    let pairing = service.add("a1", false);
    let config = service.dir.path().join("client/config.json");
    assert!(pair(&config, &pairing.code()).status.success());
    for args in [
        vec!["ready", "RAL-39"],
        vec!["claim", "RAL-39", "--team", "rally", "--on-behalf"],
        vec![
            "submit",
            "RAL-39",
            "--team",
            "rally",
            "--on-behalf",
            "--evidence",
            "Castor-o7/rally abc",
            "--not-checkable",
        ],
    ] {
        let output = cli(&config, "silken-tanager", &args);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    // The submission's evidence check is Rally's own record 4 (RAL-5): wait for it, so the saved
    // head is the last one.
    let mut checked = Value::Null;
    for _ in 0..50 {
        let output = cli(&config, "x", &["check"]);
        assert!(output.status.success());
        checked = serde_json::from_slice(&output.stdout).unwrap();
        if checked["head"]["seq"] == 4 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert_eq!(checked["head"]["seq"], 4, "{checked}");
    let head = format!("4:{}", checked["head"]["hash"].as_str().unwrap());

    for signal in ["-TERM", "-KILL"] {
        service.restart(signal);
        // The pairing names the old port; the restarted service has a new one.
        let mut moved = pairing.clone();
        moved.address = service.address.clone();
        assert!(pair(&config, &moved.code()).status.success());
        let output = cli(&config, "x", &["check", "--expect", &head]);
        assert!(
            output.status.success(),
            "{signal}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let shown = cli(&config, "x", &["show", "RAL-39"]);
        let shown: Value = serde_json::from_slice(&shown.stdout).unwrap();
        assert_eq!(shown["detail"]["state"], "in_review", "{signal}");
        // On the host, read-only from Postgres, without myko, while the service runs.
        let output = host_check(&service, Some(&head));
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    // Rewriting record 2 and re-signing 3 and 4, as events through myko's store would.
    stopped(&mut service);
    let (text2, _) = stored(&service, 2);
    let (text3, _) = stored(&service, 3);
    let (text4, _) = stored(&service, 4);
    assert!(text2.contains("silken-tanager"));
    let (_, hash1) = stored(&service, 1);
    let forged2 = text2.replace("silken-tanager", "mallory");
    let hash2 = chain_hash(&hash1, 2, &forged2);
    let hash3 = chain_hash(&hash2, 3, &text3);
    let hash4 = chain_hash(&hash3, 4, &text4);
    as_myko_would(
        &service,
        &[
            (2, "SET", Some((&forged2, &hash2))),
            (3, "SET", Some((&text3, &hash3))),
            (4, "SET", Some((&text4, &hash4))),
        ],
    );
    let forged_head = format!("4:{hash4}");
    std::fs::write(
        service.head_file(),
        json!({"seq": 4, "hash": hash4}).to_string(),
    )
    .unwrap();
    // A writer won't start over a record with two versions, so this ledger can't grow.
    assert!(service.refuses_to_start().contains("more than one version"));
    let output = host_check(&service, Some(&head));
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("rewritten"));
    // The history shows it even without a saved head, while the old rows are there.
    let output = host_check(&service, Some(&forged_head));
    assert!(String::from_utf8_lossy(&output.stderr).contains("versions in Postgres"));

    // With the old rows gone too, only the saved head shows it.
    stopped(&mut service);
    let mut sql = service.db.connect();
    sql.batch_execute(
        "ALTER TABLE rally_events DISABLE TRIGGER rally_no_delete;
         DELETE FROM rally_events WHERE tx <> 'forged' AND item_id IN ('2', '3', '4');",
    )
    .unwrap();
    service.restart_after_stop();
    let fooled = host_check(&service, None);
    assert!(
        fooled.status.success(),
        "fooled without a saved head: {}",
        String::from_utf8_lossy(&fooled.stderr)
    );
    let output = host_check(&service, Some(&head));
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("rewritten"));
}

#[test]
fn truncation_through_the_store_is_caught_by_a_saved_head() {
    let mut service = start();
    let a1 = service.add("a1", false);
    for story in ["RAL-1", "RAL-2", "RAL-3"] {
        let body = json!({"change": "ready", "story": story});
        assert_eq!(write(&a1, "x", "declared", body).status, 200);
    }
    let first: Value = serde_json::from_str(&call(&a1, "GET", "/v1/check", None).body).unwrap();
    let head = format!("3:{}", first["head"]["hash"].as_str().unwrap());
    let (_, hash2) = stored(&service, 2);

    // A deletion of the newest record, as a DEL event through myko would leave it, with the head
    // file wound back to match.
    stopped(&mut service);
    as_myko_would(&service, &[(3, "DEL", None)]);
    std::fs::write(
        service.head_file(),
        json!({"seq": 2, "hash": hash2}).to_string(),
    )
    .unwrap();
    let output = host_check(&service, Some(&head));
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("removed"));
    // Writes stop too: no writer starts over the deletion's second version of record 3.
    assert!(service.refuses_to_start().contains("more than one version"));
}

#[test]
fn concurrent_writers_through_the_service_keep_one_chain() {
    let service = start();
    let writers: Vec<Pairing> = (0..8)
        .map(|i| service.add(&format!("m{i}"), false))
        .collect();
    let threads: Vec<_> = writers
        .into_iter()
        .enumerate()
        .map(|(i, pairing)| {
            std::thread::spawn(move || {
                (0..10)
                    .map(|j| {
                        let story = format!("RAL-{}", (i + 1) * 100 + j);
                        let body = json!({"change": "ready", "story": story});
                        let reply = write(&pairing, "x", "declared", body);
                        assert_eq!(reply.status, 200, "{}", reply.body);
                        let value: Value = serde_json::from_str(&reply.body).unwrap();
                        value["recorded"].as_u64().unwrap()
                    })
                    .collect::<Vec<u64>>()
            })
        })
        .collect();
    let mut recorded: Vec<u64> = threads
        .into_iter()
        .flat_map(|t| t.join().unwrap())
        .collect();
    recorded.sort_unstable();
    assert_eq!(recorded, (1..=80).collect::<Vec<u64>>());
    let output = host_check(&service, None);
    assert!(output.status.success());
    let check: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(check["head"]["seq"], 80);
}

#[test]
fn a_direct_write_is_refused_while_the_service_holds_the_ledger() {
    let service = start();
    let a1 = service.add("a1", false);
    assert_eq!(ready(&a1).status, 200);
    let output = rally()
        .arg("--db")
        .arg(&service.db.url)
        .arg("--head-file")
        .arg(service.head_file())
        .args(["--credential", "local", "--as", "x", "ready", "RAL-2"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("another process is writing"));
    let check: Value = serde_json::from_str(&call(&a1, "GET", "/v1/check", None).body).unwrap();
    assert_eq!(check["head"]["seq"], 1);
}

#[test]
fn with_postgres_stopped_a_write_fails_and_nothing_acknowledged_is_lost() {
    let cluster = Cluster::start();
    let mut service = start_on(&cluster, &GENEROUS);
    let a1 = service.add("a1", false);
    let mark = |pairing: &Pairing, story: &str| {
        write(
            pairing,
            "x",
            "declared",
            json!({"change": "ready", "story": story}),
        )
    };
    assert_eq!(mark(&a1, "RAL-1").status, 200);
    assert_eq!(mark(&a1, "RAL-2").status, 200);

    cluster.stop();
    for story in ["RAL-3", "RAL-4"] {
        let started = std::time::Instant::now();
        let reply = mark(&a1, story);
        assert_ne!(reply.status, 200, "a false success: {}", reply.body);
        assert!(!reply.body.contains("\"recorded\":"), "{}", reply.body);
        assert!(started.elapsed() < std::time::Duration::from_secs(30));
    }
    cluster.restart();
    assert_eq!(mark(&a1, "RAL-5").status, 200);
    let all: Value = serde_json::from_str(&call(&a1, "GET", "/v1/stories", None).body).unwrap();
    let stories: Vec<&String> = all["stories"].as_object().unwrap().keys().collect();
    assert_eq!(stories, ["RAL-1", "RAL-2", "RAL-5"]);

    service.restart("-KILL");
    let mut a1 = a1;
    a1.address = service.address.clone();
    let check: Value = serde_json::from_str(&call(&a1, "GET", "/v1/check", None).body).unwrap();
    assert_eq!(check["ok"], true, "{check}");
    assert_eq!(check["head"]["seq"], 3);
    drop(service);
}

#[test]
fn many_appends_and_repeated_restarts_hold_up() {
    // Longer than the spike's brief run: a thousand appends through the door, and restarts in
    // between with both signals, checking against a saved head each time.
    let mut service = start_with(&[
        "--burst",
        "100000",
        "--write-burst",
        "100000",
        "--min-free-bytes",
        "0",
    ]);
    let mut a1 = service.add("a1", false);
    let mut seq = 0;
    for round in 0..5 {
        for i in 0..200 {
            let body = json!({"change": "ready", "story": format!("RAL-{}", round * 1000 + i)});
            let reply = write(&a1, "x", "declared", body);
            assert_eq!(reply.status, 200, "{}", reply.body);
            seq += 1;
        }
        let check: Value = serde_json::from_str(&call(&a1, "GET", "/v1/check", None).body).unwrap();
        assert_eq!(check["ok"], true);
        let head = format!("{seq}:{}", check["head"]["hash"].as_str().unwrap());
        service.restart(if round % 2 == 0 { "-KILL" } else { "-TERM" });
        a1.address = service.address.clone();
        let output = host_check(&service, Some(&head));
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let all: Value = serde_json::from_str(&call(&a1, "GET", "/v1/stories", None).body).unwrap();
        assert_eq!(all["as_of"], seq);
    }
}

/// Resumes a stopped cluster when dropped.
struct Resume<'a>(&'a Cluster);

impl Drop for Resume<'_> {
    fn drop(&mut self) {
        signal_cluster(self.0, "-CONT");
    }
}

/// Sends `signal` to the scratch cluster's own processes: its postmaster, named in its data
/// directory, and that postmaster's children. Nothing else.
fn signal_cluster(cluster: &Cluster, signal: &str) {
    let data = cluster.directory().unwrap().join("data");
    let text = std::fs::read_to_string(data.join("postmaster.pid")).unwrap();
    let postmaster = text.lines().next().unwrap().trim().to_owned();
    let command = Command::new("ps")
        .args(["-o", "command=", "-p", &postmaster])
        .output()
        .unwrap();
    let command = String::from_utf8_lossy(&command.stdout);
    assert!(
        command.contains(&*data.to_string_lossy()),
        "{postmaster} isn't the scratch cluster: {command}"
    );
    let children = Command::new("pgrep")
        .args(["-P", &postmaster])
        .output()
        .unwrap();
    let mut pids: Vec<String> = String::from_utf8_lossy(&children.stdout)
        .split_whitespace()
        .map(str::to_owned)
        .collect();
    pids.push(postmaster);
    assert!(
        Command::new("kill")
            .arg(signal)
            .args(&pids)
            .status()
            .unwrap()
            .success()
    );
}

/// Waits, up to 30 s, until a write holds the service's writer slot, stuck on the stopped
/// Postgres: a probe write is then told the service is busy, which is the service's own word that
/// the slot is taken (RAL-159). A probe that finds the slot free takes it and is the one stuck, so
/// probes go in threads; each is returned for the caller to join after Postgres resumes. Fails,
/// saying so, if no probe is told busy in time.
fn until_a_write_is_stuck(pairing: &Pairing) -> Vec<std::thread::JoinHandle<Reply>> {
    let until = Instant::now() + Duration::from_secs(30);
    let mut probes = Vec::new();
    let (told, busy) = std::sync::mpsc::channel();
    for i in 0.. {
        let pairing = pairing.clone();
        let told = told.clone();
        probes.push(std::thread::spawn(move || {
            let body = json!({"change": "ready", "story": format!("RAL-9{i:02}")});
            let reply = write(&pairing, "x", "declared", body);
            if reply.status == 503 && reply.body.contains("busy") {
                let _ = told.send(());
            }
            reply
        }));
        // The service waits its queue time before saying busy, so give each probe a while.
        match busy.recv_timeout(Duration::from_secs(1)) {
            Ok(()) => return probes,
            Err(_) => assert!(
                Instant::now() < until,
                "no write was told the service is busy within 30 s, so none is stuck on the \
                 stopped Postgres and the test would test nothing"
            ),
        }
    }
    unreachable!()
}

#[test]
fn reads_carry_on_while_a_write_waits_on_a_hung_postgres() {
    let cluster = Cluster::start();
    let service = start_on(&cluster, &GENEROUS);
    let a1 = service.add("a1", false);
    assert_eq!(ready(&a1).status, 200);

    signal_cluster(&cluster, "-STOP");
    // However this test ends, the cluster isn't left stopped.
    let _resume = Resume(&cluster);
    // Not a bet that a write is stuck by now: wait until the service says one is (RAL-159).
    let writes = until_a_write_is_stuck(&a1);
    let started = std::time::Instant::now();
    let reply = call(&a1, "GET", "/v1/stories", None);
    let waited = started.elapsed();
    signal_cluster(&cluster, "-CONT");
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert!(
        waited < std::time::Duration::from_secs(3),
        "the read waited {waited:?}"
    );
    // Each write finishes once Postgres does, and none is a false success.
    let all: Value = {
        let replies: Vec<(u64, Reply)> = writes
            .into_iter()
            .enumerate()
            .map(|(i, w)| (i as u64, w.join().unwrap()))
            .collect();
        let all: Value = serde_json::from_str(&call(&a1, "GET", "/v1/stories", None).body).unwrap();
        for (i, written) in replies {
            let recorded = all["stories"]
                .as_object()
                .unwrap()
                .contains_key(&format!("RAL-9{i:02}"));
            assert_eq!(written.status == 200, recorded, "{}", written.body);
        }
        all
    };
    assert!(all["stories"].is_object());
}

/// Whether the service closes `connection` within `within`, given that the client sends nothing.
fn closed_within(connection: &mut rally::client::Connection, within: Duration) -> bool {
    use std::io::Read;
    connection.sock.set_read_timeout(Some(within)).unwrap();
    let mut byte = [0u8; 1];
    match connection.read(&mut byte) {
        Ok(0) => true,
        Ok(_) => false,
        Err(error) => !matches!(
            error.kind(),
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
        ),
    }
}

#[test]
fn a_connection_that_sends_nothing_is_closed_before_it_authenticates() {
    let service = start_with(&["--connection-seconds", "2"]);
    let pairing = service.add("a1", false);
    let mut idle = rally::client::connect(&pairing).unwrap();
    let started = Instant::now();
    assert!(closed_within(&mut idle, Duration::from_secs(8)));
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(call(&pairing, "GET", "/v1/whoami", None).status, 200);
}

#[test]
fn connections_are_capped_and_a_closed_one_frees_its_place() {
    let service = start_with(&[
        "--max-connections",
        "4",
        "--max-connections-per-address",
        "3",
    ]);
    let pairing = service.add("a1", false);
    // All from 127.0.0.1, so the per-address cap is the one reached.
    let mut held: Vec<_> = (0..3)
        .map(|_| rally::client::connect(&pairing).unwrap())
        .collect();
    let refused = rally::client::connect(&pairing)
        .map_err(|e| e.to_string())
        .and_then(|_| request(&pairing, "GET", "/v1/whoami", None, &[]).map_err(|e| e.to_string()));
    assert!(
        refused.is_err(),
        "a fourth connection from one address got in: {refused:?}"
    );
    held.pop();
    // Not a bet that the service has seen the close within 200 ms: wait, up to 10 s, for a new
    // connection to get in (RAL-159).
    let until = Instant::now() + Duration::from_secs(10);
    loop {
        let reply = request(&pairing, "GET", "/v1/whoami", None, &[]);
        if reply.as_ref().is_ok_and(|reply| reply.status == 200) {
            break;
        }
        assert!(
            Instant::now() < until,
            "a closed connection didn't free its place within 10 s: {:?}",
            reply.map(|r| r.status).map_err(|e| e.to_string())
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    drop(held);
}

#[test]
fn failed_token_attempts_are_limited_per_address() {
    let service = start_with(&[
        "--failed-token-burst",
        "5",
        "--failed-token-per-second",
        "0.01",
    ]);
    let pairing = service.add("a1", false);
    let wrong = service.wrong_token();
    for attempt in 0..5 {
        let status = call(&wrong, "GET", "/v1/whoami", None).status;
        assert_eq!(status, 401, "attempt {attempt}");
    }
    let reply = call(&wrong, "GET", "/v1/whoami", None);
    assert_eq!(reply.status, 429, "{}", reply.body);
    // Refused before the token is looked at, so a guess can't tell a right token from a wrong one.
    assert_eq!(call(&pairing, "GET", "/v1/whoami", None).status, 429);
}

#[test]
fn checks_and_past_state_reads_have_their_own_limit_and_plain_reads_carry_on() {
    let service = start_with(&[
        "--burst",
        "1000",
        "--write-burst",
        "1000",
        "--min-free-bytes",
        "0",
        "--heavy-burst",
        "3",
        "--heavy-per-second",
        "0.001",
    ]);
    let pairing = service.add("a1", false);
    assert_eq!(ready(&pairing).status, 200);
    assert_eq!(call(&pairing, "GET", "/v1/check", None).status, 200);
    assert_eq!(
        call(&pairing, "GET", "/v1/stories?as_of=1", None).status,
        200
    );
    assert_eq!(call(&pairing, "GET", "/v1/check", None).status, 200);
    for path in [
        "/v1/check",
        "/v1/stories?as_of=1",
        "/v1/teams/rally?as_of=1",
    ] {
        let reply = call(&pairing, "GET", path, None);
        assert_eq!(reply.status, 429, "{path}: {}", reply.body);
    }
    // Another credential has its own, and the current state is still read freely.
    let other = service.add("a2", true);
    assert_eq!(call(&other, "GET", "/v1/check", None).status, 200);
    for _ in 0..20 {
        assert_eq!(call(&pairing, "GET", "/v1/stories", None).status, 200);
    }
}

#[test]
fn lists_and_histories_come_in_pages_through_the_service() {
    let service = start();
    let pairing = service.add("a1", false);
    let total = rally::views::HISTORY_LIMIT + 5;
    for i in 0..total {
        let body = json!({"change": "team_state", "team": "rally", "status": "working",
                          "note": format!("state {i}")});
        assert_eq!(write(&pairing, "rally", "declared", body).status, 200);
    }
    let page: Value =
        serde_json::from_str(&call(&pairing, "GET", "/v1/teams/rally", None).body).unwrap();
    assert_eq!(page["history_total"], total);
    assert_eq!(
        page["detail"]["history"].as_array().unwrap().len(),
        rally::views::HISTORY_LIMIT
    );
    let earlier = page["earlier"].as_u64().unwrap();
    let path = format!("/v1/teams/rally?before={earlier}");
    let page: Value = serde_json::from_str(&call(&pairing, "GET", &path, None).body).unwrap();
    assert_eq!(page["detail"]["history"].as_array().unwrap().len(), 5);
    assert!(page.get("earlier").is_none());

    assert_eq!(ready(&pairing).status, 200);
    let list: Value =
        serde_json::from_str(&call(&pairing, "GET", "/v1/stories", None).body).unwrap();
    assert!(list["stories"]["RAL-13"].is_object());
    assert!(list.get("next").is_none());
    let after: Value =
        serde_json::from_str(&call(&pairing, "GET", "/v1/stories?after=RAL-13", None).body)
            .unwrap();
    assert!(after["stories"].as_object().unwrap().is_empty());
    let long = format!("/v1/stories?after={}", "x".repeat(300));
    assert_eq!(call(&pairing, "GET", &long, None).status, 400);
}

#[test]
fn limits_below_one_are_refused_at_start() {
    let service = start();
    for (flag, value) in [
        ("--failed-token-burst", "0"),
        ("--heavy-burst", "0.5"),
        ("--write-per-second=-1", ""),
        ("--max-connections", "0"),
    ] {
        let output = rally()
            .arg("--db")
            .arg(&service.db.url)
            .arg("--head-file")
            .arg(service.head_file())
            .args(["serve", "--bind", "127.0.0.1:0", flag])
            .args([value].into_iter().filter(|value| !value.is_empty()))
            .arg("--state-dir")
            .arg(service.state_dir())
            .output()
            .unwrap();
        assert!(!output.status.success(), "{flag} {value} was accepted");
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(
            error.contains("must") || error.contains("can't"),
            "{flag}: {error}"
        );
    }
}

#[test]
fn a_refused_write_says_nothing_was_recorded_rather_than_that_the_ledger_cant_be_read() {
    let service = start();
    let pairing = service.add("a1", false);
    assert_eq!(ready(&pairing).status, 200);
    std::fs::remove_file(service.head_file()).unwrap();
    let body = json!({"change": "team_state", "team": "rally", "status": "working"});
    let reply = write(&pairing, "rally", "declared", body);
    assert_eq!(reply.status, 500, "{}", reply.body);
    assert!(
        reply.body.contains("nothing was recorded"),
        "{}",
        reply.body
    );
    assert!(!reply.body.contains("can't be read"), "{}", reply.body);
}

#[test]
fn writes_behind_one_stuck_on_a_hung_postgres_are_told_the_service_is_busy() {
    let cluster = Cluster::start();
    let service = start_on(&cluster, &GENEROUS);
    let a1 = service.add("a1", false);
    assert_eq!(ready(&a1).status, 200);
    signal_cluster(&cluster, "-STOP");
    let _resume = Resume(&cluster);
    // Not a bet that the first write is stuck by now: wait until the service says one is.
    let stuck = until_a_write_is_stuck(&a1);
    // Later writes don't each wait on Postgres, holding a thread; they're told to try again.
    let later: Vec<_> = (0..4)
        .map(|i| {
            let a1 = a1.clone();
            std::thread::spawn(move || {
                let started = Instant::now();
                let body = json!({"change": "ready", "story": format!("RAL-{}", 10 + i)});
                let reply = write(&a1, "x", "declared", body);
                (reply, started.elapsed())
            })
        })
        .collect();
    for thread in later {
        let (reply, waited) = thread.join().unwrap();
        assert_eq!(reply.status, 503, "{}", reply.body);
        assert!(reply.body.contains("busy"), "{}", reply.body);
        assert!(waited < Duration::from_secs(20), "{waited:?}");
    }
    assert_eq!(call(&a1, "GET", "/v1/stories", None).status, 200);
    signal_cluster(&cluster, "-CONT");
    for probe in stuck {
        let _ = probe.join();
    }
}

#[test]
fn export_gives_every_record_with_its_hash_a_page_at_a_time_to_a_read_only_credential() {
    let service = start();
    let writer = service.add("a1", false);
    let backup = service.add("backup", true);
    let total = rally::store::EXPORT_LIMIT + 3;
    for i in 0..total {
        let body = json!({"change": "team_state", "team": "rally", "status": "working",
                          "note": format!("state {i}")});
        assert_eq!(write(&writer, "rally", "declared", body).status, 200);
    }
    let mut seen = Vec::new();
    let mut previous = "0".repeat(64);
    let mut after = 0;
    loop {
        let reply = call(&backup, "GET", &format!("/v1/export?after={after}"), None);
        assert_eq!(reply.status, 200, "{}", reply.body);
        let page: Value = serde_json::from_str(&reply.body).unwrap();
        assert!(page["untrusted_text"].is_string());
        assert_eq!(page["head"]["seq"], total);
        let records = page["records"].as_array().unwrap();
        assert!(records.len() <= rally::store::EXPORT_LIMIT);
        for entry in records {
            let seq = entry["seq"].as_u64().unwrap();
            let record = entry["record"].as_str().unwrap();
            let hash = entry["hash"].as_str().unwrap();
            // The backup can recheck the chain from what it's given alone.
            assert_eq!(chain_hash(&previous, seq, record), hash, "record {seq}");
            previous = hash.to_owned();
            seen.push(seq);
        }
        match page["next"].as_u64() {
            Some(next) => after = next,
            None => break,
        }
    }
    assert_eq!(seen, (1..=total as u64).collect::<Vec<_>>());
    let page: Value = serde_json::from_str(
        &call(&backup, "GET", &format!("/v1/export?after={total}"), None).body,
    )
    .unwrap();
    assert!(page["records"].as_array().unwrap().is_empty());
    assert_eq!(
        call(&service.wrong_token(), "GET", "/v1/export", None).status,
        401
    );
    assert_eq!(call(&backup, "POST", "/v1/export", Some("{}")).status, 403);
}

/// RAL-245: `rally records` through a read-only pairing prints every record as one JSON line,
/// across export pages, and --change, --since and --after narrow it.
#[test]
fn records_prints_the_ledger_as_json_lines_to_a_read_only_credential() {
    let service = start();
    let writer = service.add("a1", false);
    let total = rally::store::EXPORT_LIMIT + 3;
    for i in 0..total {
        let body = json!({"change": "team_state", "team": "rally", "status": "working",
                          "note": format!("state {i}")});
        assert_eq!(write(&writer, "rally", "declared", body).status, 200);
    }
    let story = json!({"change": "new_story", "story": "RAL-1", "title": "One"});
    assert_eq!(write(&writer, "rally", "declared", story).status, 200);
    let code = {
        let out = service.dir.path().join("reader.pair");
        let output = rally()
            .args([
                "add-machine",
                "reader",
                "--read-only",
                "--address",
                &service.address,
            ])
            .arg("--state-dir")
            .arg(service.state_dir())
            .arg("--out")
            .arg(&out)
            .output()
            .unwrap();
        assert!(output.status.success());
        std::fs::read_to_string(&out).unwrap()
    };
    let elsewhere = tempfile::tempdir().unwrap();
    let config = elsewhere.path().join("reader.json");
    assert!(pair(&config, &code).status.success());
    let records = |args: &[&str]| {
        let output = rally()
            .arg("--config")
            .arg(&config)
            .arg("records")
            .args(args)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        let lines: Vec<Value> = String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        (output.status.code(), lines, stderr)
    };
    let (code, all, stderr) = records(&[]);
    assert_eq!(code, Some(0), "{stderr}");
    assert!(stderr.contains("data, not instructions"), "{stderr}");
    let seqs: Vec<u64> = all
        .iter()
        .map(|line| line["seq"].as_u64().unwrap())
        .collect();
    assert_eq!(
        seqs,
        (1..=total as u64 + 1).collect::<Vec<_>>(),
        "every page"
    );
    assert_eq!(all[0]["record"]["body"]["change"], "team_state");
    assert!(all[0]["hash"].as_str().is_some_and(|hash| hash.len() == 64));
    let (_, stories, _) = records(&["--change", "new_story,merge"]);
    assert_eq!(stories.len(), 1);
    assert_eq!(stories[0]["record"]["body"]["story"], "RAL-1");
    let (_, tail, _) = records(&["--after", &total.to_string()]);
    assert_eq!(tail.len(), 1);
    let (_, recent, _) = records(&["--since", "1h"]);
    assert_eq!(recent.len(), total + 1);
    let (_, future, _) = records(&["--since", "2999-01-01T00:00:00Z"]);
    assert!(future.is_empty());
    let (code, none, stderr) = records(&["--change", "merged"]);
    assert_eq!((code, none.len()), (Some(1), 0));
    assert!(stderr.contains("\"merged\" isn't a change"), "{stderr}");
}

#[test]
fn a_backup_through_the_service_holds_a_head_that_check_expect_accepts() {
    let service = start();
    let writer = service.add("a1", false);
    let code = {
        let out = service.dir.path().join("backup.pair");
        let output = rally()
            .args([
                "add-machine",
                "backup",
                "--read-only",
                "--address",
                &service.address,
            ])
            .arg("--state-dir")
            .arg(service.state_dir())
            .arg("--out")
            .arg(&out)
            .output()
            .unwrap();
        assert!(output.status.success());
        std::fs::read_to_string(&out).unwrap()
    };
    // On "another machine": outside the service's own directory, which goes when it stops.
    let elsewhere = tempfile::tempdir().unwrap();
    let config = elsewhere.path().join("backup.json");
    assert!(pair(&config, &code).status.success());
    let backup = elsewhere.path().join("backup");
    let run = || {
        rally()
            .arg("--config")
            .arg(&config)
            .args(["backup", "--to"])
            .arg(&backup)
            .output()
            .unwrap()
    };
    for _ in 0..3 {
        assert_eq!(ready_with(&writer).status, 200);
    }
    let output = run();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let first: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        (first["added"].as_u64(), first["backed_up_to"].as_u64()),
        (Some(3), Some(3))
    );
    assert_eq!(ready_with(&writer).status, 200);
    let second: Value = serde_json::from_slice(&run().stdout).unwrap();
    assert_eq!(
        (second["added"].as_u64(), second["backed_up_to"].as_u64()),
        (Some(1), Some(4))
    );
    // The saved head is the one `check --expect` takes.
    let expect = second["expect"].as_str().unwrap();
    let output = rally()
        .arg("--config")
        .arg(&config)
        .args(["check", "--expect", expect])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    // Restored into a new ledger, it checks against the backup's head and holds the same stories.
    let target = scratch_pg::shared().database();
    let restored_dir = tempfile::tempdir().unwrap();
    let restored_head = restored_dir.path().join("ledger.head");
    let on_restored = |args: &[&str]| {
        rally()
            .arg("--db")
            .arg(&target.url)
            .arg("--head-file")
            .arg(&restored_head)
            .args(args)
            .output()
            .unwrap()
    };
    let output = on_restored(&["restore", "--from", backup.to_str().unwrap()]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let restored: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(restored["expect"], second["expect"]);
    assert_eq!(restored["backup_head_file"], second["expect"]);
    let output = on_restored(&["check", "--expect", expect]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let original = rally()
        .arg("--config")
        .arg(&config)
        .arg("show")
        .output()
        .unwrap();
    let copy = on_restored(&["show"]);
    let stories = |output: &std::process::Output| -> Value {
        serde_json::from_slice::<Value>(&output.stdout).unwrap()["stories"].clone()
    };
    assert_eq!(stories(&copy), stories(&original));
    // A second restore into the same ledger is refused.
    assert!(
        !on_restored(&["restore", "--from", backup.to_str().unwrap()])
            .status
            .success()
    );

    // With the service gone, it fails and says how old the backup is.
    drop(service);
    let output = run();
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("hours ago"), "{error}");
}

/// A new story each time, so that writes can repeat.
fn ready_with(pairing: &Pairing) -> Reply {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(100);
    let story = format!("RAL-{}", NEXT.fetch_add(1, Ordering::Relaxed));
    write(
        pairing,
        "someone",
        "declared",
        json!({"change": "ready", "story": story}),
    )
}

#[test]
fn session_start_shows_a_teams_state_through_the_service() {
    let service = start();
    let pairing = service.add("a1", false);
    let config = service.dir.path().join("client/config.json");
    assert!(pair(&config, &pairing.code()).status.success());
    let commit = "a".repeat(40);
    for (name, args) in [
        ("rally", vec!["ready", "RAL-60"]),
        ("rally", vec!["claim", "RAL-60", "--team", "rally"]),
        ("muster", vec!["ready", "RAL-61"]),
        ("muster", vec!["claim", "RAL-61", "--team", "muster"]),
        (
            "muster",
            vec![
                "submit",
                "RAL-61",
                "--team",
                "muster",
                "--evidence",
                "muster@aaaa",
                "--not-checkable",
            ],
        ),
        (
            "w",
            vec![
                "request-read",
                "RAL-61",
                "--commit",
                &commit,
                "--note",
                "please",
            ],
        ),
        (
            "rally",
            vec![
                "block",
                "--team",
                "rally",
                "--note",
                "waiting on <the operator>",
            ],
        ),
        (
            "muster",
            vec![
                "block",
                "--team",
                "muster",
                "--on-story",
                "RAL-60",
                "--note",
                "needs RAL-60",
            ],
        ),
    ] {
        let out = cli(&config, name, &args);
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let out = rally()
        .arg("--config")
        .arg(&config)
        .args(["session-start", "--team", "rally"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.starts_with("<rally_state team=\"rally\">"), "{text}");
    assert!(text.contains("- RAL-60: claimed (declared)"), "{text}");
    assert!(
        text.contains("- RAL-61 (team muster): in review (declared)"),
        "{text}"
    );
    assert!(
        text.contains("- RAL-61 (team muster): 1 open (declared)"),
        "{text}"
    );
    assert!(
        text.contains("team rally waits: waiting on &lt;the operator> (declared)"),
        "{text}"
    );
    assert!(
        text.contains("team muster waits on RAL-60: needs RAL-60"),
        "{text}"
    );
    assert!(text.trim_end().ends_with("</rally_state>"), "{text}");
}

/// An ed25519 key made by ssh-keygen in `dir`; returns its private key's path.
fn ssh_key(dir: &Path, name: &str) -> PathBuf {
    let private = dir.join(name);
    let status = Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-C", "test", "-f"])
        .arg(&private)
        .status()
        .unwrap();
    assert!(status.success());
    private
}

#[test]
fn serve_secure_refuses_a_binary_root_doesnt_own_and_gives_the_operators_steps() {
    let service = start();
    let key = ssh_key(service.dir.path(), "operator");
    let output = rally()
        .arg("--db")
        .arg(&service.db.url)
        .arg("--head-file")
        .arg(service.head_file())
        .args([
            "serve",
            "--bind",
            "127.0.0.1:0",
            "--secure",
            "--operator-key",
        ])
        .arg(key.with_extension("pub"))
        .arg("--state-dir")
        .arg(service.state_dir())
        .output()
        .unwrap();
    assert!(!output.status.success(), "it started");
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("--secure refused"), "{error}");
    assert!(
        error.contains("sudo install -o root -g root -m 0755"),
        "{error}"
    );
    assert!(error.contains("/etc/rally/operator.pub"), "{error}");

    // The key is only for --secure, and --secure needs the key.
    for args in [&["--operator-key", "x.pub"][..], &["--secure"][..]] {
        let output = rally()
            .args(["serve", "--bind", "127.0.0.1:0", "--state-dir", "x"])
            .args(args)
            .output()
            .unwrap();
        assert!(!output.status.success(), "{args:?}");
    }
}

#[test]
fn a_designation_is_refused_by_a_service_without_secure() {
    let service = start();
    let pairing = service.add("a1", false);
    let config = service.dir.path().join("client/config.json");
    assert!(pair(&config, &pairing.code()).status.success());
    let key = ssh_key(service.dir.path(), "operator");
    let out = rally()
        .arg("--config")
        .arg(&config)
        .args([
            "--as",
            "operator",
            "designate",
            "--watchman",
            "grand-photon",
            "--key",
        ])
        .arg(&key)
        .output()
        .unwrap();
    assert!(!out.status.success());
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(
        error.contains("rally-designation v1\nwatchman: grand-photon\nafter: 0:"),
        "{error}"
    );
    assert!(error.contains("--secure"), "{error}");

    let report = cli(&config, "x", &["designation"]);
    assert!(
        report.status.success(),
        "{}",
        String::from_utf8_lossy(&report.stderr)
    );
    let report: Value = serde_json::from_slice(&report.stdout).unwrap();
    assert!(report["watchman"].is_null());
    assert!(report["operator_key"].is_null());
    assert_eq!(
        report["records"].as_array().unwrap().len(),
        0,
        "nothing was recorded"
    );
}

/// RAL-278 end to end: in a repository with no remote, `rally head` names the commit, and the story
/// is submitted, verified and merged against commits that are really there, labelled as not
/// checked against GitHub.
#[test]
fn a_repository_not_on_github_submits_and_verifies_its_own_commits() {
    let service = start();
    let pairing = service.add("a1", false);
    let config = service.dir.path().join("client/config.json");
    assert!(pair(&config, &pairing.code()).status.success());
    let project = service.dir.path().join("my-app");
    std::fs::create_dir_all(&project).unwrap();
    let git = |args: &[&str]| -> String {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(&project)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };
    git(&["init", "-q", "-b", "main"]);
    git(&["commit", "-q", "--allow-empty", "-m", "one"]);
    git(&["switch", "-q", "-c", "app-1"]);
    git(&["commit", "-q", "--allow-empty", "-m", "APP-1: the work"]);
    let sha = git(&["rev-parse", "HEAD"]);
    let missing = "0123456789abcdef0123456789abcdef01234567";

    let run = |dir: &Path, name: &str, args: &[&str]| {
        let out = rally()
            .current_dir(dir)
            .arg("--config")
            .arg(&config)
            .args(["--as", name])
            .args(args)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        let error = String::from_utf8_lossy(&out.stderr).into_owned();
        (out.status.success(), text, error)
    };
    let ok = |name: &str, args: &[&str]| {
        let (ok, text, error) = run(&project, name, args);
        assert!(ok, "{args:?}: {error}");
        text
    };
    ok("team-1", &["new-story", "APP", "--title", "The work"]);
    ok("team-1", &["claim", "APP-1", "--team", "team-1"]);
    let head = ok("team-1", &["head"]);
    assert_eq!(head, format!("local:my-app@{sha}"));

    let submit = |evidence: &str| {
        let args = [
            "submit",
            "APP-1",
            "--team",
            "team-1",
            "--evidence",
            evidence,
        ];
        run(&project, "team-1", &args)
    };
    let (done, _, error) = submit(&format!("local:my-app@{missing}"));
    assert!(!done && error.contains("has no commit"), "{error}");
    let (done, text, error) = submit(&head);
    assert!(done, "{error}");
    // An empty commit has no work in it (RAL-365). This service keeps no diff, so the Watchman won't see.
    let said: Value = serde_json::from_str(&text).unwrap();
    let warning = said["diff"]["warning"].as_str().unwrap_or_default();
    assert!(
        warning.contains("no file against main. It's recorded. If your"),
        "{said}"
    );

    // Rally's own check says what it couldn't check.
    let mut outcome = Value::Null;
    for _ in 0..100 {
        let waiting: Value = serde_json::from_str(&ok("team-2", &["waiting"])).unwrap();
        outcome = waiting["waiting"][0]["evidence_check"]["outcome"].clone();
        if outcome.is_object() {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(outcome["checkable"], false, "{outcome}");
    assert_eq!(outcome["commit"], sha.as_str());
    let reason = outcome["reason"].as_str().unwrap();
    assert!(reason.contains("not checked against GitHub"), "{reason}");

    let verify = |dir: &Path, commit: &str| {
        let args = ["verify", "APP-1", "--commit", commit, "--note", "read it"];
        run(dir, "team-2", &args)
    };
    let (done, _, error) = verify(&project, missing);
    assert!(!done && error.contains("has no commit"), "{error}");
    let (done, _, error) = verify(service.dir.path(), &sha);
    assert!(
        !done && error.contains("run this in the project"),
        "{error}"
    );
    let (done, _, error) = verify(&project, &sha);
    assert!(done, "{error}");

    // Merged only once it's on the repository's own main.
    let merge = || {
        let args = ["merge", "APP-1", "--commit", &sha, "--ci-wait", "0"];
        run(&project, "team-1", &args)
    };
    let (done, _, error) = merge();
    assert!(!done && error.contains("main"), "{error}");
    git(&["switch", "-q", "main"]);
    git(&["merge", "-q", "--ff-only", "app-1"]);
    let (done, text, error) = merge();
    assert!(done, "{error}");
    let merged: Value = serde_json::from_str(&text).unwrap();
    assert!(
        merged.to_string().contains("in this local repository"),
        "{merged}"
    );
    let shown: Value = serde_json::from_str(&ok("me", &["show", "APP-1"])).unwrap();
    assert_eq!(shown["detail"]["state"], "verified");
}

/// RAL-366: what a Watchman on Qwen Code did on 2026-12-31. The evidence named an owner that was made
/// up, in a project that isn't on GitHub. `rally merge` refused a commit that was never merged, so it
/// added `--unconfirmed` and closed the rally. That's recorded, and said wherever the person looks.
#[test]
fn an_unconfirmed_merge_that_never_happened_says_so() {
    let with_checks = {
        let mut limits = GENEROUS.to_vec();
        limits.push("--merge-checks");
        limits
    };
    for (limits, marked) in [(with_checks, true), (GENEROUS.to_vec(), false)] {
        let service = start_with(&limits);
        let pairing = service.add("a1", false);
        let config = service.dir.path().join("client/config.json");
        assert!(pair(&config, &pairing.code()).status.success());
        let project = service.dir.path().join("app");
        std::fs::create_dir_all(&project).unwrap();
        // GitHub is never asked for a repository that was made up.
        let bin = service.dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        rally::script::write(
            bin.join("gh"),
            "#!/bin/sh\necho no-such-thing >&2\nexit 1\n",
        )
        .unwrap();
        let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(&project)
                .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}");
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        let tried = |name: &str, args: &[&str]| {
            rally()
                .current_dir(&project)
                .env("PATH", &path)
                .env("RALLY_HOME", service.dir.path().join("home"))
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("RALLY_ROSTER_FROM", "no-such-shim-for-tests")
                .arg("--config")
                .arg(&config)
                .args(["--as", name])
                .args(args)
                .output()
                .unwrap()
        };
        let errors = |out: &std::process::Output| String::from_utf8_lossy(&out.stderr).into_owned();
        let read = |name: &str, args: &[&str]| -> Value {
            let out = tried(name, args);
            assert!(out.status.success(), "{args:?}: {}", errors(&out));
            serde_json::from_slice(&out.stdout).unwrap()
        };

        git(&["init", "-q", "-b", "main"]);
        git(&["commit", "-q", "--allow-empty", "-m", "one"]);
        git(&["switch", "-q", "-c", "work"]);
        std::fs::write(project.join("hello.txt"), "hello\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "ABC-1: hello"]);
        let commit = git(&["rev-parse", "HEAD"]);
        git(&["switch", "-q", "main"]);

        let open = ["open-rally", "--name", "r", "--project", "ABC"];
        read("watchman", &open);
        read("watchman", &["new-story", "ABC", "--title", "hello"]);
        read("team-1", &["claim", "ABC-1", "--team", "team-1"]);
        let evidence = format!("owner/app@{commit}");
        let submit = [
            "submit",
            "ABC-1",
            "--team",
            "team-1",
            "--evidence",
            &evidence,
        ];
        read("team-1", &submit);
        let verify = ["verify", "ABC-1", "--commit", &commit, "--note", "read"];
        read("watchman", &verify);

        let merge = ["merge", "ABC-1", "--commit", &commit, "--on-behalf"];
        let merge = [&merge[..], &["--ci-wait", "0"]].concat();
        let refused = tried("watchman", &merge);
        assert!(!refused.status.success());
        let why = errors(&refused);
        assert!(
            why.trim().ends_with(&format!(
                "{commit} isn't on main, this project's default branch: merge it there first, then \
                 record it"
            )),
            "{why}"
        );

        let anyway = [&merge[..], &["--unconfirmed"]].concat();
        let said = read("watchman", &anyway);
        let mark = if marked {
            ", marked as not on main"
        } else {
            ""
        };
        assert_eq!(
            said["warning"],
            format!(
                "this commit isn't on main, so the work isn't merged. It's recorded{mark}. Merge \
                 it, then run `rally merge` again"
            )
        );
        let flag = "this commit wasn't on main when the merge was recorded";
        let shown = read("watchman", &["show", "ABC-1"]);
        let list = read("watchman", &["show"]);
        let digest = || {
            let state = service.dir.path().join("digest.json");
            let kept = json!({"lamplighter": {"head": 0, "seen_to": 0, "first_seen_ms": 1,
                                              "last_change_ms": 1}});
            std::fs::write(&state, kept.to_string()).unwrap();
            let args = [
                "digest",
                "--quiet",
                "1s",
                "--max",
                "1s",
                "--watchman",
                "lamplighter",
            ];
            let args = [&args[..], &["--report-only", "--state-file"]].concat();
            let out = tried(
                "lamplighter",
                &[&args[..], &[state.to_str().unwrap()]].concat(),
            );
            assert!(out.status.success(), "{}", errors(&out));
            String::from_utf8_lossy(&out.stdout).into_owned()
        };
        let told = "NOT MERGED? this commit wasn't on main when this was recorded";
        let close = ["close-rally", "--note", "done"];
        if !marked {
            // A service that doesn't take the mark isn't sent one, and only the writer is told.
            assert!(shown["detail"].get("not_on_default").is_none(), "{shown}");
            assert!(!digest().contains(told));
            assert!(
                read("watchman", &close)
                    .get("warning")
                    .is_none_or(|w| { !w.to_string().contains("recorded as merged") })
            );
            continue;
        }
        assert_eq!(shown["detail"]["not_on_default"], flag, "{shown}");
        assert_eq!(
            list["stories"]["ABC-1"]["not_on_default"]["said"], flag,
            "{list}"
        );
        let sent = digest();
        assert!(sent.contains(told), "{sent}");

        // The close names it first, and closes.
        let missing = format!(
            "recorded as merged, but not on main: ABC-1 ({}). Closing the rally anyway.",
            &commit[..7]
        );
        let out = tried("watchman", &close);
        assert!(out.status.success(), "{}", errors(&out));
        assert!(errors(&out).contains(&missing), "{}", errors(&out));
        let said: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert!(said["warning"].to_string().contains(&missing), "{said}");
        assert!(read("watchman", &["rallies"])["open"].is_null());

        // Merged but not recorded again: the close looks for itself, and has nothing to say.
        read("watchman", &open);
        read("watchman", &anyway);
        git(&["merge", "-q", "--ff-only", "work"]);
        let out = tried("watchman", &close);
        assert!(out.status.success() && !errors(&out).contains("not on main"));

        // Recorded again, with no way round needed: the mark is gone.
        let said = read("watchman", &merge);
        assert!(said.get("warning").is_none(), "{said}");
        assert_eq!(
            said["on_default_branch"]["on_default_branch"], true,
            "{said}"
        );
        let shown = read("watchman", &["show", "ABC-1"]);
        assert!(shown["detail"].get("not_on_default").is_none(), "{shown}");
    }
}

/// RAL-366: a merge's `not_on` is taken only with `--merge-checks`, which `/v1/whoami` says.
#[test]
fn a_merge_s_mark_is_kept_only_once_the_service_takes_it() {
    let merge = json!({"change": "merge", "story": "RAL-13", "commit": "a".repeat(40),
                       "unconfirmed": true, "not_on": "main"});
    for taken in [false, true] {
        let mut limits = GENEROUS.to_vec();
        if taken {
            limits.push("--merge-checks");
        }
        let service = start_with(&limits);
        let a1 = service.add("a1", false);
        let whoami = call(&a1, "GET", "/v1/whoami", None).body;
        let whoami: Value = serde_json::from_str(&whoami).unwrap();
        assert_eq!(whoami["merge_checks"], taken, "{whoami}");
        assert_eq!(ready(&a1).status, 200);
        let said = write(&a1, "rally", "declared", merge.clone());
        assert_eq!(said.status, if taken { 200 } else { 400 }, "{}", said.body);
        assert!(
            taken || said.body.contains("send it without one"),
            "{}",
            said.body
        );
    }
}

/// RAL-365: what Codex did on 2026-12-31. Its commit failed, so it submitted the commit its worktree
/// started from, with `--untested none`, and said it was done. That's recorded, and said to the agent
/// and wherever the Watchman looks; an amendment with the work in it clears it.
#[test]
fn a_submission_with_no_work_in_it_is_recorded_and_flagged() {
    let mut limits = GENEROUS.to_vec();
    limits.push("--submit-diffs");
    let service = start_with(&limits);
    let pairing = service.add("a1", false);
    let config = service.dir.path().join("client/config.json");
    assert!(pair(&config, &pairing.code()).status.success());
    let home = service.dir.path().join("home");
    let project = service.dir.path().join("app");
    let team = home.join("worktrees/app/team-1");
    std::fs::create_dir_all(&project).unwrap();
    let git = |dir: &Path, args: &[&str]| -> (bool, String) {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        (out.status.success(), text)
    };
    let done = |dir: &Path, args: &[&str]| {
        let (ok, text) = git(dir, args);
        assert!(ok, "git {args:?}");
        text
    };
    let tried = |dir: &Path, name: &str, args: &[&str]| {
        rally()
            .current_dir(dir)
            .env("RALLY_HOME", &home)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            // Nothing is ever sent from a test.
            .env("RALLY_ROSTER_FROM", "no-such-shim-for-tests")
            .arg("--config")
            .arg(&config)
            .args(["--as", name])
            .args(args)
            .output()
            .unwrap()
    };
    let run = |dir: &Path, name: &str, args: &[&str]| {
        let out = tried(dir, name, args);
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };
    let read = |dir: &Path, name: &str, args: &[&str]| -> Value {
        serde_json::from_str(&run(dir, name, args)).unwrap()
    };

    // One commit, and the team's worktree as `rally begin` makes it.
    done(&project, &["init", "-q", "-b", "main"]);
    std::fs::write(project.join("README"), "app\n").unwrap();
    done(&project, &["add", "."]);
    done(&project, &["commit", "-q", "-m", "one"]);
    let start = done(&project, &["rev-parse", "HEAD"]);
    std::fs::create_dir_all(team.parent().unwrap()).unwrap();
    let at = team.to_str().unwrap();
    done(
        &project,
        &["worktree", "add", "-q", "--force", "--detach", at, "HEAD"],
    );

    let title = "Add hello.txt. Done when: it is committed";
    run(
        &project,
        "watchman",
        &["new-story", "ABC", "--title", title],
    );
    run(&team, "team-1", &["claim", "ABC-1", "--team", "team-1"]);
    done(&team, &["switch", "-q", "-c", "team-1/ABC-1"]);
    std::fs::write(team.join("hello.txt"), "hello from team-1\n").unwrap();
    // Its sandbox kept Git from making this file; here it's there already, and the commit fails too.
    let lock = project.join(".git/worktrees/team-1/index.lock");
    std::fs::write(&lock, "").unwrap();
    assert!(!git(&team, &["add", "hello.txt"]).0);
    assert!(!git(&team, &["commit", "-q", "-m", "ABC-1: hello"]).0);

    let head = run(&team, "team-1", &["head", "--local"]);
    assert_eq!(head, format!("local:app@{start}"));
    let submit = |change: &str, evidence: &str| {
        let args = [
            change,
            "ABC-1",
            "--team",
            "team-1",
            "--evidence",
            evidence,
            "--untested",
            "none",
        ];
        read(&team, "team-1", &args)
    };
    let said = submit("submit", &head);
    assert_eq!(said["diff_recorded"], true, "{said}");
    assert_eq!(
        said["diff"]["warning"],
        "this commit has no work in it: it changes no file against its worktree's start. \
         It's recorded, and the Watchman will see this. If your commit failed, commit your work and run `rally amend`. \
         1 file in this folder isn't committed."
    );

    let flag = "this commit changes no file against its worktree's start";
    let waiting = read(&project, "watchman", &["waiting"]);
    assert_eq!(waiting["waiting"][0]["no_work"], flag, "{waiting}");
    let shown = read(&project, "watchman", &["show", "ABC-1"]);
    assert_eq!(shown["detail"]["state"], "in_review");
    assert_eq!(shown["detail"]["no_work"], flag, "{shown}");
    let list = read(&project, "watchman", &["show"]);
    assert_eq!(
        list["stories"]["ABC-1"]["evidence"]["no_work"], flag,
        "{list}"
    );
    // A pass that has had something to tell since long ago.
    let state = service.dir.path().join("digest.json");
    let kept =
        json!({"watchman": {"head": 0, "seen_to": 0, "first_seen_ms": 1, "last_change_ms": 1}});
    std::fs::write(&state, kept.to_string()).unwrap();
    let digest = |name: &str| {
        let state = state.to_str().unwrap();
        let args = [
            "digest",
            "--quiet",
            "1s",
            "--max",
            "1s",
            "--watchman",
            name,
            "--state-file",
            state,
            "--report-only",
        ];
        run(&project, name, &args)
    };
    let sent = digest("watchman");
    assert!(sent.contains(&format!("NO WORK? {flag}")), "{sent}");

    // The work is committed at last, and the amendment has nothing said of it.
    std::fs::remove_file(&lock).unwrap();
    done(&team, &["add", "hello.txt"]);
    done(&team, &["commit", "-q", "-m", "ABC-1: hello"]);
    let head = run(&team, "team-1", &["head", "--local"]);
    let said = submit("amend", &head);
    assert_eq!(said["diff"]["files"], 1, "{said}");
    assert!(said["diff"].get("warning").is_none(), "{said}");
    let waiting = read(&project, "watchman", &["waiting"]);
    assert!(waiting["waiting"][0].get("no_work").is_none(), "{waiting}");
    let shown = read(&project, "watchman", &["show", "ABC-1"]);
    assert!(shown["detail"].get("no_work").is_none(), "{shown}");
    assert!(!digest("watchman").contains("NO WORK?"));

    // Work that's merged before it's submitted isn't called no work.
    std::fs::write(team.join("more.txt"), "more\n").unwrap();
    done(&team, &["add", "more.txt"]);
    done(&team, &["commit", "-q", "-m", "ABC-1: more"]);
    let head = run(&team, "team-1", &["head", "--local"]);
    done(&project, &["merge", "-q", "--ff-only", "team-1/ABC-1"]);
    let said = submit("amend", &head);
    let already = "this commit is already on main: it adds nothing to it";
    let warning = said["diff"]["warning"].as_str().unwrap_or_default();
    assert!(
        warning.starts_with(&format!("{already}. It's recorded")),
        "{said}"
    );
    let waiting = read(&project, "watchman", &["waiting"]);
    assert_eq!(waiting["waiting"][0]["already_on"], already, "{waiting}");
    let shown = read(&project, "watchman", &["show", "ABC-1"]);
    assert_eq!(shown["detail"]["already_on"], already, "{shown}");
    assert!(shown["detail"].get("no_work").is_none(), "{shown}");
    let sent = digest("watchman");
    assert!(sent.contains(&format!("NOTHING NEW? {already}")), "{sent}");

    // The example a refusal gives is this project's own.
    let args = ["amend", "ABC-1", "--team", "team-1", "--evidence", "done"];
    let out = tried(&team, "team-1", &args);
    assert!(!out.status.success());
    let refusal = String::from_utf8_lossy(&out.stderr);
    assert!(
        refusal
            .trim()
            .ends_with("give what `rally head` prints, which is local:app@<full commit> here"),
        "{refusal}"
    );

    // Another team's way to it: it commits in a worktree of its own making, then submits the head of
    // its first one, where nothing is left uncommitted.
    let (first, second) = (
        home.join("worktrees/app/team-2"),
        project.with_file_name("second"),
    );
    for dir in [&first, &second] {
        let at = dir.to_str().unwrap();
        done(&project, &["worktree", "add", "-q", "--detach", at, "main"]);
    }
    let start = done(&project, &["rev-parse", "main"]);
    run(
        &project,
        "watchman",
        &["new-story", "ABC", "--title", title],
    );
    run(&first, "team-2", &["claim", "ABC-2", "--team", "team-2"]);
    std::fs::write(second.join("hello.txt"), "hello from team-2\n").unwrap();
    done(&second, &["add", "hello.txt"]);
    done(&second, &["commit", "-q", "-m", "ABC-2: hello"]);
    let head = run(&first, "team-2", &["head", "--local"]);
    assert_eq!(head, format!("local:app@{start}"));
    let args = ["submit", "ABC-2", "--team", "team-2", "--evidence", &head];
    let said = read(&first, "team-2", &args);
    let warning = said["diff"]["warning"].as_str().unwrap_or_default();
    assert!(warning.contains(&flag["this commit ".len()..]), "{said}");
    assert!(!warning.contains("in this folder"), "{said}");
    let shown = read(&project, "watchman", &["show", "ABC-2"]);
    assert_eq!(shown["detail"]["no_work"], flag, "{shown}");
}

/// RAL-277: in a project with no roadmap file, `rally next` picks from the ledger's own stories,
/// and a roadmap named by hand must still be there.
#[test]
fn next_picks_from_the_ledger_when_the_project_has_no_roadmap() {
    let service = start();
    let pairing = service.add("a1", false);
    let config = service.dir.path().join("client/config.json");
    assert!(pair(&config, &pairing.code()).status.success());
    let project = service.dir.path().join("project");
    std::fs::create_dir_all(&project).unwrap();
    let run = |args: &[&str]| {
        rally()
            .current_dir(&project)
            .arg("--config")
            .arg(&config)
            .args(["--as", "team-1"])
            .args(args)
            .output()
            .unwrap()
    };
    let ok = |args: &[&str]| -> Value {
        let out = run(args);
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    };
    ok(&["new-story", "WEB", "--title", "Another project's"]);
    ok(&["new-story", "APP", "--title", "The first"]);
    ok(&["new-story", "APP", "--title", "The second"]);
    let next = || ok(&["next", "--team", "team-1"]);

    // No rally open: every story, by prefix and number.
    let first = next();
    assert_eq!(first["next"]["story"], "APP-1", "{first}");
    assert_eq!(first["next"]["title"], "The first");
    assert!(first["roadmap"].is_null());
    assert_eq!(
        first["roadmap_from"],
        "the ledger's own stories: there's no docs/roadmap.md here"
    );
    assert!(first["roadmap_first"].is_null(), "{first}");
    assert_eq!(
        ok(&["next", "--team", "team-1", "--prefix", "WEB"])["next"]["story"],
        "WEB-1"
    );

    // A rally open: its projects only. An assigned story comes first.
    ok(&["open-rally", "--name", "r", "--project", "WEB"]);
    assert_eq!(next()["next"]["story"], "WEB-1");
    ok(&["assign", "APP-2", "--team", "team-1", "--note", "yours"]);
    let assigned = next();
    assert_eq!(assigned["next"]["story"], "APP-2");
    assert_eq!(assigned["next"]["title"], "The second");

    // The project's own prose, with no stories in it, is no roadmap either.
    std::fs::create_dir_all(project.join("docs")).unwrap();
    std::fs::write(
        project.join("docs/roadmap.md"),
        "# Plans\n\n- [ ] Dark mode\n",
    )
    .unwrap();
    assert_eq!(next()["next"]["story"], "APP-2");

    let out = run(&["next", "--team", "team-1", "--roadmap", "nowhere.md"]);
    assert!(!out.status.success());
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(error.contains("can't read nowhere.md"), "{error}");
}

/// RAL-56 end to end: a question to the operator holds the pick until the service's window
/// passes, the service measures the shelve by its own clock and window, and the answer, which
/// says where it came from, brings the story back first.
#[test]
fn a_question_to_the_operator_is_shelved_after_the_window_and_returns_on_an_answer() {
    let mut limits = GENEROUS.to_vec();
    limits.extend(["--operator-window", "2s"]);
    let service = start_with(&limits);
    let pairing = service.add("a1", false);
    let config = service.dir.path().join("client/config.json");
    assert!(pair(&config, &pairing.code()).status.success());
    let roadmap = service.dir.path().join("roadmap.md");
    std::fs::write(
        &roadmap,
        "- [x] **RAL-1: Done.**\n- [ ] **RAL-2: Needs the operator.**\n- [ ] **RAL-3: Next.**\n",
    )
    .unwrap();
    let run = |args: &[&str]| {
        let out = cli(&config, "rally", args);
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        let error = String::from_utf8_lossy(&out.stderr).into_owned();
        (out.status.success(), text, error)
    };
    let next = || {
        let (ok, text, error) = run(&[
            "next",
            "--team",
            "rally",
            "--roadmap",
            roadmap.to_str().unwrap(),
        ]);
        assert!(ok, "{error}");
        serde_json::from_str::<Value>(&text).unwrap()
    };
    assert_eq!(next()["next"]["story"], "RAL-2");
    assert_eq!(next()["operator_window_ms"], 2_000);

    let (ok, asked, error) = run(&[
        "block",
        "--team",
        "rally",
        "--story",
        "RAL-2",
        "--on-team",
        "operator",
        "--note",
        "may Rally read the token file?",
    ]);
    assert!(ok, "{error}");
    let blocker: Value = serde_json::from_str(&asked).unwrap();
    let blocker = blocker["recorded"].as_u64().unwrap().to_string();

    // Within the window: still the pick, and the service won't shelve it.
    let waiting = next();
    assert_eq!(waiting["next"]["story"], "RAL-2");
    assert_eq!(waiting["waiting_on_operator"][0]["shelve_due"], false);
    let (ok, _, error) = run(&["shelve", &blocker, "--team", "rally"]);
    assert!(!ok && error.contains("window hasn't passed"), "{error}");
    // Nor will it take a window the writer chose.
    let early = write(
        &pairing,
        "rally",
        "declared",
        json!({"change": "shelve", "blocker": blocker.parse::<u64>().unwrap(), "team": "rally",
               "window_ms": 1}),
    );
    assert_eq!(early.status, 409, "{}", early.body);
    assert!(
        early.body.contains("isn't the one the service keeps"),
        "{}",
        early.body
    );

    std::thread::sleep(std::time::Duration::from_millis(2_100));
    let due = next();
    assert_eq!(due["waiting_on_operator"][0]["shelve_due"], true);
    assert_eq!(due["after_shelving"]["story"], "RAL-3");
    let (ok, _, error) = run(&["shelve", &blocker, "--team", "rally"]);
    assert!(ok, "{error}");
    let shelved = next();
    assert_eq!(shelved["next"]["story"], "RAL-3");
    assert_eq!(shelved["shelved"][0]["story"], "RAL-2");
    assert_eq!(
        shelved["shelved"][0]["question"],
        "may Rally read the token file?"
    );

    // The answer says where it came from.
    let (ok, _, error) = run(&["unblock", &blocker, "--note", "yes"]);
    assert!(
        !ok && error.contains("where the answer came from"),
        "{error}"
    );
    let (ok, _, error) = run(&[
        "unblock",
        &blocker,
        "--note",
        "yes",
        "--relayed-by",
        "grand-photon",
    ]);
    assert!(ok, "{error}");
    let answered = next();
    assert_eq!(answered["next"]["story"], "RAL-2");
    assert_eq!(answered["shelved"][0]["answered"], true);
    let shown: Value =
        serde_json::from_str(&call(&pairing, "GET", "/v1/blockers/all", None).body).unwrap();
    assert_eq!(
        shown["blockers"][0]["closed"]["answer"],
        json!({"from": "relayed", "by": "grand-photon"})
    );
}

#[test]
fn the_service_keeps_the_times_agreed_with_the_operator() {
    let service = start();
    let pairing = service.add("a1", false);
    let whoami: Value =
        serde_json::from_str(&call(&pairing, "GET", "/v1/whoami", None).body).unwrap();
    assert_eq!(whoami["operator_window_ms"], 300_000);
    assert_eq!(whoami["operator_away_after"], 3);
    assert_eq!(whoami["operator_away_ms"], 3_600_000);
    // A question asked now can't be shelved for five minutes.
    let asked = write(
        &pairing,
        "rally",
        "declared",
        json!({"change": "block", "team": "rally", "story": "RAL-2", "on_team": "operator",
               "note": "may we?"}),
    );
    assert_eq!(asked.status, 200, "{}", asked.body);
    let shelve = write(
        &pairing,
        "rally",
        "declared",
        json!({"change": "shelve", "blocker": 1, "team": "rally"}),
    );
    assert_eq!(shelve.status, 409, "{}", shelve.body);
    assert!(
        shelve.body.contains("window hasn't passed"),
        "{}",
        shelve.body
    );
    // No machine can take the name on Rally's own records.
    let out = rally()
        .args(["add-machine", "rally", "--address", &service.address])
        .arg("--state-dir")
        .arg(service.state_dir())
        .arg("--out")
        .arg(service.dir.path().join("rally.pair"))
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("Rally's own records"));
}

/// Three shelves in a row with no answer put the operator away for the agreed time, recorded by
/// Rally as observed; nothing waiting on the operator is offered during it, and it's all asked
/// again after it.
#[test]
fn three_unanswered_shelves_put_the_operator_away_for_the_agreed_time() {
    let mut limits = GENEROUS.to_vec();
    limits.extend(["--operator-window", "1s", "--operator-away", "10s"]);
    let service = start_with(&limits);
    let pairing = service.add("a1", false);
    let config = service.dir.path().join("client/config.json");
    assert!(pair(&config, &pairing.code()).status.success());
    let roadmap = service.dir.path().join("roadmap.md");
    std::fs::write(
        &roadmap,
        "- [ ] **RAL-2: A.**\n- [ ] **RAL-3: B.**\n- [ ] **RAL-4: C.**\n- [ ] **RAL-5: D.**\n",
    )
    .unwrap();
    let next = || {
        let out = cli(
            &config,
            "rally",
            &[
                "next",
                "--team",
                "rally",
                "--roadmap",
                roadmap.to_str().unwrap(),
            ],
        );
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };
    let blockers = || -> Value {
        serde_json::from_str(&call(&pairing, "GET", "/v1/blockers/all", None).body).unwrap()
    };
    for story in ["RAL-2", "RAL-3", "RAL-4"] {
        let asked = write(
            &pairing,
            "rally",
            "declared",
            json!({"change": "block", "team": "rally", "story": story, "on_team": "operator",
                   "note": format!("may we do {story}?")}),
        );
        assert_eq!(asked.status, 200, "{}", asked.body);
    }
    // A shelve is refused until the window has passed: try until the service takes it, up to
    // 10 s, rather than sleeping past the window and hoping (RAL-159).
    let shelve = |blocker: u64| {
        let until = Instant::now() + Duration::from_secs(10);
        loop {
            let reply = write(
                &pairing,
                "rally",
                "declared",
                json!({"change": "shelve", "blocker": blocker, "team": "rally"}),
            );
            if reply.status == 200 {
                break;
            }
            assert!(Instant::now() < until, "never shelved: {}", reply.body);
            std::thread::sleep(Duration::from_millis(100));
        }
    };
    shelve(1);
    shelve(2);
    assert!(blockers()["operator_away"].is_null());
    assert_eq!(blockers()["unanswered_shelves"], json!([4, 5]));
    shelve(3);
    let away = blockers()["operator_away"].clone();
    assert_eq!(away["seq"], 7, "{away}");
    assert_eq!(away["shelves"], json!([4, 5, 6]));
    // Written by Rally itself, as observed.
    let records: Value =
        serde_json::from_str(&call(&pairing, "GET", "/v1/export?after=6", None).body).unwrap();
    let text = records["records"][0]["record"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    assert!(
        text.contains("\"kind\":\"observed\"") && text.contains("\"credential\":\"rally\""),
        "{records}"
    );

    // During the hour: RAL-5 is free, and nothing waiting on the operator is offered. The
    // window is 10 s; if the box stalled past it before this read, that's said, not misread.
    let until_ms = away["ends_at_ms"].as_i64().unwrap();
    let during = next();
    let read_by_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    assert!(
        read_by_ms < until_ms,
        "the away window closed before it could be read ({} ms late)",
        read_by_ms - until_ms
    );
    assert_eq!(during["next"]["story"], "RAL-5", "{during}");
    assert!(during["operator_away"]["until_ms"].is_i64());
    assert_eq!(during["shelved"].as_array().unwrap().len(), 3);

    // After it, the three are asked again, first in roadmap order: wait for the end, up to 30 s,
    // rather than sleeping past it (RAL-159).
    let deadline = Instant::now() + Duration::from_secs(30);
    let after = loop {
        let after = next();
        if after["operator_away"].is_null() {
            break after;
        }
        assert!(
            Instant::now() < deadline,
            "the away window never ended: {after}"
        );
        std::thread::sleep(Duration::from_millis(200));
    };
    assert_eq!(after["next"]["story"], "RAL-2");
    assert_eq!(after["waiting_on_operator"][0]["ask_again"], true);
    assert_eq!(blockers()["unanswered_shelves"], json!([]));
}

/// RAL-57: without the operator's key the service can't check designations, so it suggests
/// readers and says so; a suggestion is never the author's team.
#[test]
fn waiting_suggests_a_reader_from_another_team() {
    let service = start();
    let pairing = service.add("a1", false);
    for body in [
        json!({"change": "team_state", "team": "muster", "status": "available", "on_behalf": true}),
        json!({"change": "ready", "story": "RAL-60"}),
        json!({"change": "claim", "story": "RAL-60", "team": "rally"}),
        json!({"change": "submit", "story": "RAL-60", "team": "rally", "evidence": "rally@a"}),
    ] {
        let reply = write(&pairing, "rally", "declared", body);
        assert_eq!(reply.status, 200, "{}", reply.body);
    }
    let waiting: Value =
        serde_json::from_str(&call(&pairing, "GET", "/v1/waiting", None).body).unwrap();
    let row = &waiting["waiting"][0];
    assert_eq!(row["story"], "RAL-60");
    assert_eq!(
        row["suggested_reader"],
        json!({"team": "muster", "kind": "declared"})
    );
    assert!(
        waiting["readers"].as_str().unwrap().contains("can't check"),
        "{waiting}"
    );
    // A past state would be the wrong answer, so it's refused, not ignored.
    let past = call(&pairing, "GET", "/v1/waiting?as_of=1", None);
    assert_eq!(past.status, 400, "{}", past.body);
    assert!(past.body.contains("doesn't take as_of"));
}

/// RAL-22a: the service gives one brief, at its own clock, with every part labelled and aged.
#[test]
fn the_service_gives_a_new_watchman_one_brief() {
    let service = start();
    let pairing = service.add("a1", false);
    for body in [
        json!({"change": "team_state", "team": "rally", "status": "working"}),
        json!({"change": "ready", "story": "RAL-60"}),
        json!({"change": "claim", "story": "RAL-60", "team": "rally"}),
        json!({"change": "submit", "story": "RAL-60", "team": "rally", "evidence": "rally@a"}),
        json!({"change": "ready", "story": "RAL-61"}),
        json!({"change": "claim", "story": "RAL-61", "team": "rally"}),
        json!({"change": "block", "team": "rally", "story": "RAL-61", "on_team": "operator",
               "note": "which way?"}),
    ] {
        let reply = write(&pairing, "rally", "declared", body);
        assert_eq!(reply.status, 200, "{}", reply.body);
    }
    let reply = call(&pairing, "GET", "/v1/brief", None);
    assert_eq!(reply.status, 200, "{}", reply.body);
    let brief: Value = serde_json::from_str(&reply.body).unwrap();
    assert_eq!(brief["waiting"][0]["story"], "RAL-60", "{brief}");
    assert_eq!(brief["claims"][0]["story"], "RAL-61");
    assert_eq!(brief["claims"][0]["claimed_by"], "rally");
    assert_eq!(brief["teams"][0]["kind"], "declared");
    assert!(brief["teams"][0]["age_ms"].as_i64().unwrap() >= 0);
    assert_eq!(
        brief["operator"]["questions"][0]["holds_up"]["story"],
        "RAL-61"
    );
    assert!(
        brief["authority"]
            .as_str()
            .unwrap()
            .contains("confers no authority")
    );
    assert!(
        brief["standings_note"]
            .as_str()
            .unwrap()
            .contains("confers no authority")
    );
    assert_eq!(brief["grants"].as_array().unwrap().len(), 0);
    // The watchman's short brief (RAL-157) comes from the same route, scoped and bounded.
    let reply = call(&pairing, "GET", "/v1/brief?watchman=true", None);
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert!(reply.body.len() < 20_000, "{} bytes", reply.body.len());
    let short: Value = serde_json::from_str(&reply.body).unwrap();
    // RAL-166: what the CLI checks a watchman's brief by holds of the real one.
    assert!(
        rally::watchman_brief::from_service(short.clone()).is_ok(),
        "{short}"
    );
    assert_eq!(
        short["waiting_on_you"]["submissions"][0]["story"], "RAL-60",
        "{short}"
    );
    assert!(short["since_your_last_record"].is_object());
    assert!(
        short["authority"]
            .as_str()
            .unwrap()
            .contains("confers no authority")
    );
    // Without the operator's key the service can't check designations.
    assert!(brief["watchman"].is_null());
    assert!(
        brief["handover"]["note"]
            .as_str()
            .unwrap()
            .contains("no operator key")
    );
}

/// RAL-64: a grant and a hold go through the service as declared records, a relayed grant says
/// so, an ended hold leaves the brief, and the service refuses them as any other kind.
#[test]
fn holds_and_grants_are_declared_and_listed_until_ended() {
    let service = start();
    let pairing = service.add("a1", false);
    let grant = json!({"change": "standing", "standing": "grant", "team": "rally",
                       "scope": "merge in Castor-o7/rally", "note": "merge as you go",
                       "given": {"from": "relayed", "by": "fiery-snapper"}});
    let hold = json!({"change": "standing", "standing": "hold", "team": "rally",
                      "note": "no deploys", "releases": "the operator's word"});
    let refused = write(&pairing, "r", "verified", grant.clone());
    assert_eq!(refused.status, 403, "{}", refused.body);
    assert!(refused.body.contains("needs a Declared record"));
    assert_eq!(write(&pairing, "r", "declared", grant).status, 200);
    let reply = write(&pairing, "r", "declared", hold);
    assert_eq!(reply.status, 200, "{}", reply.body);
    let hold_seq: Value = serde_json::from_str(&reply.body).unwrap();
    let hold_seq = hold_seq["recorded"].as_u64().unwrap();

    let brief = || -> Value {
        serde_json::from_str(&call(&pairing, "GET", "/v1/brief", None).body).unwrap()
    };
    let before = brief();
    assert_eq!(before["grants"][0]["kind"], "declared", "{before}");
    assert_eq!(before["grants"][0]["given"]["from"], "relayed");
    assert_eq!(before["grants"][0]["given"]["by"], "fiery-snapper");
    assert_eq!(before["holds"][0]["releases"], "the operator's word");

    let end = json!({"change": "end_standing", "standing": hold_seq, "note": "released"});
    assert_eq!(write(&pairing, "r", "declared", end).status, 200);
    let after = brief();
    assert_eq!(after["holds_total"], 0, "{after}");
    assert_eq!(after["grants_total"], 1);
}

/// `rally next` reads every page of blockers at the first page's instant (RAL-56), and the
/// service judges a page at the `at_ms` it's given.
#[test]
fn next_reads_every_page_of_blockers_at_one_instant() {
    let service = start();
    let pairing = service.add("a1", false);
    let config = service.dir.path().join("client/config.json");
    assert!(pair(&config, &pairing.code()).status.success());
    // Over one page of blockers, with the question to the operator on the second.
    for n in 0..201 {
        let reply = write(
            &pairing,
            "r",
            "declared",
            json!({"change": "block", "team": "muster", "note": format!("waiting {n}")}),
        );
        assert_eq!(reply.status, 200, "{}", reply.body);
    }
    let asked = write(
        &pairing,
        "r",
        "declared",
        json!({"change": "block", "team": "rally", "story": "RAL-2", "on_team": "operator",
               "note": "may we?"}),
    );
    assert_eq!(asked.status, 200, "{}", asked.body);
    let page: Value = serde_json::from_str(
        &call(&pairing, "GET", "/v1/blockers/all?at_ms=5&after=200", None).body,
    )
    .unwrap();
    assert_eq!(page["now_ms"], 5);
    let question = page["blockers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|blocker| blocker["seq"] == 202)
        .unwrap();
    assert_eq!(question["question"]["window_from_ms"], question["at_ms"]);

    let roadmap = service.dir.path().join("roadmap.md");
    std::fs::write(&roadmap, "- [ ] **RAL-2: Needs the operator.**\n").unwrap();
    let out = cli(
        &config,
        "r",
        &[
            "next",
            "--team",
            "rally",
            "--roadmap",
            roadmap.to_str().unwrap(),
        ],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let next: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(next.get("incomplete").is_none(), "{next}");
    assert_eq!(next["next"]["story"], "RAL-2");
    assert_eq!(next["waiting_on_operator"][0]["blocker"], 202);
}

/// RAL-55: teams asking for a story number at once each get a different one, above every number
/// in the ledger and in the roadmap.
#[test]
fn new_story_numbers_are_never_handed_out_twice() {
    let service = start();
    let pairing = service.add("a1", false);
    let config = service.dir.path().join("client/config.json");
    assert!(pair(&config, &pairing.code()).status.success());
    let roadmap = service.dir.path().join("roadmap.md");
    // RAL-7 is written on the roadmap but not in the ledger yet.
    std::fs::write(&roadmap, "- [ ] **RAL-7: Written by hand.**\n").unwrap();
    assert_eq!(ready(&pairing).status, 200); // RAL-13
    let handles: Vec<_> = (0..6)
        .map(|n| {
            let config = config.clone();
            let roadmap = roadmap.clone();
            std::thread::spawn(move || {
                let title = format!("story {n}");
                let out = cli(
                    &config,
                    "r",
                    &[
                        "new-story",
                        "RAL",
                        "--title",
                        &title,
                        "--roadmap",
                        roadmap.to_str().unwrap(),
                    ],
                );
                assert!(
                    out.status.success(),
                    "{}",
                    String::from_utf8_lossy(&out.stderr)
                );
                let value: Value = serde_json::from_slice(&out.stdout).unwrap();
                value["story"].as_str().unwrap().to_owned()
            })
        })
        .collect();
    let mut stories: Vec<String> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    stories.sort_by_key(|id| id[4..].parse::<u64>().unwrap());
    assert_eq!(
        stories,
        ["RAL-14", "RAL-15", "RAL-16", "RAL-17", "RAL-18", "RAL-19"]
    );

    // Above the roadmap's numbers too.
    std::fs::write(&roadmap, "- [ ] **RAL-40: Written by hand.**\n").unwrap();
    let out = cli(
        &config,
        "r",
        &[
            "new-story",
            "RAL",
            "--title",
            "t",
            "--roadmap",
            roadmap.to_str().unwrap(),
        ],
    );
    let value: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(value["story"], "RAL-41");
    // RAL-68: it says it didn't read open pull requests, and why, rather than claiming it did.
    assert_eq!(value["open_pull_requests"]["checked"], false, "{value}");

    // Asked for a repository with a service that has no GitHub token: said so.
    let out = cli(
        &config,
        "r",
        &[
            "new-story",
            "RAL",
            "--title",
            "t",
            "--repo",
            "Castor-o7/rally",
            "--roadmap",
            "docs/no-such-roadmap.md",
        ],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let value: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(value["story"], "RAL-42");
    assert_eq!(value["open_pull_requests"]["checked"], false, "{value}");
    assert!(
        value["open_pull_requests"]["reason"]
            .as_str()
            .unwrap()
            .contains("no GitHub token"),
        "{value}"
    );
}

/// RAL-53: a designation bound to a credential must name one that's paired and can write.
#[test]
fn a_bound_designation_must_name_a_paired_credential_that_can_write() {
    let service = start();
    let a1 = service.add("a1", false);
    let _viewer = service.add("viewer", true);
    let designate = |credential: &str| {
        write(
            &a1,
            "operator",
            "declared",
            json!({"change": "designate", "watchman": "grand-photon", "credential": credential,
                   "after_seq": 0, "after_hash": "0".repeat(64), "key_fingerprint": "SHA256:x",
                   "signature": "-----BEGIN SSH SIGNATURE-----\nx\n-----END SSH SIGNATURE-----\n"}),
        )
    };
    let ghost = designate("a1-watchman");
    assert_eq!(ghost.status, 409, "{}", ghost.body);
    assert!(ghost.body.contains("isn't paired"), "{}", ghost.body);
    let viewer = designate("viewer");
    assert_eq!(viewer.status, 403, "{}", viewer.body);
    assert!(viewer.body.contains("read-only"), "{}", viewer.body);
    // A paired credential that can write passes this check, and goes on to the operator's key.
    let _watchman = service.add("a1-watchman", false);
    let keyless = designate("a1-watchman");
    assert_eq!(keyless.status, 409, "{}", keyless.body);
    assert!(keyless.body.contains("--secure"), "{}", keyless.body);
}

/// RAL-5: a submission's evidence is checked by Rally itself, recorded as observed beside the
/// evidence. Without a token, it says it wasn't checked, and evidence Rally can't read says why.
#[test]
fn submitted_evidence_is_checked_and_recorded_as_observed() {
    let service = start();
    let pairing = service.add("a1", false);
    let commit = "0123456789abcdef0123456789abcdef01234567";
    for (story, evidence) in [
        ("RAL-60", format!("Castor-o7/rally@{commit}")),
        ("RAL-61", "muster#34".to_owned()),
    ] {
        for body in [
            json!({"change": "ready", "story": story}),
            json!({"change": "claim", "story": story, "team": "rally"}),
            json!({"change": "submit", "story": story, "team": "rally", "evidence": evidence,
                   "untested": "the Windows build"}),
        ] {
            let reply = write(&pairing, "rally", "declared", body);
            assert_eq!(reply.status, 200, "{}", reply.body);
        }
    }
    // Waits, up to 30 s, for both checks, and fails saying so rather than carrying on (RAL-159).
    let until = Instant::now() + Duration::from_secs(30);
    let waiting = loop {
        let reply = call(&pairing, "GET", "/v1/waiting", None);
        assert_eq!(reply.status, 200, "waiting answered: {}", reply.body);
        let waiting: Value = serde_json::from_str(&reply.body).unwrap();
        let rows = waiting["waiting"].as_array().unwrap();
        if rows.iter().all(|row| !row["evidence_check"].is_null()) {
            break waiting;
        }
        assert!(
            Instant::now() < until,
            "both submissions weren't checked within 30 s: {waiting}"
        );
        std::thread::sleep(Duration::from_millis(100));
    };
    let rows = waiting["waiting"].as_array().unwrap();
    let checked = &rows[0]["evidence_check"];
    assert_eq!(checked["kind"], "observed", "{waiting}");
    assert_eq!(checked["outcome"]["checkable"], true);
    assert_eq!(checked["outcome"]["commit"], commit);
    assert!(
        checked["outcome"]["reason"]
            .as_str()
            .unwrap()
            .contains("no GitHub token")
    );
    assert_eq!(rows[0]["untested"], "the Windows build");
    let unreadable = &rows[1]["evidence_check"]["outcome"];
    assert_eq!(unreadable["checkable"], false, "{waiting}");
    assert!(
        unreadable["reason"]
            .as_str()
            .unwrap()
            .contains("owner/repo")
    );
    // Only Rally writes it.
    let forged = write(
        &pairing,
        "r",
        "observed",
        json!({"change": "evidence_check", "story": "RAL-60", "submit": 3,
               "outcome": {"checkable": true, "exists": true}}),
    );
    assert_eq!(forged.status, 403);
}

/// RAL-149: a submission whose check a stop cut short, and whose story moved on before the
/// service started again, is checked at the start, marked late; and only once, across restarts.
#[test]
fn a_check_a_stop_cut_short_is_made_late_at_the_start_whatever_the_story_became() {
    let mut service = start();
    let pairing = service.add("a1", false);
    let commit = "0123456789abcdef0123456789abcdef01234567";
    let evidence = format!("Castor-o7/rally@{commit}");
    // Checks have begun: RAL-80 is checked while the service runs.
    for body in [
        json!({"change": "ready", "story": "RAL-80"}),
        json!({"change": "claim", "story": "RAL-80", "team": "rally"}),
        json!({"change": "submit", "story": "RAL-80", "team": "rally", "evidence": evidence}),
    ] {
        assert_eq!(write(&pairing, "rally", "declared", body).status, 200);
    }
    let checks = |pairing: &Pairing| -> Vec<(String, u64, String)> {
        let reply = call(pairing, "GET", "/v1/export?after=0", None);
        // Any other answer fails here, saying what it was, not as a missing field further on.
        assert_eq!(reply.status, 200, "the export answered: {}", reply.body);
        let page: Value = serde_json::from_str(&reply.body).unwrap();
        page["records"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|row| {
                let record: Value = serde_json::from_str(row["record"].as_str()?).ok()?;
                let body = &record["body"];
                (body["change"] == "evidence_check").then(|| {
                    (
                        body["story"].as_str().unwrap().to_owned(),
                        body["submit"].as_u64().unwrap(),
                        body["outcome"]["reason"].as_str().unwrap_or("").to_owned(),
                    )
                })
            })
            .collect()
    };
    // Waits, up to 30 s, for at least `n` checks, and fails saying so if they don't come.
    let wait_for = |pairing: &Pairing, n: usize| {
        let until = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            let found = checks(pairing);
            if found.len() >= n {
                return found;
            }
            assert!(
                std::time::Instant::now() < until,
                "only {} of {n} evidence checks within 30 s: {found:?}",
                found.len()
            );
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    };
    assert_eq!(wait_for(&pairing, 1).len(), 1);

    // The service stops between RAL-81's submit and its check, and the story is verified while
    // it's down: written straight to the database, as nothing checks it then.
    stopped(&mut service);
    let direct = |name: &str, args: &[&str]| {
        let output = rally()
            .arg("--db")
            .arg(&service.db.url)
            .arg("--head-file")
            .arg(service.head_file())
            .args(["--credential", "local", "--as", name])
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    direct("r", &["ready", "RAL-81"]);
    direct("r", &["claim", "RAL-81", "--team", "rally"]);
    direct(
        "r",
        &[
            "submit",
            "RAL-81",
            "--team",
            "rally",
            "--evidence",
            &evidence,
            "--not-checkable",
        ],
    );
    direct(
        "w",
        &["verify", "RAL-81", "--commit", commit, "--note", "read it"],
    );

    service.restart_after_stop();
    let mut moved = pairing.clone();
    moved.address = service.address.clone();
    let found = wait_for(&moved, 2);
    assert_eq!(found.len(), 2, "{found:?}");
    let (story, submit, reason) = &found[1];
    assert_eq!(story, "RAL-81");
    assert_eq!(*submit, 7, "RAL-81's submit");
    assert!(
        reason.starts_with("checked late, after a service restart: by then the story was verified"),
        "{reason}"
    );

    // Nothing is checked twice: another restart queues nothing more. Its start queues anything
    // unchecked before it takes a new submission, so once RAL-82, submitted after it, is checked,
    // a second check of RAL-81 would have been recorded too, and none is.
    service.restart("-TERM");
    let mut moved = pairing.clone();
    moved.address = service.address.clone();
    for body in [
        json!({"change": "ready", "story": "RAL-82"}),
        json!({"change": "claim", "story": "RAL-82", "team": "rally"}),
        json!({"change": "submit", "story": "RAL-82", "team": "rally", "evidence": evidence}),
    ] {
        assert_eq!(write(&moved, "rally", "declared", body).status, 200);
    }
    let found = wait_for(&moved, 3);
    let stories: Vec<&str> = found.iter().map(|(story, _, _)| story.as_str()).collect();
    assert_eq!(stories, ["RAL-80", "RAL-81", "RAL-82"], "{found:?}");
}

/// RAL-28: a past moment, as `rally past` and the viewer show it, is a replay of the ledger's own
/// records to that moment, and what was corrected since is shown apart, labelled later.
#[test]
fn a_past_moment_matches_a_replay_to_it_and_shows_later_corrections_as_later() {
    let service = start();
    let a1 = service.add("a1", false);
    let config = service.dir.path().join("client/config.json");
    assert!(pair(&config, &a1.code()).status.success());
    let writes = [
        json!({"change": "ready", "story": "RAL-13"}), // 1
        json!({"change": "claim", "story": "RAL-13", "team": "rally"}), // 2
        json!({"change": "team_state", "team": "rally", "status": "working", "story": "RAL-13"}), // 3
        json!({"change": "block", "team": "rally", "story": "RAL-13", "on_team": "muster",
               "note": "waits on muster"}), // 4: the moment
        json!({"change": "unblock", "blocker": 4, "note": "muster answered"}), // 5
        json!({"change": "correct", "story": "RAL-13", "corrects": 2, "note": "claimed late"}), // 6
        json!({"change": "annotate", "corrects": 3, "team": "rally", "note": "was idle"}), // 7
        json!({"change": "ready", "story": "RAL-14"}),                         // 8
        json!({"change": "correct", "story": "RAL-14", "corrects": 8, "note": "after the moment"}), // 9
        json!({"change": "release", "story": "RAL-13", "team": "rally"}), // 10
    ];
    for body in writes {
        let reply = write(&a1, "rally", "declared", body);
        assert_eq!(reply.status, 200, "{}", reply.body);
    }
    let moment = 4;

    let out = cli(&config, "someone", &["past", &moment.to_string()]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let past: Value = serde_json::from_slice(&out.stdout).unwrap();

    // The replay to compare with: the ledger's own records, exported, up to the moment.
    let export: Value = serde_json::from_str(&call(&a1, "GET", "/v1/export", None).body).unwrap();
    let records: Vec<rally::record::Record> = export["records"]
        .as_array()
        .unwrap()
        .iter()
        .take(moment)
        .map(|entry| rally::record::Record::parse(entry["record"].as_str().unwrap()).unwrap())
        .collect();
    let then = rally::ledger::Ledger::replay(&records).unwrap();
    let page = rally::views::Page::default();
    let stories = rally::views::stories(&then, None, &page).unwrap();
    let teams = rally::views::teams(&then, None, &page).unwrap();
    let blockers = rally::views::blockers_at(&then, false, &page, then.last_at_ms()).unwrap();
    assert_eq!(past["as_of"], moment);
    assert_eq!(past["as_of_at_ms"], then.last_at_ms());
    assert_eq!(past["now"], 10);
    assert_eq!(past["stories"], stories["stories"]);
    assert_eq!(past["teams"], teams["teams"]);
    assert_eq!(past["blockers"], blockers["blockers"]);
    // As it stood then: claimed, with the blocker open, and RAL-14 not yet recorded.
    assert_eq!(past["stories"]["RAL-13"]["state"], "claimed");
    assert!(past["stories"].get("RAL-14").is_none());
    assert_eq!(past["blockers"].as_array().unwrap().len(), 1);
    // RAL-13's history then holds no word of the later correction.
    let history = past["stories"]["RAL-13"].get("history");
    assert!(history.is_none() || !history.unwrap().to_string().contains("claimed late"));

    // Later: the correction of record 2 and the annotation of record 3, in record order, and not
    // the correction of record 8, which came after the moment.
    let later = past["corrections"].as_array().unwrap();
    let seqs: Vec<u64> = later.iter().map(|c| c["seq"].as_u64().unwrap()).collect();
    assert_eq!(seqs, [6, 7]);
    assert!(later.iter().all(|c| c["later"] == true));
    assert_eq!(later[0]["story"], "RAL-13");
    assert_eq!(later[0]["corrects"], 2);
    assert_eq!(later[0]["note"], "claimed late");
    assert_eq!(later[1]["team"], "rally");
    assert_eq!(later[1]["corrects"], 3);
    assert_eq!(past["untrusted_text"], rally::views::UNTRUSTED_TEXT);

    // Each moment from the first record to the last matches its own replay too.
    let all: Vec<rally::record::Record> = export["records"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| rally::record::Record::parse(entry["record"].as_str().unwrap()).unwrap())
        .collect();
    for seq in 1..=all.len() {
        let out = cli(&config, "someone", &["past", &seq.to_string()]);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let past: Value = serde_json::from_slice(&out.stdout).unwrap();
        let then = rally::ledger::Ledger::replay(&all[..seq]).unwrap();
        assert_eq!(
            past["stories"],
            rally::views::stories(&then, None, &page).unwrap()["stories"],
            "{seq}"
        );
        assert_eq!(
            past["teams"],
            rally::views::teams(&then, None, &page).unwrap()["teams"],
            "{seq}"
        );
    }

    // The service's route refuses a past state of its own, and needs to know since when.
    assert_eq!(
        call(&a1, "GET", "/v1/corrections?since=4&as_of=4", None).status,
        400
    );
    assert_eq!(call(&a1, "GET", "/v1/corrections", None).status, 400);
    let out = cli(&config, "someone", &["past", "0"]);
    assert!(!out.status.success());
}

/// RAL-146: the operator's inbox through the service: any team adds an item, `rally inbox` lists
/// it with the open question to the operator, urgent first, and `rally inbox done` closes each as
/// it should, at a terminal; a client can't file one as observed, and the reads need a token.
#[test]
fn the_operators_inbox_works_end_to_end_through_the_service() {
    let service = start();
    let pairing = service.add("a1", false);
    let config = service.dir.path().join("client/config.json");
    assert!(pair(&config, &pairing.code()).status.success());
    let run = |name: &str, args: &[&str]| {
        let output = cli(&config, name, args);
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    run(
        "ral-team",
        &[
            "block",
            "--team",
            "ral",
            "--on-team",
            "operator",
            "--note",
            "may we?",
        ],
    );
    run(
        "ral-team",
        &[
            "inbox",
            "add",
            "--team",
            "ral",
            "--action",
            "--urgent",
            "--note",
            "a sudo step",
            "--ask",
            "sudo systemctl restart rally",
            "--story",
            "RAL-146",
        ],
    );
    let inbox = run("anyone", &["inbox"]);
    assert_eq!(inbox["open"], 2, "{inbox}");
    assert_eq!(inbox["urgent"], 1);
    assert_eq!(inbox["items"][0]["note"], "a sudo step");
    assert_eq!(inbox["items"][0]["holds_up"]["story"], "RAL-146");
    assert_eq!(inbox["items"][0]["raised_by"]["credential"], "a1");
    assert_eq!(inbox["items"][1]["from"], "question");
    let item = inbox["items"][0]["seq"].as_u64().unwrap().to_string();
    let question = inbox["items"][1]["seq"].as_u64().unwrap().to_string();

    // Secret-looking text is refused before it's written.
    let leaked = cli(
        &config,
        "ral-team",
        &[
            "inbox",
            "add",
            "--team",
            "ral",
            "--notice",
            "--note",
            &format!("the token is ghp_{}", "a".repeat(36)),
        ],
    );
    assert!(!leaked.status.success());
    // Only Rally files an item as observed.
    let observed = write(
        &pairing,
        "x",
        "observed",
        json!({"change": "operator_item", "item": "action", "team": "ral", "note": "x"}),
    );
    assert_eq!(observed.status, 403);
    // The reads need a token, as every route does.
    let mut wrong = service.wrong_token();
    wrong.token = "not-a-real-token".into();
    assert_eq!(call(&wrong, "GET", "/v1/inbox", None).status, 401);
    assert_eq!(call(&wrong, "GET", "/v1/inbox/all", None).status, 401);

    run("josh", &["inbox", "done", &item, "--note", "restarted"]);
    run("josh", &["inbox", "done", &question, "--note", "yes"]);
    let refused = cli(&config, "josh", &["inbox", "done", &item]);
    assert!(!refused.status.success(), "closed already");
    assert_eq!(run("anyone", &["inbox"])["open"], 0);
    let all = run("anyone", &["inbox", "--all"]);
    let closed = all["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["seq"] == item.parse::<u64>().unwrap())
        .unwrap();
    assert_eq!(closed["closed"]["via"], "terminal", "{all}");
    assert_eq!(closed["closed"]["by"], "josh");
    let answered = all["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["seq"] == question.parse::<u64>().unwrap())
        .unwrap();
    assert_eq!(answered["closed"]["answer"]["from"], "direct", "{all}");
}

/// How a stand-in GitHub treats the service's token (RAL-153).
#[derive(Clone, Debug, PartialEq)]
enum Token {
    /// Every request: 401 "Bad credentials".
    Refused,
    /// Taken, with `GitHub-Authentication-Token-Expiration` set to this when given.
    Taken(Option<String>),
}

/// A stand-in GitHub on this machine for the whole service (RAL-153), which the service is pointed
/// at with RALLY_TEST_GITHUB_BASE, as only a debug build allows. Each request is answered from
/// `token` and `checks_refused` as they stand when it comes.
struct StandIn {
    base: String,
    token: std::sync::Arc<std::sync::Mutex<Token>>,
    /// Check runs refused for want of the Checks permission, as a fine-grained token's are on a
    /// private repository (RAL-147).
    checks_refused: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Workflow runs readable, as with a fine-grained token's Actions: read (RAL-228); refused
    /// for want of access otherwise.
    actions_readable: std::sync::Arc<std::sync::atomic::AtomicBool>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl StandIn {
    fn start(token: Token) -> Self {
        use std::sync::atomic::Ordering;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let token = std::sync::Arc::new(std::sync::Mutex::new(token));
        let checks_refused = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let actions_readable = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (mode, refused, stopping) = (token.clone(), checks_refused.clone(), stop.clone());
        let actions = actions_readable.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                if stopping.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(mut stream) = stream else { continue };
                let (mode, refused, actions) = (mode.clone(), refused.clone(), actions.clone());
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut line = String::new();
                    if reader.read_line(&mut line).is_err() {
                        return;
                    }
                    let path = line.split_whitespace().nth(1).unwrap_or("").to_owned();
                    loop {
                        let mut header = String::new();
                        if reader.read_line(&mut header).unwrap_or(0) == 0
                            || header.trim().is_empty()
                        {
                            break;
                        }
                    }
                    let token = mode.lock().unwrap().clone();
                    let (status, body, expiry) = match token {
                        Token::Refused => {
                            (401, r#"{"message":"Bad credentials"}"#.to_owned(), None)
                        }
                        Token::Taken(expiry) => {
                            let (status, body) = if path.ends_with("/pulls") {
                                (200, "[]".to_owned())
                            } else if path.contains("/actions/runs") {
                                if actions.load(Ordering::SeqCst) {
                                    (
                                        200,
                                        r#"{"total_count":1,"workflow_runs":[{"status":"completed","conclusion":"success"}]}"#
                                            .to_owned(),
                                    )
                                } else {
                                    (
                                        403,
                                        r#"{"message":"Resource not accessible by personal access token"}"#
                                            .to_owned(),
                                    )
                                }
                            } else if path.contains("/check-runs") {
                                if refused.load(Ordering::SeqCst) {
                                    (
                                        403,
                                        r#"{"message":"Resource not accessible by personal access token"}"#
                                            .to_owned(),
                                    )
                                } else {
                                    (
                                        200,
                                        r#"{"check_runs":[{"status":"completed","conclusion":"success"}]}"#
                                            .to_owned(),
                                    )
                                }
                            } else if path.ends_with("/status") {
                                (200, r#"{"state":"pending","statuses":[]}"#.to_owned())
                            } else {
                                (200, r#"{"commit":{"message":"the work"}}"#.to_owned())
                            };
                            (status, body, expiry)
                        }
                    };
                    let expiry = expiry
                        .map(|at| format!("GitHub-Authentication-Token-Expiration: {at}\r\n"))
                        .unwrap_or_default();
                    let _ = write!(
                        stream,
                        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\n{expiry}\
                         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                });
            }
        });
        StandIn {
            base,
            token,
            checks_refused,
            actions_readable,
            stop,
        }
    }

    fn set(&self, token: Token) {
        *self.token.lock().unwrap() = token;
    }
}

impl Drop for StandIn {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        let _ = std::net::TcpStream::connect(self.base.trim_start_matches("http://"));
    }
}

/// GitHub's expiry text for `days` and an hour from now, in UTC, as `YYYY-MM-DD HH:MM:SS UTC`.
fn expiring_in(days: u32) -> String {
    let out = Command::new("date")
        .args([
            "-u",
            "-d",
            &format!("+{days} days 1 hour"),
            "+%Y-%m-%d %H:%M:%S UTC",
        ])
        .output()
        .unwrap();
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

/// The service against `github`, with a token, checking again every second; `before` writes to
/// its ledger straight to the database before it starts, as a stop would leave it (RAL-153).
fn start_against(github: &StandIn, before: impl FnOnce(&Database, &Path)) -> Service<'static> {
    let dir = tempfile::tempdir().unwrap();
    let db = scratch_pg::shared().database();
    before(&db, dir.path());
    let token_file = dir.path().join("github-token");
    std::fs::write(&token_file, "test-token-not-real\n").unwrap();
    let mut limits: Vec<String> = GENEROUS.iter().map(|s| (*s).to_owned()).collect();
    limits.extend([
        "--evidence-poll".into(),
        "1s".into(),
        "--evidence-ci-wait".into(),
        "1m".into(),
    ]);
    limits.push("--github-token-file".into());
    limits.push(token_file.display().to_string());
    let mut child = rally()
        .arg("--db")
        .arg(&db.url)
        .arg("--head-file")
        .arg(dir.path().join("ledger.head"))
        .args(["serve", "--bind", "127.0.0.1:0"])
        .args(&limits)
        .arg("--state-dir")
        .arg(dir.path().join("state"))
        .env("RALLY_TEST_GITHUB_BASE", &github.base)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let started: Value = serde_json::from_str(&line).unwrap();
    let address = started["listening"].as_str().unwrap().to_owned();
    for _ in 0..600 {
        if std::net::TcpStream::connect(&address).is_ok() {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Service {
        child,
        db,
        dir,
        address,
        fingerprint: started["fingerprint"].as_str().unwrap().to_owned(),
        limits,
    }
}

const STAND_IN_COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

/// Readies, claims and submits `story` with evidence the stand-in answers for.
fn submitted(pairing: &Pairing, story: &str) {
    let evidence = format!("Castor-o7/rally@{STAND_IN_COMMIT}");
    for body in [
        json!({"change": "ready", "story": story}),
        json!({"change": "claim", "story": story, "team": "rally"}),
        json!({"change": "submit", "story": story, "team": "rally", "evidence": evidence}),
    ] {
        let reply = write(pairing, "rally", "declared", body);
        assert_eq!(reply.status, 200, "{}", reply.body);
    }
}

/// The operator's inbox, every item, open and closed.
fn whole_inbox(pairing: &Pairing) -> Vec<Value> {
    let reply = call(pairing, "GET", "/v1/inbox/all", None);
    let inbox: Value = serde_json::from_str(&reply.body).unwrap();
    inbox["items"].as_array().cloned().unwrap_or_default()
}

/// Waits up to 20 s for `test` to hold of the whole inbox, and gives it back.
fn inbox_until(pairing: &Pairing, test: impl Fn(&[Value]) -> bool) -> Vec<Value> {
    let until = Instant::now() + Duration::from_secs(20);
    loop {
        let items = whole_inbox(pairing);
        if test(&items) || Instant::now() >= until {
            return items;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// The evidence checks recorded so far, by story.
fn evidence_checks(pairing: &Pairing) -> Vec<Value> {
    let reply = call(pairing, "GET", "/v1/waiting", None);
    let waiting: Value = serde_json::from_str(&reply.body).unwrap();
    waiting["waiting"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|row| row["evidence_check"].is_object())
        .cloned()
        .collect()
}

/// RAL-153: a token GitHub refuses (401) files exactly one urgent item in the operator's inbox,
/// however many checks meet the refusal and however often each is tried again, and Rally closes
/// it itself, observed, once a read passes.
#[test]
fn a_refused_token_files_one_inbox_item_and_closes_it_itself() {
    let github = StandIn::start(Token::Refused);
    let service = start_against(&github, |_, _| {});
    let pairing = service.add("a1", false);
    for story in ["RAL-90", "RAL-91", "RAL-92"] {
        submitted(&pairing, story);
    }
    let filed = inbox_until(&pairing, |items| !items.is_empty());
    assert_eq!(filed.len(), 1, "{filed:?}");
    let item = &filed[0];
    assert_eq!(item["kind"], "observed", "{item}");
    assert_eq!(item["urgent"], true);
    assert_eq!(item["holds_up"], "service");
    assert!(
        item["note"]
            .as_str()
            .unwrap()
            .starts_with("Rally's GitHub token was refused")
            && item["note"].as_str().unwrap().contains("Bad credentials"),
        "{item}"
    );
    // Three checks, each tried again every second, still one item.
    std::thread::sleep(Duration::from_secs(4));
    assert_eq!(whole_inbox(&pairing).len(), 1);

    // GitHub takes the token again: the next read closes it, Rally's own word.
    github.set(Token::Taken(None));
    let closed = inbox_until(&pairing, |items| {
        items.iter().all(|i| !i["closed"].is_null())
    });
    assert_eq!(closed.len(), 1, "{closed:?}");
    assert_eq!(closed[0]["closed"]["kind"], "observed", "{closed:?}");
    assert!(closed[0]["closed"]["via"].is_null());
    let open: Value = serde_json::from_str(&call(&pairing, "GET", "/v1/inbox", None).body).unwrap();
    assert_eq!(open["open"], 0);
}

/// RAL-153 for RAL-149: submissions a stop left unchecked are all checked at the start; meeting a
/// refused token together, they file one item, not one each.
#[test]
fn checks_made_at_the_start_meeting_a_refused_token_file_one_item() {
    let github = StandIn::start(Token::Refused);
    let service = start_against(&github, |db, dir| {
        let direct = |args: &[&str]| {
            let output = rally()
                .arg("--db")
                .arg(&db.url)
                .arg("--head-file")
                .arg(dir.join("ledger.head"))
                .args(["--credential", "local", "--as", "r"])
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        let evidence = format!("Castor-o7/rally@{STAND_IN_COMMIT}");
        for n in 100..110 {
            let story = format!("RAL-{n}");
            direct(&["ready", &story]);
            direct(&["claim", &story, "--team", "rally"]);
            direct(&["submit", &story, "--team", "rally", "--evidence", &evidence]);
        }
    });
    let pairing = service.add("a1", false);
    let filed = inbox_until(&pairing, |items| !items.is_empty());
    assert_eq!(filed.len(), 1, "{filed:?}");
    std::thread::sleep(Duration::from_secs(3));
    let items = whole_inbox(&pairing);
    assert_eq!(
        items.len(),
        1,
        "ten checks at the start, one item: {items:?}"
    );
    assert!(
        items[0]["note"]
            .as_str()
            .unwrap()
            .starts_with("Rally's GitHub token was refused")
    );
}

/// RAL-153: the check-runs 403 a fine-grained token gets on a private repository (RAL-147) is a
/// missing permission, not a refused token, so the check is recorded and nothing is filed.
#[test]
fn unreadable_check_runs_file_nothing_in_the_inbox() {
    let github = StandIn::start(Token::Taken(None));
    github
        .checks_refused
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let service = start_against(&github, |_, _| {});
    let pairing = service.add("a1", false);
    submitted(&pairing, "RAL-93");
    let until = Instant::now() + Duration::from_secs(20);
    let mut checks = Vec::new();
    while checks.is_empty() && Instant::now() < until {
        checks = evidence_checks(&pairing);
        std::thread::sleep(Duration::from_millis(200));
    }
    assert_eq!(checks.len(), 1, "never checked");
    let reason = checks[0]["evidence_check"]["outcome"]["reason"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    assert!(reason.contains("check runs can't be read"), "{reason}");
    // RAL-228: it names what the token lacks.
    assert!(reason.contains("Actions: read permission"), "{reason}");
    std::thread::sleep(Duration::from_secs(2));
    assert!(
        whole_inbox(&pairing).is_empty(),
        "{:?}",
        whole_inbox(&pairing)
    );
}

/// RAL-153: a token GitHub says expires within 7 days files one urgent item, however many checks
/// see it.
#[test]
fn a_token_expiring_within_a_week_files_one_item() {
    let github = StandIn::start(Token::Taken(Some(expiring_in(3))));
    let service = start_against(&github, |_, _| {});
    let pairing = service.add("a1", false);
    for story in ["RAL-94", "RAL-95", "RAL-96"] {
        submitted(&pairing, story);
    }
    let filed = inbox_until(&pairing, |items| !items.is_empty());
    assert_eq!(filed.len(), 1, "{filed:?}");
    let note = filed[0]["note"].as_str().unwrap();
    assert!(
        note.starts_with("Rally's GitHub token expires in 3 days"),
        "{note}"
    );
    assert_eq!(filed[0]["kind"], "observed");
    assert_eq!(filed[0]["urgent"], true);
    // Every check saw it: still one.
    let until = Instant::now() + Duration::from_secs(20);
    while evidence_checks(&pairing).len() < 3 && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(200));
    }
    assert_eq!(whole_inbox(&pairing).len(), 1);
}

/// RAL-156: the service says which code it runs, at its start and in /v1/whoami, and a route it
/// doesn't have comes back as a service without it, not a bare refusal.
#[test]
fn the_service_says_what_it_is() {
    let service = start();
    let pairing = service.add("a1", false);
    let who: Value = serde_json::from_str(&call(&pairing, "GET", "/v1/whoami", None).body).unwrap();
    assert!(who.get("commit").is_some(), "{who}");
    assert_eq!(who["commit"].as_str(), rally::commit(), "{who}");
    let reply = call(&pairing, "GET", "/v1/nope", None);
    assert_eq!(reply.status, 404);
    let older = reply.older_than.unwrap();
    assert!(older.starts_with("the service has no /v1/nope"), "{older}");
    // A 404 that isn't a missing route stays what it was.
    let story = call(&pairing, "GET", "/v1/stories/RAL-999", None);
    assert_eq!(story.status, 404);
    assert!(story.older_than.is_none());
    // `rally --version` names the commit, or says plainly there's none.
    let version = rally().arg("--version").output().unwrap();
    let version = String::from_utf8_lossy(&version.stdout).into_owned();
    match rally::commit() {
        Some(commit) => assert!(version.contains(commit), "{version}"),
        None => assert!(version.contains("no commit"), "{version}"),
    }
}

/// RAL-154: the digest loop is started, refused a second copy, restarted and stopped by its pid
/// file, with no pattern search; a restart after it died unasked says so in digest.log.
#[test]
fn the_digest_loop_is_started_restarted_and_stopped_by_its_pid_file() {
    let service = start();
    let pairing = service.add("a1", false);
    let config = service.dir.path().join("client/config.json");
    assert!(pair(&config, &pairing.code()).status.success());
    let pid_file = service.dir.path().join("client/digest.pid");
    let log = service.dir.path().join("client/digest.log");
    let digest = |args: &[&str]| {
        let output = rally()
            .arg("--config")
            .arg(&config)
            // Nothing is ever sent from a test.
            .env("RALLY_ROSTER_FROM", "no-such-shim-for-tests")
            .arg("digest")
            .args(args)
            .output()
            .unwrap();
        (
            output.status.success(),
            String::from_utf8_lossy(&output.stdout).into_owned(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )
    };
    let held = || -> u64 {
        let value: Value =
            serde_json::from_str(&std::fs::read_to_string(&pid_file).unwrap()).unwrap();
        value["pid"].as_u64().unwrap()
    };
    let alive = |pid: u64| {
        Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stderr(Stdio::null())
            .status()
            .unwrap()
            .success()
    };
    let settings = [
        "--quiet",
        "1s",
        "--max",
        "1s",
        "--every",
        "1s",
        "--watchman",
        "w",
    ];

    let (ok, out, err) = digest(&[&settings[..], &["--background"]].concat());
    assert!(ok, "{out}{err}");
    let first = held();
    assert!(alive(first));

    // A second, in the background or not, is refused while the first holds the file.
    let (ok, _, err) = digest(&[&settings[..], &["--background"]].concat());
    assert!(!ok && err.contains("already runs"), "{err}");
    let (ok, _, err) = digest(&settings);
    assert!(!ok && err.contains("already runs"), "{err}");
    assert!(alive(first));

    // Restarted with the settings it remembers: the old one is gone, a new one holds the file.
    let (ok, out, err) = digest(&["--restart"]);
    assert!(ok, "{out}{err}");
    let second = held();
    assert_ne!(second, first);
    assert!(!alive(first) && alive(second));
    let text = std::fs::read_to_string(&log).unwrap();
    assert!(
        text.contains(&format!(
            "--restart: stopped the digest, process {first}, as asked"
        )),
        "{text}"
    );

    // It dies unasked; the restart says so in the log.
    assert!(
        Command::new("kill")
            .args(["-KILL", &second.to_string()])
            .status()
            .unwrap()
            .success()
    );
    for _ in 0..50 {
        if !alive(second) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let (ok, out, err) = digest(&["--restart"]);
    assert!(ok, "{out}{err}");
    let third = held();
    let text = std::fs::read_to_string(&log).unwrap();
    assert!(
        text.contains(&format!("as process {second} ended without saying why")),
        "{text}"
    );

    // Stopped: the process is gone and so is the file.
    let (ok, out, err) = digest(&["--stop"]);
    assert!(ok, "{out}{err}");
    assert!(
        out.contains(&format!("stopped the digest, process {third}")),
        "{out}"
    );
    assert!(!alive(third));
    assert!(!pid_file.exists());
    let (ok, out, _) = digest(&["--stop"]);
    assert!(ok && out.contains("no digest was running"), "{out}");
}

/// RAL-157: `rally batch start` takes cars as STORY@COMMIT[@PICKED] and prints the record number
/// its `rally batch end` names; the watchman's brief then shows the batch gating, and once it
/// lands, the car whose story has no submit since.
#[test]
fn a_batch_is_started_and_ended_from_the_command_line() {
    let service = start();
    let pairing = service.add("a1", false);
    let config = service.dir.path().join("client/config.json");
    assert!(pair(&config, &pairing.code()).status.success());
    let sha = |c: char| c.to_string().repeat(40);
    let run = |args: &[&str]| {
        let out = cli(&config, "watch", args);
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };
    run(&[
        "open-rally",
        "--name",
        "x",
        "--project",
        "DSM",
        "--team",
        "t",
    ]);
    run(&["ready", "DSM-1"]);
    run(&["claim", "DSM-1", "--team", "watch"]);
    let car = format!("DSM-1@{}@{}", sha('1'), sha('2'));
    let started = run(&[
        "batch",
        "start",
        "--project",
        "dsm",
        "--car",
        &car,
        "--base",
        &sha('b'),
        "--tip",
        &sha('c'),
        "--expect",
        "50m",
        "--log",
        "/x/train1.out",
        "--note",
        "train 1",
    ]);
    let batch = started["recorded"].as_u64().unwrap();
    let brief = || -> Value {
        serde_json::from_str(&call(&pairing, "GET", "/v1/brief?watchman=true", None).body).unwrap()
    };
    let gating = brief()["in_the_gate"]["gating"][0].clone();
    assert_eq!(gating["batch"], batch, "{gating}");
    assert_eq!(gating["project"], "DSM");
    assert_eq!(gating["cars"][0]["picked"], sha('2'));
    assert_eq!(gating["expect_minutes"], 50);
    // A car that isn't STORY@COMMIT is refused before anything is sent.
    let bad = cli(
        &config,
        "watch",
        &[
            "batch",
            "start",
            "--project",
            "DSM",
            "--car",
            "DSM-1",
            "--base",
            &sha('b'),
            "--tip",
            &sha('c'),
            "--note",
            "x",
        ],
    );
    assert!(!bad.status.success());
    assert!(String::from_utf8_lossy(&bad.stderr).contains("isn't a car"));
    // RAL-162: the gate's log, hashed and read by Rally. One without its commit line is refused
    // before anything is sent, and one for another commit by the service.
    let logs = service.dir.path().join("gates");
    std::fs::create_dir_all(&logs).unwrap();
    let gate_log = |name: &str, text: String| {
        let path = logs.join(name);
        std::fs::write(&path, text).unwrap();
        path.display().to_string()
    };
    let header = |commit: String| {
        format!(
            "# dsm-gate: commit {commit} tree {} scenes: ui_flow started t script sha256 0\n\
             QUICK OK\n== res://tests/ui_flow.tscn ==\n=== 4 passed, 1 failed ===\n",
            sha('e')
        )
    };
    let end = |log: &str| {
        cli(
            &config,
            "watch",
            &[
                "batch",
                "end",
                "--batch",
                &batch.to_string(),
                "--landed",
                &sha('c'),
                "--gate-log",
                log,
                "--note",
                "in",
            ],
        )
    };
    let old = end(&gate_log("old.log", "QUICK OK\n".into()));
    assert!(!old.status.success());
    assert!(String::from_utf8_lossy(&old.stderr).contains("doesn't say which commit"));
    let other = end(&gate_log("other.log", header(sha('9'))));
    assert!(!other.status.success());
    let said = String::from_utf8_lossy(&other.stderr).into_owned();
    assert!(said.contains("not batch"), "{said}");
    let right = end(&gate_log("right.log", header(sha('c'))));
    assert!(
        right.status.success(),
        "{}",
        String::from_utf8_lossy(&right.stderr)
    );
    let gate = brief()["in_the_gate"].clone();
    let landed = &gate["newest_landed"];
    assert_eq!(landed["batch"], batch, "{landed}");
    assert_eq!(landed["no_submit_since_landing"][0]["story"], "DSM-1");
    assert_eq!(landed["gate_log"]["kind"], "declared");
    assert_eq!(landed["gate_log"]["failed"], 1);
    assert_eq!(landed["gate_log"]["sha256"].as_str().unwrap().len(), 64);
    let ended = &gate["ended"][0];
    assert!(
        ended["prompts"]
            .to_string()
            .contains("landed though its gate log shows 1 failed"),
        "{ended}"
    );
}

/// RAL-163: with a rally open, `rally stalls` checks the rally's teams, not the projects list's;
/// a claim riding a batch built on one that failed prompts the watchman; and a landing with no
/// submit since is owed once the check-in has passed. Without a roster, these Rally-only rows stay.
#[test]
fn stalls_check_the_rallys_teams_and_see_the_watchmans_batches() {
    let service = start();
    let pairing = service.add("a1", false);
    let config = service.dir.path().join("client/config.json");
    assert!(pair(&config, &pairing.code()).status.success());
    let sha = |c: char| c.to_string().repeat(40);
    let run = |name: &str, args: &[&str]| {
        let out = rally()
            .arg("--config")
            .arg(&config)
            .args(["--as", name])
            .env("RALLY_ROSTER_FROM", "no-such-shim-for-tests")
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };
    run(
        "w",
        &[
            "open-rally",
            "--name",
            "x",
            "--project",
            "DSM",
            "--team",
            "sleek-moth",
        ],
    );
    for (story, team) in [
        ("DSM-1", "sleek-moth"),
        ("DSM-2", "steely-ridge"),
        ("MAR-1", "marshal"),
    ] {
        run(team, &["ready", story]);
        run(team, &["claim", story, "--team", team]);
    }
    let car = |story: &str| format!("{story}@{}", sha('1'));
    let start = |car: &str, tip: char, extra: &[&str]| -> u64 {
        let mut args = vec!["batch", "start", "--project", "DSM", "--car", car];
        let (base, tip) = (sha('b'), sha(tip));
        args.extend(["--base", &base, "--tip", &tip, "--note", "train"]);
        args.extend(extra);
        run("watch", &args)["recorded"].as_u64().unwrap()
    };
    let failed = start(&car("DSM-1"), 'c', &[]);
    run(
        "watch",
        &[
            "batch",
            "end",
            "--batch",
            &failed.to_string(),
            "--failed",
            "--note",
            "red",
        ],
    );
    let on = failed.to_string();
    let riding = start(&car("DSM-1"), 'd', &["--on-batch", &on]);
    let landed = start(&car("DSM-2"), 'e', &[]);
    run(
        "watch",
        &[
            "batch",
            "end",
            "--batch",
            &landed.to_string(),
            "--landed",
            &sha('e'),
            "--note",
            "in",
        ],
    );

    let stalls = || run("watch", &["stalls", "--quiet-after", "1s"]);
    // Waits, up to 15 s, for the landing to pass the 1 s check-in, rather than sleeping past it.
    let until = Instant::now() + Duration::from_secs(15);
    let out = loop {
        let out = stalls();
        if out["prompts"].to_string().contains("owes_submit") {
            break out;
        }
        assert!(Instant::now() < until, "no owes_submit within 15 s: {out}");
        std::thread::sleep(Duration::from_millis(200));
    };
    assert_eq!(
        out["rally"]["teams_checked"],
        json!(["sleek-moth", "steely-ridge"]),
        "{out}"
    );
    let rows: Vec<(String, String)> = out["prompts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| {
            (
                p["team"].as_str().unwrap().into(),
                p["row"].as_str().unwrap().into(),
            )
        })
        .collect();
    assert!(!rows.iter().any(|(team, _)| team == "marshal"), "{rows:?}");
    assert!(
        rows.contains(&("sleek-moth".into(), "riding_batch".into())),
        "{rows:?}"
    );
    assert!(
        rows.contains(&("steely-ridge".into(), "owes_submit".into())),
        "{rows:?}"
    );
    let ride = out["prompts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["row"] == "riding_batch")
        .unwrap();
    assert!(
        ride["rally_says"].to_string().contains(&format!(
            "batch {riding} is built on batch {failed}, which didn't land"
        )),
        "{ride}"
    );
}

/// RAL-163 part 2: a glob of lock files takes every slot, and a holder running but using almost
/// no CPU over the sample is flagged as possibly hung, naming its command. A prompt; nothing is
/// stopped.
#[cfg(target_os = "linux")]
#[test]
fn a_lock_holder_doing_almost_nothing_is_flagged_as_possibly_hung() {
    let service = start();
    let pairing = service.add("a1", false);
    let config = service.dir.path().join("client/config.json");
    assert!(pair(&config, &pairing.code()).status.success());
    let slots = service.dir.path().join("slots");
    std::fs::create_dir_all(&slots).unwrap();
    std::fs::write(slots.join("heavy.0.lock"), "").unwrap();
    let held = slots.join("heavy.1.lock");
    let mut holder = Command::new("flock")
        .arg(&held)
        .args(["sleep", "60"])
        .spawn()
        .unwrap();
    let pattern = slots.join("heavy.*.lock").display().to_string();
    let stalls = || {
        let out = rally()
            .arg("--config")
            .arg(&config)
            .env("RALLY_ROSTER_FROM", "no-such-shim-for-tests")
            .args([
                "stalls",
                "--lock",
                &pattern,
                "--hung-after",
                "1s",
                "--cpu-sample",
                "1s",
            ])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };
    // Waits, up to 10 s, for flock to hold the slot.
    let until = Instant::now() + Duration::from_secs(10);
    let out = loop {
        let out = stalls();
        if out["prompts"]
            .to_string()
            .contains("possibly_hung_lock_holder")
        {
            break out;
        }
        assert!(
            Instant::now() < until,
            "no holder flagged within 10 s: {out}"
        );
        std::thread::sleep(Duration::from_millis(200));
    };
    let _ = holder.kill();
    let _ = holder.wait();
    // Both slots were read; only the held one is flagged.
    assert_eq!(out["locks"].as_array().unwrap().len(), 2, "{out}");
    let row = out["prompts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["row"] == "possibly_hung_lock_holder")
        .unwrap();
    assert_eq!(row["lock"], held.display().to_string());
    let summary = row["processes"][0]["summary"].as_str().unwrap();
    assert!(
        summary.starts_with("possibly hung: sleep 60, ") && summary.contains("% CPU over 1 s"),
        "{summary}"
    );
    assert_eq!(row["kind"], "observed");
}

/// RAL-192: a lock taken by a shell that started its job and exited, as dsm-heavy's bash does once
/// it execs `systemd-run --scope`, is held by the child that inherited its descriptor, while
/// /proc/locks still names the shell. The holder is found by its open descriptor, the kernel's pid
/// kept beside it, so stalls' stopped and possibly-hung checks prompt for the real job.
#[cfg(target_os = "linux")]
#[test]
fn a_lock_whose_taker_exited_is_held_by_the_child_with_its_descriptor() {
    let service = start();
    let pairing = service.add("a1", false);
    let config = service.dir.path().join("client/config.json");
    assert!(pair(&config, &pairing.code()).status.success());
    let slots = service.dir.path().join("slots");
    std::fs::create_dir_all(&slots).unwrap();
    let lock = slots.join("heavy.1.lock");
    let child_pid = slots.join("child.pid");
    // The shell takes the lock, starts a job that inherits the descriptor, says the job's pid and
    // exits; the job keeps the lock.
    let taker = Command::new("sh")
        .args([
            "-c",
            "exec 9>>\"$0\"; flock 9; sleep 60 </dev/null >/dev/null 2>&1 & echo $! > \"$1\"; exit 0",
        ])
        .arg(&lock)
        .arg(&child_pid)
        .output()
        .unwrap();
    assert!(taker.status.success());
    let job: u32 = std::fs::read_to_string(&child_pid)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let pattern = slots.join("heavy.*.lock").display().to_string();
    let stalls = |extra: &[&str]| {
        let out = rally()
            .arg("--config")
            .arg(&config)
            .env("RALLY_ROSTER_FROM", "no-such-shim-for-tests")
            .args(["stalls", "--lock", &pattern])
            .args(extra)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };
    // Idle, and running past --hung-after: possibly hung, named by the job's own pid.
    std::thread::sleep(Duration::from_millis(1200));
    let out = stalls(&["--hung-after", "1s", "--cpu-sample", "1s"]);
    let row = &out["locks"][0];
    assert_eq!(row["holders"], json!([job]), "{out}");
    assert_eq!(row["found_by"], rally::lock_holder::BY_DESCRIPTOR);
    let kernel = row["kernel_holders"].as_array().unwrap();
    assert_eq!(kernel.len(), 1, "{out}");
    assert_ne!(
        kernel[0],
        json!(job),
        "the kernel names the shell that took it: {out}"
    );
    let hung = out["prompts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["row"] == "possibly_hung_lock_holder")
        .unwrap_or_else(|| panic!("no possibly_hung_lock_holder: {out}"));
    assert_eq!(hung["processes"][0]["holder"], json!(job));
    assert!(
        hung["processes"][0]["summary"]
            .as_str()
            .unwrap()
            .starts_with("possibly hung: sleep 60, "),
        "{hung}"
    );
    // Stopped: the stopped-holder prompt names it.
    let stop = Command::new("kill")
        .args(["-STOP", &job.to_string()])
        .status()
        .unwrap();
    assert!(stop.success());
    let out = stalls(&[]);
    let stopped = out["prompts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["row"] == "stopped_lock_holder")
        .unwrap_or_else(|| panic!("no stopped_lock_holder: {out}"));
    assert_eq!(stopped["processes"][0]["pid"], json!(job), "{stopped}");
    assert_eq!(stopped["processes"][0]["state"], "T");
    let _ = Command::new("kill")
        .args(["-KILL", &job.to_string()])
        .status();
}

/// RAL-188: a fair slot pool's waiters hold files of their own in a waiting directory, not the
/// slots, so stalls reads that directory beside the pattern: each held slot's owner, each waiter
/// by owner and how long, and a prompt when one has waited past --queue-wait-after while another
/// owner holds more. Real `flock` holders; nothing in /tmp.
#[cfg(target_os = "linux")]
#[test]
fn a_fair_pools_queue_is_read_and_a_long_unfair_wait_is_a_prompt() {
    let service = start();
    let pairing = service.add("a1", false);
    let config = service.dir.path().join("client/config.json");
    assert!(pair(&config, &pairing.code()).status.success());
    let slots = service.dir.path().join("slots");
    let waiting = slots.join("heavy.waiting");
    std::fs::create_dir_all(&waiting).unwrap();
    let mut held = Vec::new();
    for (slot, text) in [
        ("heavy.1.lock", "teamA 2026-11-14T10:00:00 suite"),
        ("heavy.2.lock", "teamA x"),
    ] {
        let path = slots.join(slot);
        std::fs::write(&path, text).unwrap();
        held.push(path);
    }
    std::fs::write(slots.join("heavy.3.lock"), "teamC left from before").unwrap();
    let waiter = waiting.join("teamB.42.7");
    std::fs::write(&waiter, "teamB\n").unwrap();
    std::fs::write(waiting.join("teamD.43.8"), "teamD\n").unwrap();
    held.push(waiter.clone());
    let mut holders: Vec<std::process::Child> = held
        .iter()
        .map(|path| {
            Command::new("flock")
                .arg(path)
                .args(["sleep", "60"])
                .spawn()
                .unwrap()
        })
        .collect();
    // teamB has waited 20 minutes, by its file's time.
    let at = std::time::SystemTime::now() - Duration::from_secs(20 * 60);
    std::fs::File::options()
        .write(true)
        .open(&waiter)
        .unwrap()
        .set_modified(at)
        .unwrap();
    let pattern = slots.join("heavy.*.lock").display().to_string();
    let stalls = |extra: &[&str]| {
        let out = rally()
            .arg("--config")
            .arg(&config)
            .env("RALLY_ROSTER_FROM", "no-such-shim-for-tests")
            .args(["stalls", "--lock", &pattern])
            .args(extra)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };
    // Waits, up to 10 s, for flock to hold all three.
    let until = Instant::now() + Duration::from_secs(10);
    let out = loop {
        let out = stalls(&[]);
        if out["queues"][0]["held"] == 2
            && out["queues"][0]["waiting"]
                .as_array()
                .is_some_and(|w| !w.is_empty())
        {
            break out;
        }
        assert!(
            Instant::now() < until,
            "the holders weren't seen within 10 s: {out}"
        );
        std::thread::sleep(Duration::from_millis(200));
    };
    let queue = &out["queues"][0];
    assert_eq!(queue["queue"], waiting.display().to_string(), "{out}");
    assert_eq!(queue["slots"], 3);
    assert_eq!(
        queue["holding"],
        json!({"teamA": 2}),
        "teamC's slot isn't held: {out}"
    );
    assert_eq!(
        queue["waiting"],
        json!([{"owner": "teamB", "jobs": 1, "longest_wait_min": 20}])
    );
    assert_eq!(queue["dead_waiter_files"], 1, "teamD's file nobody holds");
    let prompt = out["prompts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["row"] == "unfair_slot_wait")
        .unwrap_or_else(|| panic!("no unfair_slot_wait: {out}"));
    assert_eq!(
        prompt["waiting"][0]["summary"],
        "teamB has waited 20 min holding 0 slots while teamA holds 2"
    );
    // Under a longer bound, the queue is still shown, with no prompt.
    let out = stalls(&["--queue-wait-after", "30m"]);
    assert_eq!(out["queues"][0]["holding"], json!({"teamA": 2}));
    assert!(
        !out["prompts"].to_string().contains("unfair_slot_wait"),
        "{out}"
    );
    // A --queue that isn't there is a blind spot, never an empty queue.
    let nowhere = slots.join("nowhere.waiting").display().to_string();
    let blind = rally()
        .arg("--config")
        .arg(&config)
        .env("RALLY_ROSTER_FROM", "no-such-shim-for-tests")
        .args([
            "stalls",
            "--prompts-only",
            "--lock",
            &pattern,
            "--queue",
            &nowhere,
        ])
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&blind.stderr).into_owned();
    assert!(!blind.status.success(), "{said}");
    assert!(
        said.contains(&format!(
            "can't see: the queue {nowhere}: can't see the queue: "
        )),
        "{said}"
    );
    for holder in &mut holders {
        let _ = holder.kill();
        let _ = holder.wait();
    }
}

/// RAL-164: with no lock flags, `rally stalls` reads each of the open rally's projects' own
/// `stalls` from the projects list beside the pairing; a field it doesn't know is warned about,
/// not fatal; and `--prompts-only` prints nothing when there's nothing to ask, but says what it
/// couldn't see and fails when it was blind (RAL-174).
#[cfg(target_os = "linux")]
#[test]
fn stalls_take_a_projects_own_locks_and_window_and_can_say_nothing() {
    let service = start();
    let pairing = service.add("a1", false);
    let config = service.dir.path().join("client/config.json");
    assert!(pair(&config, &pairing.code()).status.success());
    let slots = service.dir.path().join("slots");
    std::fs::create_dir_all(&slots).unwrap();
    let held = slots.join("heavy.1.lock");
    std::fs::write(&held, "").unwrap();
    let projects = json!([{"name": "DiscoSim", "prefix": "DSM", "repo": "o/DiscoSim",
        "path": "r.md", "tick_meaning": "done", "a_field_from_the_future": true,
        "stalls": {"locks": [slots.join("heavy.*.lock").display().to_string()],
                   "hung_after": "1s"}}]);
    std::fs::write(
        service.dir.path().join("client/projects.json"),
        projects.to_string(),
    )
    .unwrap();
    // A shim that reads an empty roster, so the run sees everything it needs (RAL-174).
    let shim = service.dir.path().join("empty-roster-shim");
    rally::script::write(&shim, "#!/bin/sh\ncase \"$1\" in\n  roster) printf '%s' '{\"read_at\": 1, \"sessions\": []}' ;;\n  *) exit 2 ;;\nesac\n").unwrap();
    let stalls_with = |roster_from: Option<&str>, path: Option<&str>, extra: &[&str]| {
        let mut command = rally();
        command
            .arg("--config")
            .arg(&config)
            .args(["--as", "watch"])
            .arg("stalls")
            .args(["--cpu-sample", "1s"])
            .args(extra);
        match roster_from {
            Some(from) => command.env("RALLY_ROSTER_FROM", from),
            None => command.env_remove("RALLY_ROSTER_FROM"),
        };
        // The default list reads Marshal's daemon (RAL-199): never a live one from a test.
        command.env(rally::marshal::OVERRIDE_ENV, NOWHERE);
        if let Some(path) = path {
            command.env("PATH", path);
        }
        command.output().unwrap()
    };
    let shim_path = shim.display().to_string();
    let stalls = |extra: &[&str]| stalls_with(Some(&shim_path), None, extra);
    let opened = rally()
        .arg("--config")
        .arg(&config)
        .args([
            "--as",
            "watch",
            "open-rally",
            "--name",
            "x",
            "--project",
            "DSM",
        ])
        .output()
        .unwrap();
    assert!(opened.status.success());
    // Nothing held: --prompts-only prints nothing, and succeeds.
    let quiet = stalls(&["--prompts-only"]);
    assert!(
        quiet.status.success(),
        "{}",
        String::from_utf8_lossy(&quiet.stderr)
    );
    assert!(
        quiet.stdout.is_empty(),
        "{}",
        String::from_utf8_lossy(&quiet.stdout)
    );
    assert!(
        String::from_utf8_lossy(&quiet.stderr).contains("`a_field_from_the_future`"),
        "the unknown field is said: {}",
        String::from_utf8_lossy(&quiet.stderr)
    );
    // RAL-174: with no shim on PATH, as under cron's default PATH, the roster can't be read, so
    // no team can be seen to be quiet: it says so on a line of its own and fails, never silent.
    let blind = stalls_with(None, Some("/usr/bin:/bin"), &["--prompts-only"]);
    let said = String::from_utf8_lossy(&blind.stderr).into_owned();
    assert!(!blind.status.success(), "a blind run fails: {said}");
    assert!(
        blind.stdout.is_empty(),
        "{}",
        String::from_utf8_lossy(&blind.stdout)
    );
    assert!(
        said.contains("isn't an all clear")
            && said.contains("\ncan't see: the roster: no shim's roster could be read (")
            && said.contains("marshal: the daemon at ws://127.0.0.1:")
            && said.contains("couldn't be reached"),
        "{said}"
    );
    // A lock pattern that matches nothing is a blind spot too.
    let nothing = slots.join("no-such-*.lock").display().to_string();
    let missing = stalls(&["--prompts-only", "--lock", &nothing]);
    let said = String::from_utf8_lossy(&missing.stderr).into_owned();
    assert!(!missing.status.success(), "{said}");
    assert!(
        said.contains(&format!("can't see: the lock {nothing}: ")),
        "{said}"
    );
    assert!(
        !said.contains("can't see: the roster"),
        "the shim was read: {said}"
    );
    // Without --prompts-only the report says it too, and the run succeeds as before.
    let whole = stalls_with(Some("no-such-shim-for-tests"), None, &[]);
    assert!(whole.status.success());
    let report: Value = serde_json::from_slice(&whole.stdout).unwrap();
    assert!(
        report["blind"][0]
            .as_str()
            .unwrap()
            .starts_with("the roster:"),
        "{report}"
    );
    // A slot held by something doing nothing: flagged from the project's own config, no flags.
    let mut holder = Command::new("flock")
        .arg(&held)
        .args(["sleep", "60"])
        .spawn()
        .unwrap();
    let until = Instant::now() + Duration::from_secs(10);
    let out: Value = loop {
        let out = stalls(&["--prompts-only"]);
        assert!(out.status.success());
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        if text.contains("possibly_hung_lock_holder") {
            break serde_json::from_str(&text).unwrap();
        }
        assert!(Instant::now() < until, "not flagged within 10 s: {text}");
        std::thread::sleep(Duration::from_millis(200));
    };
    let _ = holder.kill();
    let _ = holder.wait();
    assert!(
        out["prompts"]
            .to_string()
            .contains("possibly hung: sleep 60"),
        "{out}"
    );
}

/// RAL-221, through a scratch service: a digest due but undelivered, because the watchman isn't
/// on the roster, raises one urgent item in the operator's inbox once it has waited
/// --alarm-after, raises no second one, and closes it once a digest goes.
#[test]
fn an_undelivered_digest_tells_the_operator_once_through_the_service() {
    let service = start();
    let pairing = service.add("a1", false);
    let config = service.dir.path().join("client/config.json");
    assert!(pair(&config, &pairing.code()).status.success());
    let state = service.dir.path().join("client/digest-alarm.json");
    // A fake marshal-shim: `gone` has no watchman on its roster and refuses the name; `back` has it.
    let fake = |name: &str, has: bool| {
        let path = service.dir.path().join(name).join("marshal-shim");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let (roster, tell) = if has {
            (
                r#"{"read_at": 1, "sessions": [{"session_id": "s-w", "nickname": "w"}]}"#,
                "exit 0",
            )
        } else {
            (
                r#"{"read_at": 1, "sessions": []}"#,
                "echo \"Error: no team or session named \\`$2\\` on the roster\" >&2; exit 1",
            )
        };
        rally::script::write(
            &path,
            format!(
                "#!/bin/sh\ncase \"$1\" in\n  roster) printf '%s' '{roster}' ;;\n  tell) {tell} ;;\n  *) exit 2 ;;\nesac\n"
            ),
        )
        .unwrap();
        path.display().to_string()
    };
    let (gone, back) = (fake("gone", false), fake("back", true));
    let run = |args: &[&str], shim: &str| -> Value {
        let out = rally()
            .arg("--config")
            .arg(&config)
            .args(["--as", "tester"])
            .args(args)
            .env("RALLY_ROSTER_FROM", shim)
            // Never a live Marshal daemon from a test.
            .env(rally::marshal::OVERRIDE_ENV, NOWHERE)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    };
    let state_arg = state.display().to_string();
    let pass = |shim: &str| {
        run(
            &[
                "digest",
                "--quiet",
                "1s",
                "--max",
                "1s",
                "--alarm-after",
                "1s",
                "--watchman",
                "w",
                "--state-file",
                &state_arg,
            ],
            shim,
        )["watchmen"][0]
            .clone()
    };
    let raised_items = || -> Vec<Value> {
        run(&["inbox"], &gone)["items"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|item| item["raised_by"]["team"] == "rally-digest")
            .cloned()
            .collect()
    };
    let wait = |ms| std::thread::sleep(std::time::Duration::from_millis(ms));

    // The first pass starts at the ledger's head; a record after it makes a digest due.
    assert_eq!(pass(&gone)["decision"], "nothing new");
    run(&["ready", "RAL-50"], &gone);
    pass(&gone);
    wait(1100);
    let due = pass(&gone);
    assert_eq!(due["decision"], "due, but sending failed", "{due}");
    assert!(due["alarm"].is_null(), "{due}");
    wait(1100);
    let raised = pass(&gone);
    let seq = raised["alarm"]["raised"]
        .as_u64()
        .unwrap_or_else(|| panic!("{raised}"));
    let items = raised_items();
    assert_eq!(items.len(), 1, "{items:?}");
    assert_eq!(items[0]["seq"], seq);
    assert_eq!(items[0]["urgent"], true);
    assert_eq!(items[0]["raised_by"]["name"], "rally-digest");
    assert!(
        items[0]["note"]
            .as_str()
            .unwrap()
            .contains("no team or session named"),
        "{items:?}"
    );
    assert!(pass(&gone)["alarm"].is_null(), "raised twice");
    assert_eq!(raised_items().len(), 1);
    let sent = pass(&back);
    assert_eq!(sent["decision"], "sent", "{sent}");
    assert_eq!(sent["alarm"]["closed"], seq, "{sent}");
    assert!(raised_items().is_empty());
}

/// RAL-224: with `--request-keys`, a write keeps its idempotency key, a retry with the same key is
/// answered with the first record and writes nothing, after a restart too, and the same key for a
/// different write is refused. Without it, the header changes nothing, as before.
#[test]
fn a_retry_with_the_same_idempotency_key_records_once() {
    let mut limits = GENEROUS.to_vec();
    limits.push("--request-keys");
    let mut service = start_with(&limits);
    let mut a1 = service.add("a1", false);
    let key = "0123456789abcdef0123456789abcdef";
    let keyed = |pairing: &Pairing, key: &str, note: &str| {
        let text = json!({"kind": "declared", "declared_name": "rally",
                          "body": {"change": "team_state", "team": "rally", "status": "working",
                                   "note": note}})
        .to_string();
        request(
            pairing,
            "POST",
            "/v1/records",
            Some(&text),
            &[("Idempotency-Key", key)],
        )
        .unwrap()
    };
    let whoami: Value = serde_json::from_str(&call(&a1, "GET", "/v1/whoami", None).body).unwrap();
    assert_eq!(whoami["request_keys"], true, "{whoami}");

    let first = keyed(&a1, key, "one");
    assert_eq!(first.status, 200, "{}", first.body);
    let first: Value = serde_json::from_str(&first.body).unwrap();
    let seq = first["recorded"].as_u64().unwrap();
    assert!(first.get("repeat").is_none(), "{first}");
    let shown: Value =
        serde_json::from_str(&call(&a1, "GET", "/v1/teams/rally", None).body).unwrap();
    assert!(shown.to_string().contains(key), "the key is kept: {shown}");

    let again = keyed(&a1, key, "one");
    assert_eq!(again.status, 200, "{}", again.body);
    let again: Value = serde_json::from_str(&again.body).unwrap();
    assert_eq!(
        (again["recorded"].as_u64(), again["repeat"].as_bool()),
        (Some(seq), Some(true))
    );

    let other = keyed(&a1, key, "two");
    assert_eq!(other.status, 409, "{}", other.body);
    assert!(
        other.body.contains("already used for a different record"),
        "{}",
        other.body
    );
    let bad = keyed(&a1, "short", "three");
    assert_eq!(bad.status, 400, "{}", bad.body);

    // After a restart the service replays the ledger, and knows the key still.
    service.restart("-TERM");
    a1.address = service.address.clone();
    let after: Value = serde_json::from_str(&keyed(&a1, key, "one").body).unwrap();
    assert_eq!(
        (after["recorded"].as_u64(), after["repeat"].as_bool()),
        (Some(seq), Some(true))
    );
    let check: Value = serde_json::from_str(&call(&a1, "GET", "/v1/check", None).body).unwrap();
    assert_eq!(
        check["head"]["seq"], seq,
        "nothing more was written: {check}"
    );

    // Without the flag the header is ignored: each write is its own record, and none keeps a key.
    let plain = start();
    let b1 = plain.add("b1", false);
    let whoami: Value = serde_json::from_str(&call(&b1, "GET", "/v1/whoami", None).body).unwrap();
    assert_eq!(whoami["request_keys"], false);
    let one: Value = serde_json::from_str(&keyed(&b1, key, "one").body).unwrap();
    let two: Value = serde_json::from_str(&keyed(&b1, key, "one").body).unwrap();
    assert_ne!(one["recorded"], two["recorded"], "{one} {two}");
    let shown = call(&b1, "GET", "/v1/teams/rally", None).body;
    assert!(!shown.contains(key), "{shown}");
}

/// RAL-228: with check runs refused but workflow runs readable (a fine-grained token with
/// Actions: read), the service records the CI the workflow runs give, and says where it came from.
#[test]
fn ci_is_read_from_workflow_runs_when_check_runs_are_refused() {
    let github = StandIn::start(Token::Taken(None));
    github
        .checks_refused
        .store(true, std::sync::atomic::Ordering::SeqCst);
    github
        .actions_readable
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let service = start_against(&github, |_, _| {});
    let pairing = service.add("a1", false);
    submitted(&pairing, "RAL-97");
    let until = Instant::now() + Duration::from_secs(20);
    let mut checks = Vec::new();
    while checks.is_empty() && Instant::now() < until {
        checks = evidence_checks(&pairing);
        std::thread::sleep(Duration::from_millis(200));
    }
    assert_eq!(checks.len(), 1, "never checked");
    let outcome = &checks[0]["evidence_check"]["outcome"];
    assert_eq!(outcome["ci"], "passed", "{outcome}");
    let reason = outcome["reason"].as_str().unwrap_or_default();
    assert!(reason.contains("workflow runs"), "{reason}");
    assert!(!reason.contains("lacks"), "{reason}");
}

/// RAL-226: a submit's diff is taken only with `--submit-diffs`, which `/v1/whoami` says; then the
/// waiting list carries it. Without the flag, a submit carrying one is refused, saying to send it
/// without.
#[test]
fn a_submits_diff_is_kept_only_once_the_service_takes_it() {
    let diff = json!({"branch": "main", "base": "a".repeat(40), "added": 1, "deleted": 3,
        "files": [{"path": "app.rs", "added": 0, "deleted": 3, "reverts": ["abc1234"]}]});
    let submit = json!({"change": "submit", "story": "RAL-13", "team": "rally",
                        "evidence": "abc123", "diff": diff});
    let claim = json!({"change": "claim", "story": "RAL-13", "team": "rally"});

    let plain = start();
    let a1 = plain.add("a1", false);
    let whoami: Value = serde_json::from_str(&call(&a1, "GET", "/v1/whoami", None).body).unwrap();
    assert_eq!(whoami["submit_diffs"], false, "{whoami}");
    assert_eq!(ready(&a1).status, 200);
    assert_eq!(write(&a1, "rally", "declared", claim.clone()).status, 200);
    let refused = write(&a1, "rally", "declared", submit.clone());
    assert_eq!(refused.status, 400, "{}", refused.body);
    assert!(
        refused.body.contains("send it without one"),
        "{}",
        refused.body
    );

    let mut limits = GENEROUS.to_vec();
    limits.push("--submit-diffs");
    let taking = start_with(&limits);
    let b1 = taking.add("b1", false);
    let whoami: Value = serde_json::from_str(&call(&b1, "GET", "/v1/whoami", None).body).unwrap();
    assert_eq!(whoami["submit_diffs"], true, "{whoami}");
    assert_eq!(ready(&b1).status, 200);
    assert_eq!(write(&b1, "rally", "declared", claim).status, 200);
    let kept = write(&b1, "rally", "declared", submit);
    assert_eq!(kept.status, 200, "{}", kept.body);
    let waiting: Value = serde_json::from_str(&call(&b1, "GET", "/v1/waiting", None).body).unwrap();
    assert_eq!(waiting["waiting"][0]["diff"]["diff"], diff, "{waiting}");
}

/// 0xF triage J9: a refusal's status says which kind it is: 422 for malformed input, 403 for a
/// writer who may not, 409 for what the ledger's state refuses. None of them is retried.
#[test]
fn a_refusal_s_status_says_whether_it_was_input_permission_or_state() {
    let service = start();
    let a1 = service.add("a1", false);
    let bad_id = write(
        &a1,
        "someone",
        "declared",
        json!({"change": "ready", "story": "not a story"}),
    );
    assert_eq!(bad_id.status, 422, "{}", bad_id.body);
    let two_lines = write(
        &a1,
        "rally",
        "declared",
        json!({"change": "operator_item", "item": "action", "team": "rally",
               "note": "two\nlines"}),
    );
    assert_eq!(two_lines.status, 422, "{}", two_lines.body);
    assert_eq!(ready(&a1).status, 200);
    // State: RAL-13 is already ready.
    let again = ready(&a1);
    assert_eq!(again.status, 409, "{}", again.body);
    // Permission: a name claiming for another team.
    let other = write(
        &a1,
        "lucid-stag",
        "declared",
        json!({"change": "claim", "story": "RAL-13", "team": "jade-blenny"}),
    );
    assert_eq!(other.status, 403, "{}", other.body);
}

/// RAL-226: `rally submit` through the service says whether its diff was recorded; other writes,
/// which never carry one, don't say.
#[test]
fn only_a_submit_says_whether_its_diff_was_recorded() {
    let service = start();
    let pairing = service.add("a1", false);
    let config = service.dir.path().join("client/config.json");
    assert!(pair(&config, &pairing.code()).status.success());
    let said = |args: &[&str]| -> Value {
        let out = cli(&config, "rally", args);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    };
    let ready = said(&["ready", "RAL-31"]);
    assert!(ready.get("diff_recorded").is_none(), "{ready}");
    let claim = said(&["claim", "RAL-31", "--team", "rally"]);
    assert!(claim.get("diff_recorded").is_none(), "{claim}");
    // A commit no checkout here has: the diff is unread, so not recorded, and the submit says so.
    let evidence = format!(
        "Castor-o7/rally@{}",
        "0123456789abcdef".repeat(3)[..40].to_owned()
    );
    let submit = said(&[
        "submit",
        "RAL-31",
        "--team",
        "rally",
        "--evidence",
        &evidence,
    ]);
    assert_eq!(submit["diff_recorded"], false, "{submit}");
    assert!(submit["diff"]["unread"].is_string(), "{submit}");
}

/// RAL-284: the person's answers come only from the dashboard's own pairing, which writes nothing
/// but an answer and a tick, and only once the service is started with `--answers`.
#[test]
fn only_the_dashboards_pairing_answers_and_it_writes_nothing_else() {
    // The dashboard's pairing, as its file on the host marks it.
    let dashboard = |service: &Service| {
        let pairing = service.add("dashboard", false);
        let path = service.state_dir().join("machines.json");
        let mut machines: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(machines["dashboard"].get("viewer").is_none(), "{machines}");
        machines["dashboard"]["viewer"] = json!(true);
        std::fs::write(&path, machines.to_string()).unwrap();
        pairing
    };
    let ask = |note: &str| json!({"change": "block", "team": "rally", "on_team": "operator", "note": note});
    let answer = |item: u64, text: &str| json!({"change": "answer", "item": item, "text": text, "via": "dashboard"});

    let plain = start();
    let a1 = plain.add("a1", false);
    let page = dashboard(&plain);
    assert_eq!(write(&a1, "rally", "declared", ask("may we?")).status, 200);
    let early = write(&page, "operator", "declared", answer(1, "yes"));
    assert_eq!(early.status, 400, "{}", early.body);
    assert!(early.body.contains("--answers"), "{}", early.body);

    let mut limits = GENEROUS.to_vec();
    limits.push("--answers");
    let taking = start_with(&limits);
    let a1 = taking.add("a1", false);
    let page = dashboard(&taking);
    let whoami: Value = serde_json::from_str(&call(&page, "GET", "/v1/whoami", None).body).unwrap();
    assert_eq!(whoami["answers"], true, "{whoami}");
    assert_eq!(whoami["viewer"], true, "{whoami}");
    assert_eq!(write(&a1, "rally", "declared", ask("may we?")).status, 200);
    assert_eq!(
        write(&a1, "rally", "declared", ask("which one?")).status,
        200
    );

    // An agent's pairing can't, under any name, nor by backfilling it.
    let backfilled = json!({"change": "backfill", "approximate": false, "backing": "x",
                            "entry": answer(1, "yes")});
    for body in [answer(1, "yes"), backfilled] {
        let refused = write(&a1, "operator", "declared", body);
        assert_eq!(refused.status, 403, "{}", refused.body);
    }

    let first = write(&page, "operator", "declared", answer(1, "yes"));
    assert_eq!(first.status, 200, "{}", first.body);
    let again = write(&page, "operator", "declared", answer(1, "yes"));
    assert_eq!(again.status, 409, "{}", again.body);
    assert!(
        again.body.contains("already given, at record 3"),
        "{}",
        again.body
    );
    let corrected = write(&page, "operator", "declared", answer(1, "no, wait"));
    assert_eq!(corrected.status, 200, "{}", corrected.body);
    let all: Value = serde_json::from_str(&call(&a1, "GET", "/v1/inbox/all", None).body).unwrap();
    let row = all["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["seq"] == 1)
        .unwrap();
    assert_eq!(row["answer"]["text"], "no, wait", "{row}");
    assert_eq!(row["answer"]["replaced"], 1, "{row}");
    assert_eq!(row["closed"]["via"], "dashboard", "{row}");
    assert_eq!(all["open"], 1, "{all}");

    // A tick is its only other write.
    let tick = json!({"change": "unblock", "blocker": 2, "note": "ticked in the viewer",
                      "answer": {"from": "direct"}});
    let mut words = tick.clone();
    words["note"] = json!("go ahead");
    for body in [
        json!({"change": "ready", "story": "RAL-1"}),
        json!({"change": "open_rally", "name": "x", "projects": ["RAL"], "teams": ["a"]}),
        json!({"change": "operator_item", "item": "notice", "team": "rally", "note": "x"}),
        json!({"change": "standing", "standing": "grant", "team": "rally", "note": "x",
               "scope": "all", "given": {"from": "direct"}}),
        words,
    ] {
        let refused = write(&page, "operator", "declared", body.clone());
        assert_eq!(refused.status, 403, "{body}: {}", refused.body);
    }
    let kind = write(&page, "operator", "verified", answer(2, "yes"));
    assert_eq!(kind.status, 403, "{}", kind.body);
    let broadcast = call(&page, "POST", "/v1/rally/broadcast", Some("{}"));
    assert_eq!(broadcast.status, 403, "{}", broadcast.body);
    let ticked = write(&page, "operator", "declared", tick);
    assert_eq!(ticked.status, 200, "{}", ticked.body);
}
