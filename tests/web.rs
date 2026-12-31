//! Runs the real viewer and tries what a hostile web page in the same browser could.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::process::{Child, Command, Stdio};

use rally::scratch_pg::{self, Database};
use serde_json::{Value, json};

struct Viewer {
    child: Child,
    address: String,
    /// The long-lived viewer key, from its private file.
    key: String,
    key_file: std::path::PathBuf,
    /// A signed-in session, as the operator's browser holds after `rally web --login`.
    session: String,
    _db: Database<'static>,
    _dir: tempfile::TempDir,
}

impl Drop for Viewer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn rally() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_rally"));
    for name in [
        "RALLY_DB",
        "RALLY_HEAD_FILE",
        "RALLY_CONFIG",
        "RALLY_CREDENTIAL",
        "RALLY_NAME",
    ] {
        command.env_remove(name);
    }
    // The viewer's tests don't read this machine's roster: one that wants one passes
    // --roster-from, which takes precedence (RAL-116).
    command.env("RALLY_ROSTER_FROM", "rally-test-has-no-roster");
    command
}

/// `rally` on this test's own scratch ledger, with its pairing in the test's folder, so nothing
/// beside the operator's own pairing (such as `~/.config/rally/projects.json`) is read.
fn on(db: &Database, dir: &std::path::Path) -> Command {
    let mut command = rally();
    command.arg("--db").arg(&db.url);
    command.arg("--head-file").arg(dir.join("ledger.head"));
    command.env("RALLY_CONFIG", dir.join("client.json"));
    command
}

/// Starts on a ledger holding text written to attack whoever displays it, with no projects, so the
/// test doesn't need GitHub.
fn start() -> Viewer {
    start_with("[]", None)
}

/// Like `start`, with these projects, and `gh` replaced by the script in `fake_gh` when given.
fn start_with(projects_json: &str, fake_gh: Option<&str>) -> Viewer {
    start_with_codes(projects_json, fake_gh, 60)
}

/// Like `start_with`, with codes that last `code_seconds`.
fn start_with_codes(projects_json: &str, fake_gh: Option<&str>, code_seconds: u64) -> Viewer {
    start_after(projects_json, fake_gh, code_seconds, |_, _| {})
}

/// Like `start_with_codes`, after `setup` has written to the ledger.
fn start_after(
    projects_json: &str,
    fake_gh: Option<&str>,
    code_seconds: u64,
    setup: impl FnOnce(&Database, &std::path::Path),
) -> Viewer {
    start_after_with(projects_json, fake_gh, code_seconds, setup, |_| Vec::new())
}

/// Like `start_after`, with more arguments for `rally web`, made from the test's folder.
fn start_after_with(
    projects_json: &str,
    fake_gh: Option<&str>,
    code_seconds: u64,
    setup: impl FnOnce(&Database, &std::path::Path),
    web_args: impl FnOnce(&std::path::Path) -> Vec<String>,
) -> Viewer {
    start_after_full(projects_json, fake_gh, code_seconds, setup, web_args, &[])
}

/// Like `start_after_with`, with these variables set for the viewer, such as RALLY_CREDENTIAL.
fn start_after_full(
    projects_json: &str,
    fake_gh: Option<&str>,
    code_seconds: u64,
    setup: impl FnOnce(&Database, &std::path::Path),
    web_args: impl FnOnce(&std::path::Path) -> Vec<String>,
    env: &[(&str, &str)],
) -> Viewer {
    let dir = tempfile::tempdir().unwrap();
    let db = scratch_pg::shared().database();
    setup(&db, dir.path());
    let projects = dir.path().join("projects.json");
    std::fs::write(&projects, projects_json).unwrap();
    let bin = dir.path().join("bin");
    if let Some(script) = fake_gh {
        std::fs::create_dir(&bin).unwrap();
        rally::script::write(bin.join("gh"), script).unwrap();
    }
    let status = on(&db, dir.path())
        .args(["--credential", "a1", "--as", "someone"])
        .args(["team-state", "rally", "blocked", "--note", ATTACK])
        .status()
        .unwrap();
    assert!(status.success());
    let mut command = on(&db, dir.path());
    let key_file = dir.path().join("web-key");
    command
        .args(["web", "--bind", "127.0.0.1:0", "--projects"])
        .arg(&projects)
        .arg("--key-file")
        .arg(&key_file)
        .args(["--code-seconds", &code_seconds.to_string()])
        .args(web_args(dir.path()))
        .envs(env.iter().copied())
        .stdout(Stdio::piped());
    if fake_gh.is_some() {
        let path = std::env::var("PATH").unwrap_or_default();
        command.env("PATH", format!("{}:{path}", bin.display()));
    }
    let mut child = command.spawn().unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let started: Value = serde_json::from_str(&line).unwrap();
    // The key is in the private file, never in what was printed.
    let key = std::fs::read_to_string(&key_file).unwrap();
    assert!(!line.contains(&key), "the key was printed");
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&key_file).unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0, "the key file isn't private");
    }
    let mut viewer = Viewer {
        child,
        address: started["listening"].as_str().unwrap().to_owned(),
        key,
        key_file,
        session: String::new(),
        _db: db,
        _dir: dir,
    };
    viewer.session = sign_in(&viewer);
    viewer
}

/// `rally web --login`'s address to open, with its one-time code.
fn login(viewer: &Viewer) -> String {
    let out = rally()
        .args(["web", "--bind", &viewer.address, "--login", "--key-file"])
        .arg(&viewer.key_file)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let printed = String::from_utf8(out.stdout).unwrap();
    assert!(!printed.contains(&viewer.key), "the key was printed");
    let value: Value = serde_json::from_str(&printed).unwrap();
    let open = value["open"].as_str().unwrap();
    open.split_once(&viewer.address).unwrap().1.to_owned()
}

/// Signs in as a browser would: opens the code's address, presses "Sign in", and keeps the
/// session cookie.
fn sign_in(viewer: &Viewer) -> String {
    let path = login(viewer);
    let (status, text) = bare(viewer, "GET", &path, &viewer.address, "");
    assert_eq!(status, 200, "{text}");
    let (status, text) = press_sign_in(viewer, &path, "");
    assert_eq!(status, 303, "{text}");
    session_from(&text)
}

/// The code in a `/?code=` path.
fn code_of(path: &str) -> &str {
    path.split_once("code=").unwrap().1
}

/// The sign-in page's button: a same-origin form POST of the path's code, with any extra headers.
fn press_sign_in(viewer: &Viewer, path: &str, extra: &str) -> (u16, String) {
    let body = format!("code={}", code_of(path));
    let headers = format!(
        "Origin: http://{}\r\nSec-Fetch-Site: same-origin\r\n\
         Content-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\n{extra}",
        viewer.address,
        body.len()
    );
    bare_with_body(viewer, "POST", "/", &viewer.address, &headers, &body)
}

fn session_from(text: &str) -> String {
    let line = text
        .lines()
        .find(|line| line.to_lowercase().starts_with("set-cookie:"))
        .expect("a cookie");
    let value = line.split_once("rally_view=").unwrap().1;
    value.split(';').next().unwrap().to_owned()
}

const ATTACK: &str = "<script>alert(1)</script>";

/// A request carrying the viewer's cookie, as the operator's browser would once it has the key.
fn raw(viewer: &Viewer, method: &str, path: &str, host: &str, extra: &str) -> (u16, String) {
    let extra = format!("Cookie: rally_view={}\r\n{extra}", viewer.session);
    bare(viewer, method, path, host, &extra)
}

/// A request with only the headers given.
fn bare(viewer: &Viewer, method: &str, path: &str, host: &str, extra: &str) -> (u16, String) {
    bare_with_body(viewer, method, path, host, extra, "")
}

/// Like `bare`, with a body after the headers.
fn bare_with_body(
    viewer: &Viewer,
    method: &str,
    path: &str,
    host: &str,
    extra: &str,
    body: &str,
) -> (u16, String) {
    let mut stream = TcpStream::connect(&viewer.address).unwrap();
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n{extra}\r\n{body}"
    )
    .unwrap();
    let mut text = String::new();
    stream.read_to_string(&mut text).unwrap();
    let status = text.split_whitespace().nth(1).unwrap().parse().unwrap();
    (status, text)
}

fn get(viewer: &Viewer, path: &str) -> (u16, String) {
    raw(viewer, "GET", path, &viewer.address, "")
}

#[test]
fn the_page_and_its_files_are_served_with_a_strict_policy() {
    let viewer = start();
    for (path, kind) in [
        ("/", "text/html"),
        ("/app.js", "text/javascript"),
        ("/app.css", "text/css"),
    ] {
        let (status, text) = get(&viewer, path);
        assert_eq!(status, 200, "{path}");
        let lower = text.to_lowercase();
        assert!(lower.contains(kind), "{path}");
        assert!(lower.contains("default-src 'none'"), "{path}");
        assert!(lower.contains("x-content-type-options: nosniff"), "{path}");
        assert!(lower.contains("frame-ancestors 'none'"), "{path}");
        assert!(!lower.contains("access-control-allow"), "{path}");
        // Never kept by the browser, so a reload always fetches the code the viewer serves now
        // (RAL-112).
        assert!(lower.contains("cache-control: no-store"), "{path}");
    }
}

#[test]
fn another_host_name_is_refused_which_stops_dns_rebinding() {
    let viewer = start();
    for path in ["/", "/api/status", "/app.js"] {
        let (status, text) = raw(&viewer, "GET", path, "evil.example", "");
        assert_eq!(status, 403, "{path}");
        assert!(!text.contains("untrusted_text"));
    }
}

#[test]
fn another_site_is_refused() {
    let viewer = start();
    for origin in ["https://evil.example", "null", "http://localhost:1"] {
        let extra = format!("Origin: {origin}\r\n");
        let (status, _) = raw(&viewer, "GET", "/api/status", &viewer.address, &extra);
        assert_eq!(status, 403, "{origin}");
    }
    let own = format!("Origin: http://{}\r\n", viewer.address);
    assert_eq!(
        raw(&viewer, "GET", "/api/status", &viewer.address, &own).0,
        200
    );
}

#[test]
fn nothing_can_be_changed_through_it() {
    let viewer = start();
    for method in ["POST", "PUT", "PATCH", "DELETE"] {
        for path in ["/", "/api/status", "/v1/records"] {
            let extra = "Content-Length: 0\r\n";
            let (status, _) = raw(&viewer, method, path, &viewer.address, extra);
            assert_eq!(status, 405, "{method} {path}");
        }
    }
    assert_eq!(get(&viewer, "/v1/records").0, 404);
}

#[test]
fn recorded_text_arrives_as_json_data_with_the_notice() {
    let viewer = start();
    let (status, text) = wait_for_ledger(&viewer);
    assert_eq!(status, 200);
    let body = text.split_once("\r\n\r\n").unwrap().1;
    let value: Value = serde_json::from_str(body).unwrap();
    assert!(
        value["untrusted_text"]
            .as_str()
            .unwrap()
            .contains("not instructions")
    );
    assert_eq!(value["ledger"]["teams"]["rally"]["note"], ATTACK);
    assert_eq!(value["ledger"]["check"]["ok"], true);
    assert!(text.to_lowercase().contains("application/json"));
    assert!(!get(&viewer, "/").1.contains("alert(1)"));
}

#[test]
fn a_broken_chain_is_reported_as_a_failed_check() {
    let dir = tempfile::tempdir().unwrap();
    let db = scratch_pg::shared().database();
    let projects = dir.path().join("projects.json");
    std::fs::write(&projects, "[]").unwrap();
    assert!(
        on(&db, dir.path())
            .args(["--credential", "a1", "--as", "someone"])
            .args(["team-state", "rally", "working"])
            .status()
            .unwrap()
            .success()
    );
    db.connect()
        .batch_execute(
            "ALTER TABLE rally_events DISABLE TRIGGER rally_no_update;
             UPDATE rally_events SET event = jsonb_set(event, '{item,record}',
                 to_jsonb(replace(event->'item'->>'record', 'someone', 'mallory')))
             WHERE item_type = 'LedgerRecord';",
        )
        .unwrap();
    let key_file = dir.path().join("web-key");
    let mut child = on(&db, dir.path())
        .args(["web", "--bind", "127.0.0.1:0", "--projects"])
        .arg(&projects)
        .arg("--key-file")
        .arg(&key_file)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let started: Value = serde_json::from_str(&line).unwrap();
    let viewer = Viewer {
        child,
        address: started["listening"].as_str().unwrap().to_owned(),
        key: std::fs::read_to_string(&key_file).unwrap(),
        key_file: key_file.clone(),
        session: String::new(),
        _db: db,
        _dir: dir,
    };
    let mut viewer = viewer;
    viewer.session = sign_in(&viewer);
    let text = wait_for_ledger(&viewer).1;
    let body = text.split_once("\r\n\r\n").unwrap().1;
    let value: Value = serde_json::from_str(body).unwrap();
    assert_eq!(value["ledger"]["available"], true, "{body}");
    assert_eq!(value["ledger"]["check"]["ok"], false, "{body}");
    assert!(value["ledger"]["stories"].is_null(), "{body}");
}

fn wait_for_ledger(viewer: &Viewer) -> (u16, String) {
    for _ in 0..100 {
        let reply = get(viewer, "/api/status");
        if reply.1.contains("\"available\":true") {
            return reply;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    panic!("the ledger was never read");
}

#[test]
fn it_refuses_to_listen_beyond_loopback() {
    let dir = tempfile::tempdir().unwrap();
    let db = scratch_pg::shared().database();
    let key_file = dir.path().join("web-key");
    let output = on(&db, dir.path())
        .args(["web", "--bind", "0.0.0.0:0", "--key-file"])
        .arg(&key_file)
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("loopback"));
    // Refused before any key is made.
    assert!(!key_file.exists());
}

#[test]
fn a_key_file_others_can_read_is_refused() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let db = scratch_pg::shared().database();
    let key_file = dir.path().join("web-key");
    std::fs::write(&key_file, "a".repeat(64)).unwrap();
    std::fs::set_permissions(&key_file, std::fs::Permissions::from_mode(0o644)).unwrap();
    let output = on(&db, dir.path())
        .args(["web", "--bind", "127.0.0.1:0", "--key-file"])
        .arg(&key_file)
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("read by others"));
}

/// A `gh` that answers the viewer's reads for one project with text written to attack the page.
const FAKE_GH: &str = r#"#!/bin/sh
case "$*" in
  *commits/HEAD*) echo 0123456789abcdef0123456789abcdef01234567 ;;
  *graphql*blame*) printf '[{"startingLine":1,"endingLine":2,"commit":{"committedDate":"2026-10-29T08:00:00Z","message":"<script>alert(6)</script>"}},{"startingLine":3,"endingLine":3,"commit":{"committedDate":"2026-10-30T12:00:00Z"}},{"startingLine":4,"endingLine":4,"commit":{"committedDate":"<img src=x onerror=alert(7)>"}}]' ;;
  *graphql*docs/roadmap.d*) printf '{"data":{"repository":{"object":{"entries":[{"name":"RAL-4.md","object":{"text":"- [ ] **RAL-4: From its own file <img src=x onerror=alert(9)>**\\n"}},{"name":"README.md","object":{"text":"- [ ] **RAL-5: not a story file**\\n"}}]}}}}' ;;
  *graphql*docs/muster/watchman*) printf '2026-11-03.md\n' ;;
  *graphql*docs/muster*) printf '2026-11-02.md\n2026-11-03.md\nnotes.md\n' ;;
  *contents/docs/muster/watchman/2026-11-03.md*) printf '<script>alert(8)</script> the whole muster' ;;
  *contents/docs/muster/2026-11-03.md*) printf '<script>alert(3)</script> the day went well' ;;
  *contents/docs/roadmap.md*) printf '## Open\n- [ ] **RAL-1: <img src=x onerror=alert(4)>**\n- [x] **RAL-2: Done.**\n- [x] **RAL-3: Dated by a hostile blame.**\n' ;;
  "pr list"*) printf '[{"number":7,"title":"<script>alert(5)</script>","mergedAt":"2026-11-03T00:00:00Z"}]' ;;
  *) echo "unexpected: $*" >&2; exit 1 ;;
esac
"#;

/// A `gh` for RAL-267, whose repositories each lack a readable roadmap: `o/none` has no such file,
/// `o/hidden` is a repository the token can't read, which GitHub also answers with a 404, and
/// `o/down` can't say whether it has the file.
const FAKE_GH_NO_ROADMAP: &str = r#"#!/bin/sh
case "$*" in
  *repos/o/hidden/*) echo "gh: Not Found (HTTP 404)" >&2; exit 1 ;;
  *name=hidden*file=*) echo unknown ;;
  *commits/HEAD*) echo 0123456789abcdef0123456789abcdef01234567 ;;
  *name=down*file=*) exit 1 ;;
  *file=*:r.md*) echo missing ;;
  *contents/r.md*) exit 1 ;;
  "pr list"*) printf '[{"number":7,"title":"A merge","mergedAt":"2026-11-03T00:00:00Z"}]' ;;
  *) exit 1 ;;
esac
"#;

/// The viewer's projects once `ready` holds for them.
#[cfg(unix)]
fn projects_when(viewer: &Viewer, ready: impl Fn(&Value) -> bool) -> Value {
    let mut value = Value::Null;
    for _ in 0..200 {
        let (status, text) = get(viewer, "/api/status");
        assert_eq!(status, 200);
        value = serde_json::from_str(text.split_once("\r\n\r\n").unwrap().1).unwrap();
        if ready(&value["projects"]) {
            return value["projects"].take();
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    panic!("never ready: {}", value["projects"]);
}

#[cfg(unix)]
#[test]
fn a_repository_without_a_roadmap_file_isn_t_a_failed_read() {
    let projects = r#"[
        {"name": "None", "prefix": "NONE", "repo": "o/none", "path": "r.md", "tick_meaning": "m"},
        {"name": "Down", "prefix": "DOWN", "repo": "o/down", "path": "r.md", "tick_meaning": "m"},
        {"name": "Hidden", "prefix": "HID", "repo": "o/hidden", "path": "r.md", "tick_meaning": "m"}]"#;
    let viewer = start_with(projects, Some(FAKE_GH_NO_ROADMAP));
    let rows = projects_when(&viewer, |rows| {
        rows[0]["read_at_ms"].is_number()
            && rows[1]["error"].is_string()
            && rows[2]["error"].is_string()
    });
    assert_eq!(rows[0]["no_roadmap"], "o/none has no r.md at 0123456");
    assert!(rows[0].get("error").is_none(), "{rows}");
    assert_eq!(rows[0]["merged"]["prs"][0]["title"], "A merge");
    // A failure GitHub didn't explain, and a repository that can't be read, still warn.
    for failed in [&rows[1], &rows[2]] {
        assert!(failed.get("no_roadmap").is_none(), "{rows}");
    }
}

#[cfg(unix)]
#[test]
fn a_project_page_s_summary_stories_and_pr_titles_arrive_only_as_json_data() {
    let projects = r#"[{"name": "Rally", "prefix": "RAL", "repo": "Castor-o7/rally",
        "path": "docs/roadmap.md", "tick_meaning": "Verified by the watchman",
        "day_notes": "docs/muster", "watchman_notes": "docs/muster/watchman"}]"#;
    let viewer = start_with(projects, Some(FAKE_GH));
    let mut value = Value::Null;
    for _ in 0..100 {
        let (status, text) = get(&viewer, "/api/status");
        assert_eq!(status, 200);
        value = serde_json::from_str(text.split_once("\r\n\r\n").unwrap().1).unwrap();
        if value["projects"][0]["summary"]["text"].is_string() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let project = &value["projects"][0];
    assert_eq!(project["summary"]["file"], "docs/muster/2026-11-03.md");
    assert_eq!(
        project["summary"]["text"],
        "<script>alert(3)</script> the day went well"
    );
    assert_eq!(
        project["stories"][0]["title"],
        "<img src=x onerror=alert(4)>"
    );
    assert_eq!(
        project["merged"]["prs"][0]["title"],
        "<script>alert(5)</script>"
    );
    // RAL-44: a ticked line gets the date of the commit that last changed it, as data only.
    assert_eq!(project["stories"][1]["last_changed"], "2026-10-30");
    assert!(
        project["stories"][2].get("last_changed").is_none(),
        "a date that isn't one is dropped"
    );
    assert!(
        project["stories"][0].get("last_changed").is_none(),
        "only ticked lines are dated"
    );
    assert!(
        !value.to_string().contains("alert(6)"),
        "commit messages aren't kept"
    );
    // The overview's writeup is the watchman's, from its own folder, never Rally's day summary.
    assert_eq!(
        value["muster_summary"]["file"],
        "docs/muster/watchman/2026-11-03.md"
    );
    assert_eq!(
        value["muster_summary"]["text"],
        "<script>alert(8)</script> the whole muster"
    );
    // RAL-251: a story's entry in its own file under docs/roadmap.d reaches the page as the file's
    // do, after them, counted in the ticks and the percent; a file not named for a story doesn't.
    assert_eq!(
        project["stories"][3]["title"],
        "From its own file <img src=x onerror=alert(9)>"
    );
    assert_eq!(project["stories"].as_array().unwrap().len(), 4, "{project}");
    assert_eq!(project["boxes"]["total"], 4, "{project}");
    assert_eq!(project["boxes"]["ticked"], 2, "{project}");
    for path in ["/", "/app.js"] {
        let page = get(&viewer, path).1;
        for attack in [
            "alert(3)", "alert(4)", "alert(5)", "alert(6)", "alert(7)", "alert(9)",
        ] {
            assert!(!page.contains(attack), "{path} carries {attack}");
        }
    }
}

#[test]
fn a_viewer_that_isnt_signed_in_is_refused() {
    let viewer = start();
    let host = viewer.address.clone();
    for path in ["/", "/api/status", "/app.js"] {
        let (status, text) = bare(&viewer, "GET", path, &host, "");
        assert_eq!(status, 401, "{path}");
        assert!(!text.contains("untrusted_text"), "{path}");
        let lower = text.to_lowercase();
        // The page with the box posts it, so it names its origin (RAL-83).
        let policy = if path == "/" {
            "same-origin"
        } else {
            "no-referrer"
        };
        assert!(
            lower.contains(&format!("referrer-policy: {policy}")),
            "{path}"
        );
        assert!(lower.contains("cache-control: no-store"), "{path}");
        // Neither a made-up session nor the long-lived key itself is a session.
        for cookie in ["0".repeat(64), viewer.key.clone()] {
            let extra = format!("Cookie: rally_view={cookie}\r\n");
            assert_eq!(bare(&viewer, "GET", path, &host, &extra).0, 401, "{path}");
        }
    }
    // The key in the address is no longer a way in.
    assert_eq!(
        bare(&viewer, "GET", &format!("/?key={}", viewer.key), &host, "").0,
        401
    );
}

#[test]
fn a_one_time_code_becomes_a_strict_session_cookie_once() {
    let viewer = start();
    let host = viewer.address.clone();
    let path = login(&viewer);
    let (status, text) = press_sign_in(&viewer, &path, "");
    assert_eq!(status, 303);
    let lower = text.to_lowercase();
    assert!(lower.contains("location: /\r\n"), "{text}");
    let cookie = lower
        .lines()
        .find(|line| line.starts_with("set-cookie:"))
        .unwrap()
        .to_owned();
    assert!(
        cookie.contains("httponly")
            && cookie.contains("samesite=strict")
            // 14 days, so that closing the browser doesn't end it.
            && cookie.contains("max-age=1209600"),
        "{cookie}"
    );
    // The cookie is a session, not the long-lived key, and no response carries the key.
    assert!(!text.contains(&viewer.key));
    let session = session_from(&text);
    assert_ne!(session, viewer.key.trim());
    let extra = format!("Cookie: rally_view={session}\r\n");
    let (status, page) = bare(&viewer, "GET", "/api/status", &host, &extra);
    assert_eq!(status, 200);
    assert!(!page.contains(&viewer.key));
    // A code works once.
    assert_eq!(press_sign_in(&viewer, &path, "").0, 401);
}

/// A code to paste is never in an address, which other accounts can read on the browser's command line, so it may last
/// longer than one that is.
#[test]
fn a_code_is_pasted_into_the_page() {
    let viewer = start_with_codes("[]", None, 1);
    let host = viewer.address.clone();
    let ask = |more: &str| {
        let extra = format!(
            "Authorization: Bearer {}\r\nContent-Length: 0\r\n{more}",
            viewer.key
        );
        let (status, text) = bare(&viewer, "POST", "/api/code", &host, &extra);
        assert_eq!(status, 200, "{text}");
        let body = text.split_once("\r\n\r\n").unwrap().1;
        serde_json::from_str::<Value>(&body[body.find('{').unwrap()..=body.rfind('}').unwrap()])
            .unwrap()
    };
    let in_address = ask("");
    assert_eq!(in_address["to_paste"], false);
    assert_eq!(in_address["expires_in_seconds"], 1);
    let code = ask("X-Rally-To-Paste: 1\r\n");
    assert_eq!(code["to_paste"], true);
    assert_eq!(code["expires_in_seconds"], 10);
    // The test signed in when it started.
    assert_eq!(code["signed_in"], true);

    for path in ["/", "/board", "/details"] {
        let (status, text) = bare(&viewer, "GET", path, &host, "");
        assert_eq!(status, 401, "{path}");
        assert!(text.contains("Paste the code from your terminal"), "{text}");
        assert!(!text.contains("REFUSED") && !text.contains("didn't work"));
        assert!(text.to_lowercase().contains("form-action 'self'"), "{text}");
    }
    std::thread::sleep(std::time::Duration::from_millis(1_200));
    let press = |code: &str| press_sign_in(&viewer, &format!("/?code={code}"), "");
    let old = press(in_address["code"].as_str().unwrap());
    assert_eq!(old.0, 401);
    assert!(
        old.1.contains("didn't work") && old.1.contains("Paste the code"),
        "{}",
        old.1
    );
    assert_eq!(press("nonsense").0, 401);
    // Copied with the white space around it.
    let code = code["code"].as_str().unwrap();
    assert_eq!(press(&format!("+%09{code}%20%0D%0A")).0, 303);
    assert_eq!(press(code).0, 401, "it works once");
}

#[test]
fn an_expired_code_is_refused() {
    let viewer = start_with_codes("[]", None, 1);
    let path = login(&viewer);
    std::thread::sleep(std::time::Duration::from_millis(1_200));
    assert_eq!(press_sign_in(&viewer, &path, "").0, 401);
}

/// RAL-73: Chrome fetched the code's address while it was pasted, and that spent the code before
/// the operator's visit. Opening the address, prefetched or not, now only shows the button.
#[test]
fn opening_a_codes_address_spends_nothing_and_only_the_button_signs_in() {
    let viewer = start();
    let path = login(&viewer);
    for extra in [
        "Sec-Purpose: prefetch\r\nSec-Fetch-Site: none\r\n",
        "Purpose: prefetch\r\n",
        "Sec-Purpose: prefetch;prerender\r\nSec-Fetch-Site: none\r\n",
        "Sec-Fetch-Site: none\r\n",
        "",
    ] {
        let (status, text) = bare(&viewer, "GET", &path, &viewer.address, extra);
        assert_eq!(status, 200, "{extra}: {text}");
        let lower = text.to_lowercase();
        assert!(!lower.contains("set-cookie"), "{extra}: {text}");
        assert!(lower.contains("text/html"), "{text}");
        assert!(
            text.contains(r#"<form method="post" action="/">"#),
            "{text}"
        );
        assert!(text.contains(code_of(&path)), "{text}");
        // Its policy lets only its own form post, back to this page.
        assert!(lower.contains("form-action 'self'"), "{text}");
        // And its form's POST carries this page's origin: under no-referrer, Chrome sends
        // `Origin: null`, which is refused, so the button never worked (RAL-83).
        assert!(lower.contains("referrer-policy: same-origin\r\n"), "{text}");
        assert!(
            text.contains(r#"<meta name="referrer" content="same-origin">"#),
            "{text}"
        );
        assert!(!lower.contains("no-referrer"), "{text}");
        assert!(lower.contains("default-src 'none'"), "{text}");
        assert!(lower.contains("frame-ancestors 'none'"), "{text}");
        assert!(!lower.contains("script-src"), "{text}");
    }
    // After all that, the code still works, once.
    let (status, text) = press_sign_in(&viewer, &path, "");
    assert_eq!(status, 303, "{text}");
    assert_eq!(press_sign_in(&viewer, &path, "").0, 401);
    // Every other page still allows no form at all.
    let (_, page) = get(&viewer, "/");
    assert!(page.to_lowercase().contains("form-action 'none'"), "{page}");
}

#[test]
fn the_sign_in_page_shows_nothing_but_a_code() {
    let viewer = start();
    // A request line can't hold a raw `<`, so attacks arrive percent-encoded; none is decoded.
    for offered in [
        "%3Cscript%3Ealert(1)%3C/script%3E".to_owned(),
        format!("{}%22%3E%3Cb%3E", "a".repeat(64)),
        "a".repeat(63),
        "g".repeat(64),
    ] {
        let path = format!("/?code={offered}");
        let (status, text) = bare(&viewer, "GET", &path, &viewer.address, "");
        assert_eq!(status, 401, "{offered}: {text}");
        assert!(text.contains("That code didn't work"), "{offered}: {text}");
        assert!(!text.contains(&offered), "{text}");
    }
}

#[test]
fn another_site_cant_press_the_button() {
    let viewer = start();
    let path = login(&viewer);
    let body = format!("code={}", code_of(&path));
    for from in [
        "Origin: http://evil.example\r\nSec-Fetch-Site: cross-site\r\n",
        // What a browser sends under no-referrer, or from a sandboxed or opaque page: still
        // refused, which is why the sign-in page mustn't be no-referrer (RAL-83).
        "Origin: null\r\n",
        "Origin: null\r\nSec-Fetch-Site: same-origin\r\n",
        "Sec-Fetch-Site: same-site\r\n",
    ] {
        let extra = format!(
            "{from}Content-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\n",
            body.len()
        );
        let (status, text) = bare_with_body(&viewer, "POST", "/", &viewer.address, &extra, &body);
        assert_eq!(status, 403, "{from}: {text}");
        assert!(!text.to_lowercase().contains("set-cookie"), "{text}");
    }
    // Refused before it was looked at, the code still works.
    assert_eq!(press_sign_in(&viewer, &path, "").0, 303);
}

/// The sign-in page's style is the one file anyone may read, and it's the same for everyone.
#[test]
fn only_the_sign_in_pages_style_is_served_before_signing_in() {
    let viewer = start();
    let (status, text) = bare(&viewer, "GET", "/sign-in.css", &viewer.address, "");
    assert_eq!(status, 200, "{text}");
    for path in ["/app.css", "/lantern.css", "/lantern.js", "/api/status"] {
        let (status, text) = bare(&viewer, "GET", path, &viewer.address, "");
        assert_eq!(status, 401, "{path}");
        assert!(text.contains("rally view"), "{text}");
    }
    let elsewhere = bare(&viewer, "GET", "/sign-in.css", "evil.example", "");
    assert_eq!(elsewhere.0, 403);
}

#[test]
fn a_huge_sign_in_body_is_refused() {
    let viewer = start();
    let body = format!("code={}", "a".repeat(4096));
    let extra = format!(
        "Content-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\n",
        body.len()
    );
    let (status, text) = bare_with_body(&viewer, "POST", "/", &viewer.address, &extra, &body);
    assert_eq!(status, 413, "{text}");
}

#[test]
fn only_rally_web_login_can_ask_for_a_code() {
    let viewer = start();
    let host = viewer.address.clone();
    let key = format!(
        "Authorization: Bearer {}\r\nContent-Length: 0\r\n",
        viewer.key
    );
    // A browser always says where a request came from, so a page can't ask for one.
    for from in [
        format!("Origin: http://{host}\r\n"),
        "Sec-Fetch-Site: same-origin\r\n".to_owned(),
    ] {
        let (status, text) = bare(&viewer, "POST", "/api/code", &host, &format!("{key}{from}"));
        assert_eq!(status, 403, "{from}");
        assert!(!text.contains("\"code\""));
    }
    let wrong = format!(
        "Authorization: Bearer {}\r\nContent-Length: 0\r\n",
        "0".repeat(64)
    );
    assert_eq!(bare(&viewer, "POST", "/api/code", &host, &wrong).0, 401);
    assert_eq!(
        bare(&viewer, "POST", "/api/code", &host, "Content-Length: 0\r\n").0,
        401
    );
}

#[test]
fn a_new_key_signs_every_browser_out() {
    let viewer = start();
    assert_eq!(get(&viewer, "/api/status").0, 200);
    let out = rally()
        .args(["web", "--new-key", "--key-file"])
        .arg(&viewer.key_file)
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(
        !String::from_utf8_lossy(&out.stdout)
            .contains(&std::fs::read_to_string(&viewer.key_file).unwrap())
    );
    assert_eq!(get(&viewer, "/api/status").0, 401);
    // The old key can't ask for a code either.
    let old = format!(
        "Authorization: Bearer {}\r\nContent-Length: 0\r\n",
        viewer.key
    );
    assert_eq!(
        bare(&viewer, "POST", "/api/code", &viewer.address, &old).0,
        401
    );
}

/// Stops the viewer and starts it again on the same ledger and key file, as a restart or deploy
/// does, and points `viewer` at the new one.
fn restart(viewer: &mut Viewer) {
    let _ = viewer.child.kill();
    let _ = viewer.child.wait();
    let projects = viewer._dir.path().join("projects.json");
    let mut child = on(&viewer._db, viewer._dir.path())
        .args(["web", "--bind", "127.0.0.1:0", "--projects"])
        .arg(&projects)
        .arg("--key-file")
        .arg(&viewer.key_file)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let started: Value = serde_json::from_str(&line).unwrap();
    viewer.child = child;
    viewer.address = started["listening"].as_str().unwrap().to_owned();
}

/// RAL-80: a restart signs no one out. Sessions are kept beside the key as hashes, in a private
/// file, and `--new-key` still signs everyone out, across a restart too.
#[test]
fn a_restart_keeps_browsers_signed_in_and_a_new_key_still_signs_them_out() {
    use std::os::unix::fs::PermissionsExt;
    let mut viewer = start();
    let second = sign_in(&viewer);
    let kept = viewer.key_file.with_file_name("web-key.sessions");
    let text = std::fs::read_to_string(&kept).unwrap();
    // Neither a session nor the key is in the file, only their hashes.
    for secret in [&viewer.session, &second, &viewer.key] {
        assert!(!text.contains(secret.trim()), "{text}");
    }
    let mode = std::fs::metadata(&kept).unwrap().permissions().mode();
    assert_eq!(mode & 0o077, 0, "the sessions file isn't private");

    restart(&mut viewer);
    assert_eq!(get(&viewer, "/api/status").0, 200);
    let other = format!("Cookie: rally_view={second}\r\n");
    assert_eq!(
        bare(&viewer, "GET", "/api/status", &viewer.address, &other).0,
        200
    );
    // A cookie that was never a session still isn't one.
    let made_up = format!("Cookie: rally_view={}\r\n", "ab".repeat(32));
    assert_eq!(
        bare(&viewer, "GET", "/api/status", &viewer.address, &made_up).0,
        401
    );

    let out = rally()
        .args(["web", "--new-key", "--key-file"])
        .arg(&viewer.key_file)
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(get(&viewer, "/api/status").0, 401);
    restart(&mut viewer);
    assert_eq!(get(&viewer, "/api/status").0, 401);
    // A sign-in under the new key holds across a restart.
    viewer.key = std::fs::read_to_string(&viewer.key_file).unwrap();
    viewer.session = sign_in(&viewer);
    restart(&mut viewer);
    assert_eq!(get(&viewer, "/api/status").0, 200);

    // A sessions file that isn't one signs no one in, and the viewer still starts.
    std::fs::write(&kept, "not json").unwrap();
    restart(&mut viewer);
    assert_eq!(get(&viewer, "/api/status").0, 401);
}

/// RAL-80: a kept session older than 14 days signs no one in after a restart, and only the newest
/// 32 sessions are kept.
#[test]
fn old_sessions_end_and_only_the_newest_are_kept() {
    let mut viewer = start();
    let second = sign_in(&viewer);
    let kept = viewer.key_file.with_file_name("web-key.sessions");
    let mut file: Value = serde_json::from_str(&std::fs::read_to_string(&kept).unwrap()).unwrap();
    let rows = file["signed_in"].as_array_mut().unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|row| row["made_at_ms"].as_u64().is_some()));
    // The first sign-in, 15 days ago.
    let made = rows[0]["made_at_ms"].as_u64().unwrap();
    rows[0]["made_at_ms"] = json!(made - 15 * 86_400_000);
    std::fs::write(&kept, file.to_string()).unwrap();
    restart(&mut viewer);
    assert_eq!(get(&viewer, "/api/status").0, 401, "15 days old");
    let newer = format!("Cookie: rally_view={second}\r\n");
    assert_eq!(
        bare(&viewer, "GET", "/api/status", &viewer.address, &newer).0,
        200
    );

    // 32 more sign-ins push the second out, and the file holds 32.
    let later: Vec<String> = (0..32).map(|_| sign_in(&viewer)).collect();
    assert_eq!(
        bare(&viewer, "GET", "/api/status", &viewer.address, &newer).0,
        401
    );
    for session in [&later[0], &later[31]] {
        let cookie = format!("Cookie: rally_view={session}\r\n");
        assert_eq!(
            bare(&viewer, "GET", "/api/status", &viewer.address, &cookie).0,
            200
        );
    }
    let file: Value = serde_json::from_str(&std::fs::read_to_string(&kept).unwrap()).unwrap();
    assert_eq!(file["signed_in"].as_array().unwrap().len(), 32);

    // As 0.1.0 kept them: those sign-ins end once.
    let older = json!({"sessions": file["signed_in"]});
    std::fs::write(&kept, older.to_string()).unwrap();
    restart(&mut viewer);
    let newest = format!("Cookie: rally_view={}\r\n", later[31]);
    let (status, _) = bare(&viewer, "GET", "/api/status", &viewer.address, &newest);
    assert_eq!(status, 401);
}

#[test]
fn a_request_the_browser_marks_as_from_another_site_is_refused_even_with_the_key() {
    let viewer = start();
    for site in ["cross-site", "same-site"] {
        let extra = format!("Sec-Fetch-Site: {site}\r\n");
        let (status, text) = raw(&viewer, "GET", "/api/status", &viewer.address, &extra);
        assert_eq!(status, 403, "{site}");
        assert!(!text.contains("untrusted_text"));
        // The refusal says how to sign in instead (RAL-88).
        assert!(text.contains("other sites can't read this page"), "{text}");
        assert!(
            text.contains("run `rally web --login` in a terminal"),
            "{text}"
        );
        assert!(text.contains("address bar, not from another page or a browser extension"));
    }
    for site in ["same-origin", "none"] {
        let extra = format!("Sec-Fetch-Site: {site}\r\n");
        assert_eq!(
            raw(&viewer, "GET", "/api/status", &viewer.address, &extra).0,
            200,
            "{site}"
        );
    }
}

/// The viewer's first line, from `rally web` started on `dir` with `args`, and the child to stop.
fn first_line(db: &Database, dir: &std::path::Path, args: &[&str]) -> (std::process::Child, Value) {
    let mut child = on(db, dir)
        .args(["web", "--bind", "127.0.0.1:0", "--key-file"])
        .arg(dir.join("web-key"))
        .args(args)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    (child, serde_json::from_str(&line).unwrap())
}

/// RAL-74: a whole rally ran with no DiscoSim page, because the viewer only read its built-in list
/// unless `--projects` was given. Now `projects.json` beside the pairing is read by default.
#[test]
fn the_projects_beside_the_pairing_are_read_by_default() {
    let db = scratch_pg::shared().database();
    // With none there, the built-in list.
    let dir = tempfile::tempdir().unwrap();
    let (mut child, started) = first_line(&db, dir.path(), &[]);
    child.kill().unwrap();
    child.wait().unwrap();
    assert_eq!(started["projects"], "built-in", "{started}");

    // With one there, that one.
    let dir = tempfile::tempdir().unwrap();
    let own = dir.path().join("projects.json");
    std::fs::write(&own, "[]").unwrap();
    let (mut child, started) = first_line(&db, dir.path(), &[]);
    child.kill().unwrap();
    child.wait().unwrap();
    assert_eq!(started["projects"], json!(own), "{started}");

    // --projects still wins over it.
    let other = dir.path().join("other.json");
    std::fs::write(&other, "[]").unwrap();
    let (mut child, started) =
        first_line(&db, dir.path(), &["--projects", other.to_str().unwrap()]);
    child.kill().unwrap();
    child.wait().unwrap();
    assert_eq!(started["projects"], json!(other), "{started}");
}

#[test]
fn a_broken_default_projects_file_is_an_error_not_the_built_in_list() {
    let db = scratch_pg::shared().database();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("projects.json"), "{not a list").unwrap();
    let output = on(&db, dir.path())
        .args(["web", "--bind", "127.0.0.1:0", "--key-file"])
        .arg(dir.path().join("web-key"))
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("projects.json") && stderr.contains("isn't a projects list"),
        "{stderr}"
    );
}

/// The body of a response, after its headers.
fn body_of(text: &str) -> &str {
    text.split_once("\r\n\r\n").map_or("", |(_, body)| body)
}

/// RAL-77: a past rally opens as its own board, as the ledger stood when it closed, rather than
/// as the whole ledger at that record.
#[test]
fn a_past_rally_opens_as_its_own_board() {
    let viewer = start_after("[]", None, 60, |db, dir| {
        let write = |args: &[&str]| {
            let out = on(db, dir)
                .args(["--credential", "a1", "--as", "frank-crocodile"])
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        write(&["ready", "DSM-1"]);
        write(&["claim", "--team", "crafty-wolverine", "DSM-1"]);
        write(&["ready", "RAL-1"]);
        write(&["claim", "--team", "rally", "RAL-1"]);
        write(&[
            "open-rally",
            "--name",
            "DiscoSim",
            "--project",
            "DSM",
            "--team",
            "crafty-wolverine",
        ]);
        write(&["ready", "DSM-2"]);
        write(&["claim", "--team", "silken-birch", "DSM-2"]);
        write(&["close-rally", "--note", "stood down"]);
        // After the close: not on its board.
        write(&["ready", "DSM-3"]);
    });
    let mut opened = None;
    for _ in 0..200 {
        let (_, text) = get(&viewer, "/api/status");
        if let Ok(status) = serde_json::from_str::<Value>(body_of(&text))
            && let Some(seq) = status["rally"]["past"][0]["opened_seq"].as_u64()
        {
            opened = Some(seq);
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let opened = opened.expect("the rallies were never read");
    let (status, text) = get(&viewer, &format!("/api/past?rally={opened}"));
    assert_eq!(status, 200, "{text}");
    let past: Value = serde_json::from_str(body_of(&text)).unwrap();
    let rally = &past["rally"];
    assert_eq!(rally["name"], "DiscoSim", "{past}");
    assert_eq!(rally["closed"], true);
    assert_eq!(rally["note"], "stood down");
    assert_eq!(past["as_of"], rally["closed_seq"], "it stands at the close");
    assert!(
        past["stories"].get("DSM-3").is_none(),
        "nothing after the close"
    );
    let mut stories: Vec<&str> = rally["board"]["stories"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    stories.sort_unstable();
    // DSM-1 was in flight when it opened; RAL-1 isn't its project's.
    assert_eq!(stories, ["DSM-1", "DSM-2"], "{rally}");
    // The open rally, or one that never was, has no past board.
    assert_eq!(
        get(&viewer, &format!("/api/past?rally={}", opened + 1)).0,
        404
    );
    assert_eq!(get(&viewer, "/api/past?rally=1&as_of=1").0, 400);
    assert_eq!(get(&viewer, "/api/past").0, 400);
    // A record number still shows the whole ledger then, with no board.
    let (status, text) = get(&viewer, &format!("/api/past?as_of={opened}"));
    assert_eq!(status, 200, "{text}");
    assert!(
        serde_json::from_str::<Value>(body_of(&text))
            .unwrap()
            .get("rally")
            .is_none()
    );
}

/// RAL-112: the page is stamped with a fingerprint of the page code the viewer serves, and every
/// status carries the same one, so a tab running other code can tell and reload.
#[test]
fn the_page_and_its_status_carry_the_same_page_code() {
    let viewer = start();
    let (status, text) = wait_for_ledger(&viewer);
    assert_eq!(status, 200);
    let value: Value = serde_json::from_str(body_of(&text)).unwrap();
    let code = value["page_code"]
        .as_str()
        .expect("the status names its page code");
    assert_eq!(code.len(), 16, "{code}");
    assert!(code.bytes().all(|b| b.is_ascii_hexdigit()), "{code}");
    let page = get(&viewer, "/").1;
    assert!(
        page.contains(&format!(
            r#"<meta name="rally-page-code" content="{code}">"#
        )),
        "{page}"
    );
    assert!(!page.contains("PAGE_CODE"), "the placeholder is replaced");
}

/// The Chrome command `RALLY_TEST_CHROME` names, or `None` to skip a browser test (RAL-84).
/// `RALLY_TEST_BROWSER_REQUIRED`, which CI sets, makes a missing browser a failure.
fn browser() -> Option<String> {
    let chrome = std::env::var("RALLY_TEST_CHROME")
        .ok()
        .filter(|command| !command.trim().is_empty());
    if chrome.is_none() {
        assert!(
            std::env::var_os("RALLY_TEST_BROWSER_REQUIRED").is_none(),
            "RALLY_TEST_BROWSER_REQUIRED is set, but RALLY_TEST_CHROME names no browser"
        );
        eprintln!("skipped: set RALLY_TEST_CHROME to sign in through a real browser (RAL-84)");
    }
    chrome
}

/// Signs in to `viewer` through the button in headless `chrome`, and with `probe`, a JavaScript
/// expression, evaluates it on the board afterwards. Returns what tests/browser/sign-in.mjs saw.
fn in_browser(viewer: &Viewer, chrome: &str, probe: Option<&str>) -> Value {
    in_browser_with(viewer, chrome, probe, None)
}

/// Like `in_browser`, and with `schemes` ("light,dark"), runs the probe again under each emulated
/// colour scheme, the results in `probes` by scheme (RAL-91).
fn in_browser_with(
    viewer: &Viewer,
    chrome: &str,
    probe: Option<&str>,
    schemes: Option<&str>,
) -> Value {
    in_browser_full(viewer, chrome, probe, schemes, None)
}

/// Like `in_browser`, in a window of `window` ("width,height") rather than the script's 1500x1000
/// (RAL-111).
fn in_browser_at(
    viewer: &Viewer,
    chrome: &str,
    probe: Option<&str>,
    window: Option<&str>,
) -> Value {
    in_browser_full(viewer, chrome, probe, None, window)
}

/// `in_browser` with each of its options: colour schemes (RAL-91) and a window size (RAL-111).
fn in_browser_full(
    viewer: &Viewer,
    chrome: &str,
    probe: Option<&str>,
    schemes: Option<&str>,
    window: Option<&str>,
) -> Value {
    let (ok, seen, stderr) = run_browser(viewer, chrome, probe, schemes, window);
    assert!(ok, "{seen}\n{stderr}");
    nothing_of_the_browser_survives(&seen);
    seen
}

/// Runs tests/browser/sign-in.mjs once, and gives whether it succeeded, what it printed (with
/// Chrome's own standard error on a failure, RAL-160) and its standard error. A retry after an
/// abort at start is said on this process's own standard error, which a test run doesn't capture,
/// so it shows in every CI log, never silently (RAL-160).
fn run_browser(
    viewer: &Viewer,
    chrome: &str,
    probe: Option<&str>,
    schemes: Option<&str>,
    window: Option<&str>,
) -> (bool, Value, String) {
    run_browser_env(viewer, chrome, probe, schemes, window, &[])
}

/// [`run_browser`], with variables set for the script, such as a stand-in coredumpctl (RAL-179).
fn run_browser_env(
    viewer: &Viewer,
    chrome: &str,
    probe: Option<&str>,
    schemes: Option<&str>,
    window: Option<&str>,
    env: &[(&str, &str)],
) -> (bool, Value, String) {
    let url = format!("http://{}{}", viewer.address, login(viewer));
    let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/browser/sign-in.mjs");
    let mut command = Command::new("node");
    command
        .arg(&script)
        .arg(&url)
        .args(chrome.split_whitespace());
    let probe_file = tempfile::NamedTempFile::new().unwrap();
    if let Some(probe) = probe {
        std::fs::write(probe_file.path(), probe).unwrap();
        command.env("RALLY_BROWSER_PROBE", probe_file.path());
    }
    if let Some(schemes) = schemes {
        command.env("RALLY_BROWSER_SCHEMES", schemes);
    }
    if let Some(window) = window {
        command.env("RALLY_BROWSER_WINDOW", window);
    }
    command.envs(env.iter().copied());
    // RAL-205: one real Chrome at a time. Tests run in parallel, and several flatpak Chromes
    // starting at once under load took one past its start limit. Held only while the browser
    // runs, not while the viewer starts, and a test that panicked holding it doesn't poison the
    // others.
    static ONE_CHROME: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let one = ONE_CHROME
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let output = command
        .output()
        .expect("node is needed to drive the browser");
    drop(one);
    let printed = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let seen: Value = serde_json::from_str(printed.trim())
        .unwrap_or_else(|_| panic!("the script printed no result: {printed}\n{stderr}"));
    // RAL-183: only a run of the real browser, with the real coredumpctl, says anything on the
    // test's own standard error, and says so first, so a line in ci-local's log is never a test's
    // stand-in. A test that fakes a crash asserts on the script's output itself.
    let real = browser().as_deref() == Some(chrome)
        && !env
            .iter()
            .any(|(name, _)| *name == "RALLY_BROWSER_COREDUMPCTL");
    const REAL: &str = "browser test: [real Chrome, real coredumpctl]";
    if let (true, Some(first)) = (real, seen.get("retried_after_abort")) {
        use std::io::Write;
        let _ = writeln!(
            std::io::stderr(),
            "{REAL} Chrome {} at start ({}) at {}, pid {} ({}), load {}, document \
             portal mounted: {}; tried once more (RAL-160); it said: {}",
            if first["status"] == 134 || first["status"] == "SIGABRT" {
                "aborted"
            } else {
                "crashed"
            },
            first["status"],
            first["at"].as_str().unwrap_or("?"),
            first["pid"],
            first["pid_is"].as_str().unwrap_or("?"),
            first["loadavg"].as_str().unwrap_or("?"),
            first["doc_portal_mounted"],
            first["chrome_stderr"].as_str().unwrap_or("nothing")
        );
    }
    // RAL-179: a crash at teardown, and any Chrome core dumped during the run, reach the test's
    // own standard error, so ci-local's log carries them even when the test passes.
    for line in stderr
        .lines()
        .filter(|line| real && line.contains("(RAL-179)"))
    {
        use std::io::Write;
        let _ = writeln!(std::io::stderr(), "{REAL} {line}");
    }
    (output.status.success(), seen, stderr)
}

/// A stand-in for Chrome's command (RAL-160): a script that, until it has been run `aborts` times,
/// says a fake assertion on standard error and exits with `status`; after that it runs the real
/// command it's given. The command line for the test, with the real browser after it.
fn chrome_that_fails(dir: &std::path::Path, aborts: u32, status: u32, chrome: &str) -> String {
    let script = dir.join("fake-chrome");
    let counter = dir.join("runs");
    rally::script::write(
        &script,
        format!(
            "#!/bin/sh\nn=$(cat {counter} 2>/dev/null || echo 0)\necho $((n + 1)) > {counter}\n\
             if [ \"$n\" -lt {aborts} ]; then\n  \
             echo \"fake zypak: Assertion 'bus' failed (run $((n + 1)))\" >&2\n  \
             date +%s%6N > {crashed_at}\n  exit {status}\nfi\n\
             exec \"$@\"\n",
            counter = counter.display(),
            crashed_at = dir.join("crashed_at").display()
        ),
    )
    .unwrap();
    format!("{} {chrome}", script.display())
}

/// RAL-160: Chrome aborting at start is tried once more, and said; the retry's run is the test's.
#[test]
fn an_abort_at_start_is_tried_once_more_and_said() {
    let Some(chrome) = browser() else { return };
    let viewer = start();
    let dir = tempfile::tempdir().unwrap();
    let once = chrome_that_fails(dir.path(), 1, 134, &chrome);
    let (ok, seen, stderr) = run_browser(&viewer, &once, None, None, None);
    assert!(ok, "{seen}\n{stderr}");
    assert_eq!(seen["retried_after_abort"]["status"], 134, "{seen}");
    // What the lamplighter needs to find it in the machine's own records.
    let first = &seen["retried_after_abort"];
    assert!(
        first["at"]
            .as_str()
            .is_some_and(|at| at.ends_with('Z') && at.len() == 20),
        "{seen}"
    );
    assert!(first["pid"].as_u64().is_some(), "{seen}");
    assert!(first["pid_is"].is_string(), "{seen}");
    assert_eq!(
        first["loadavg"]
            .as_str()
            .unwrap_or_default()
            .split(' ')
            .count(),
        3,
        "{seen}"
    );
    assert!(first["doc_portal_mounted"].is_boolean(), "{seen}");
    assert!(
        seen["retried_after_abort"]["chrome_stderr"]
            .as_str()
            .unwrap_or_default()
            .contains("Assertion 'bus' failed (run 1)"),
        "{seen}"
    );
    assert!(
        stderr.contains("Chrome aborted at start (134) at ") && stderr.contains("trying once more"),
        "{stderr}"
    );
    assert_eq!(seen["after"]["status"], 200, "the retry signed in: {seen}");
    nothing_of_the_browser_survives(&seen);
}

/// RAL-179: a segfault at start (139, as flatpak's launcher gives Chrome's SIGSEGV) gets the same
/// one stated retry; a second fails, so a Chrome that crashes every time still fails the test.
#[test]
fn a_segfault_at_start_is_tried_once_more_and_a_second_fails() {
    let Some(chrome) = browser() else { return };
    let viewer = start();
    let dir = tempfile::tempdir().unwrap();
    let once = chrome_that_fails(dir.path(), 1, 139, &chrome);
    // RAL-183: a stand-in coredumpctl lists a core at the moment the stand-in Chrome crashed, as
    // systemd would, with a pid the run never held: it's said as this run's crash, by its time.
    let cores = dir.path().join("coredumpctl");
    rally::script::write(&cores, format!(
            "#!/bin/sh\nt=$(cat {})\necho \"[{{\\\"time\\\":$t,\\\"pid\\\":999999,\\\"sig\\\":11,\\\"exe\\\":\\\"/app/extra/chrome\\\"}}]\"\n",
            dir.path().join("crashed_at").display()
        )).unwrap();
    let (ok, seen, stderr) = run_browser_env(
        &viewer,
        &once,
        None,
        None,
        None,
        &[("RALLY_BROWSER_COREDUMPCTL", cores.to_str().unwrap())],
    );
    assert!(ok, "{seen}\n{stderr}");
    assert_eq!(seen["retried_after_abort"]["status"], 139, "{seen}");
    assert!(
        stderr.contains(
            "pid 999999 (within 2 s of this run's own crash at start, so most likely that one), \
             SIGSEGV"
        ),
        "{stderr}"
    );
    assert!(
        stderr.contains("Chrome crashed at start (139) at ") && stderr.contains("trying once more"),
        "{stderr}"
    );
    assert_eq!(seen["after"]["status"], 200, "the retry signed in: {seen}");
    nothing_of_the_browser_survives(&seen);

    let other = tempfile::tempdir().unwrap();
    let always = chrome_that_fails(other.path(), 99, 139, &chrome);
    let (ok, seen, _) = run_browser(&viewer, &always, None, None, None);
    assert!(!ok, "{seen}");
    assert_eq!(
        seen["error"], "Chrome crashed at start twice (139, then 139)",
        "{seen}"
    );
    assert_eq!(
        std::fs::read_to_string(other.path().join("runs"))
            .unwrap()
            .trim(),
        "2",
        "tried once more, and only once"
    );
    nothing_of_the_browser_survives(&seen);
}

/// RAL-179: Chrome crashing as it's closed, after the run has its answer, is said on standard
/// error, with each Chrome core coredumpctl lists since the run began; the result stands.
#[test]
fn a_crash_at_teardown_is_said_and_the_result_stands() {
    let Some(chrome) = browser() else { return };
    let viewer = start();
    let dir = tempfile::tempdir().unwrap();
    // Runs the real browser, then exits as a launcher does whose Chrome segfaulted on closing.
    let wrapper = dir.path().join("crashes-on-close");
    rally::script::write(&wrapper, "#!/bin/sh\n\"$@\"\nexit 139\n").unwrap();
    // A stand-in coredumpctl: one Chrome core of another process, and a core that isn't Chrome's.
    let cores = dir.path().join("coredumpctl");
    rally::script::write(&cores, "#!/bin/sh\necho '[{\"time\":1000000,\"pid\":999999,\"sig\":11,\"exe\":\"/app/extra/chrome\"},\
         {\"time\":1000000,\"pid\":999998,\"sig\":11,\"exe\":\"/usr/bin/node\"}]'\n").unwrap();
    let command = format!("{} {chrome}", wrapper.display());
    let (ok, seen, stderr) = run_browser_env(
        &viewer,
        &command,
        None,
        None,
        None,
        &[("RALLY_BROWSER_COREDUMPCTL", cores.to_str().unwrap())],
    );
    assert!(ok, "the run's answer stands: {seen}\n{stderr}");
    assert_eq!(seen["after"]["status"], 200, "{seen}");
    assert!(
        stderr.contains("Chrome crashed at teardown (139) at ")
            && stderr.contains("the result stands; the end of what it said: \""),
        "{stderr}"
    );
    assert!(
        stderr.contains(
            "a Chrome core was dumped at 1970-01-01T00:00:01Z, pid 999999 (not one of this run's \
             processes, so perhaps a run alongside), SIGSEGV, /app/extra/chrome (RAL-179)"
        ),
        "{stderr}"
    );
    assert!(!stderr.contains("/usr/bin/node"), "{stderr}");
    nothing_of_the_browser_survives(&seen);
}

/// RAL-160: a second abort fails, with what Chrome said both times; and an exit at start that
/// isn't an abort isn't tried again, and says what Chrome said.
#[test]
fn a_second_abort_or_another_exit_fails_with_what_chrome_said() {
    let Some(chrome) = browser() else { return };
    let viewer = start();
    let dir = tempfile::tempdir().unwrap();
    let always = chrome_that_fails(dir.path(), 99, 134, &chrome);
    let (ok, seen, _) = run_browser(&viewer, &always, None, None, None);
    assert!(!ok, "{seen}");
    assert_eq!(
        seen["error"], "Chrome aborted at start twice (134, then 134)",
        "{seen}"
    );
    assert!(
        seen["chrome_stderr"]
            .as_str()
            .unwrap_or_default()
            .contains("(run 2)"),
        "{seen}"
    );
    assert!(
        seen["retried_after_abort"]["chrome_stderr"]
            .as_str()
            .unwrap_or_default()
            .contains("(run 1)"),
        "{seen}"
    );
    nothing_of_the_browser_survives(&seen);

    let other = tempfile::tempdir().unwrap();
    let exits = chrome_that_fails(other.path(), 99, 1, &chrome);
    let (ok, seen, stderr) = run_browser(&viewer, &exits, None, None, None);
    assert!(!ok, "{seen}");
    assert_eq!(
        seen["error"], "the browser exited with 1 before the page loaded",
        "{seen}"
    );
    assert!(
        seen["exit"]["at"].is_string() && seen["exit"]["loadavg"].is_string(),
        "{seen}"
    );
    assert!(seen.get("retried_after_abort").is_none(), "{seen}");
    assert!(
        seen["chrome_stderr"]
            .as_str()
            .unwrap_or_default()
            .contains("(run 1)"),
        "{seen}"
    );
    assert_eq!(
        std::fs::read_to_string(other.path().join("runs"))
            .unwrap()
            .trim(),
        "1"
    );
    assert!(!stderr.contains("trying once more"), "{stderr}");
    nothing_of_the_browser_survives(&seen);
}

/// RAL-97: once the script has ended, no profile it used is left, under the host's /tmp or a
/// flatpak sandbox's, and no browser still runs on one. Each run under flatpak once left a whole
/// headless Chrome and a 170 MB profile in $XDG_RUNTIME_DIR, until that tmpfs filled (2026-11-06).
///
/// RAL-150: patient, but not forgiving. Under load (a DiscoSim sweep took Murph to 17-20) a closed
/// Chrome can take seconds to be gone, and a check that looked once failed merges for it. So each
/// is waited for, up to [`BROWSER_GONE_WITHIN`]; one still there then is killed, and only one that
/// survives that fails the test, so a browser is never left running either way.
fn nothing_of_the_browser_survives(seen: &Value) {
    let profiles = seen["profiles"]
        .as_array()
        .expect("the script names its profiles");
    assert!(!profiles.is_empty(), "{seen}");
    for profile in profiles {
        let profile = profile.as_str().unwrap();
        // A browser on it has the profile's own name in its command line, wherever it was put.
        let name = std::path::Path::new(profile)
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let running = || {
            let still = Command::new("pgrep")
                .args(["-f", "--", &name])
                .output()
                .unwrap();
            String::from_utf8_lossy(&still.stdout).trim().to_owned()
        };
        let gone = |within: std::time::Duration| {
            let until = std::time::Instant::now() + within;
            while !running().is_empty() && std::time::Instant::now() < until {
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            running().is_empty()
        };
        if !gone(BROWSER_GONE_WITHIN) {
            let lingering = running();
            let _ = Command::new("pkill")
                .args(["-KILL", "-f", "--", &name])
                .status();
            assert!(
                gone(std::time::Duration::from_secs(5)),
                "a browser still runs on {name} even after being killed: {lingering}"
            );
            eprintln!(
                "a browser on {name} took longer than {BROWSER_GONE_WITHIN:?} to go and was killed"
            );
        }
        // The script removes the profile once its browser has gone.
        let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::path::Path::new(profile).exists() && std::time::Instant::now() < until {
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        // One its browser wrote back to while being killed is removed here, and only one that
        // can't be fails.
        if std::path::Path::new(profile).exists() {
            eprintln!("{profile} outlived its browser and is removed here");
            let _ = std::fs::remove_dir_all(profile);
        }
        assert!(
            !std::path::Path::new(profile).exists(),
            "{profile} was left behind and can't be removed"
        );
    }
}

/// How long a browser that's been closed is given to be gone before it's killed (RAL-150).
const BROWSER_GONE_WITHIN: std::time::Duration = std::time::Duration::from_secs(20);

/// RAL-112: in a real browser, the page knows the code it runs, doesn't reload while the viewer
/// serves the same code, reloads once when it serves other code, and never twice for one code.
#[test]
fn a_tab_reloads_once_when_the_viewer_serves_new_page_code() {
    let Some(chrome) = browser() else { return };
    let viewer = start();
    let probe = r##"(async () => {
      const status = await (await fetch("/api/status", { cache: "no-store" })).json();
      sessionStorage.removeItem("rally-reloaded-for");
      const same = reloadForNewCode(status);
      sessionStorage.setItem("rally-reloaded-for", "0123456789abcdef");
      const again = reloadForNewCode({ page_code: "0123456789abcdef" });
      sessionStorage.removeItem("rally-reloaded-for");
      let reloads = 0;
      const changed = reloadForNewCode({ page_code: "fedcba9876543210" }, () => { reloads += 1; });
      const twice = reloadForNewCode({ page_code: "fedcba9876543210" }, () => { reloads += 1; });
      return { pageCode: PAGE_CODE, serving: status.page_code, same, again, changed, twice, reloads,
               remembered: sessionStorage.getItem("rally-reloaded-for") };
    })()"##;
    let seen = in_browser(&viewer, &chrome, Some(probe));
    let probe = &seen["probe"];
    assert_eq!(probe["pageCode"], probe["serving"], "{seen}");
    assert_eq!(probe["same"], false, "the same code doesn't reload: {seen}");
    assert_eq!(probe["again"], false, "never twice for one code: {seen}");
    assert_eq!(probe["changed"], true, "new code reloads: {seen}");
    assert_eq!(probe["twice"], false, "and only once: {seen}");
    assert_eq!(probe["reloads"], 1, "{seen}");
    assert_eq!(probe["remembered"], "fedcba9876543210", "{seen}");
}

/// RAL-84: sign in through the button in a real headless Chrome, as the operator does. RAL-83's
/// bug, Chrome's own `Origin: null` under a no-referrer page, passed every curl-driven test here.
/// It runs when `RALLY_TEST_CHROME` names a Chrome command (for example `google-chrome`, or
/// `flatpak run com.google.Chrome`), with Node 22 or later on the path; CI sets it, and sets
/// `RALLY_TEST_BROWSER_REQUIRED` so it can't be skipped there.
#[test]
fn a_real_browser_signs_in_through_the_button() {
    let Some(chrome) = browser() else { return };
    let viewer = start();
    let seen = in_browser(&viewer, &chrome, None);
    // Opening the address showed the button and spent nothing.
    assert_eq!(seen["codePage"]["button"], true, "{seen}");
    assert_eq!(seen["codePage"]["referrer"], "same-origin", "{seen}");
    // Pressing it signed the browser in: the board, and its data, are served.
    assert_eq!(seen["after"]["path"], "/", "{seen}");
    assert_eq!(seen["after"]["status"], 200, "{seen}");
    assert!(
        !seen["after"]["text"]
            .as_str()
            .unwrap_or_default()
            .contains("other sites can't read this page"),
        "{seen}"
    );
}

/// RAL-282: the main screen draws the open rally from the ledger, says what it doesn't know, takes
/// the keyboard, and runs nothing an agent wrote.
#[test]
fn the_main_screen_draws_the_open_rally() {
    let Some(chrome) = browser() else { return };
    let viewer = start_after("[]", None, 60, |db, dir| {
        let run = |args: &[&str]| {
            let out = on(db, dir)
                .args(["--credential", "a1", "--as", "team-1"])
                .args(args)
                .output()
                .unwrap();
            let why = String::from_utf8_lossy(&out.stderr);
            assert!(out.status.success(), "{args:?}: {why}");
        };
        run(&[
            "open-rally",
            "--name",
            "Launch",
            "--project",
            "APP",
            "--team",
            "team-1",
        ]);
        run(&[
            "new-story",
            "APP",
            "--title",
            ATTACK,
            "--roadmap",
            "/dev/null",
        ]);
        run(&[
            "new-story",
            "APP",
            "--title",
            "Second",
            "--roadmap",
            "/dev/null",
        ]);
        run(&["claim", "APP-1", "--team", "team-1"]);
    });
    let probe = r##"(async () => {
        const until = Date.now() + 20000;
        while (!document.querySelector(".seg") && Date.now() < until) await new Promise((r) => setTimeout(r, 50));
        const middle = () => document.getElementById("middle").innerText;
        const text = document.body.innerText;
        const whole = middle();
        const segments = [...document.querySelectorAll(".seg")];
        // A page in the background gets no focus events, so this points at the first piece instead.
        segments[0].dispatchEvent(new MouseEvent("mouseenter"));
        const first = middle();
        segments[0].focus();
        segments[0].dispatchEvent(new KeyboardEvent("keydown", { key: "ArrowRight", bubbles: true }));
        const second = document.activeElement.getAttribute("aria-label");
        const fills = segments.map((segment) => segment.getAttribute("fill"));
        const markup = document.querySelectorAll("#sky img, #sky script").length;
        const asked = performance.getEntriesByType("resource").map((entry) => new URL(entry.name).pathname);
        const order = asked.filter((path) => path.startsWith("/api/")).slice(0, 2);
        const goals = document.querySelectorAll(".goal").length;
        return { text, whole, first, second, fills, markup, order, goals };
    })()"##;
    let (ok, seen, stderr) = run_browser_env(
        &viewer,
        &chrome,
        Some(probe),
        None,
        None,
        &[("RALLY_BROWSER_PAGE", "/")],
    );
    assert!(ok, "{seen}\n{stderr}");
    let probe = &seen["probe"];
    let has = |key: &str, text: &str| {
        let whole = probe[key].as_str().unwrap_or_default();
        assert!(whole.contains(text), "{key} has no {text:?}: {seen}");
    };
    has("text", "Launch");
    has("text", "Not known");
    has("text", "Claimed");
    has("whole", "of 2 verified");
    has("first", ATTACK);
    has("second", "Second");
    assert_eq!(probe["fills"], json!(["url(#h-claimed)", "none"]), "{seen}");
    // A story added while the page loads shows in seconds, not at the next full read.
    assert_eq!(
        probe["order"],
        json!(["/api/fresh", "/api/status"]),
        "{seen}"
    );
    // Its one goal has no name of its own, only the prefix APP.
    assert_eq!(probe["goals"], 0, "{seen}");
    assert_eq!(probe["markup"], 0, "{seen}");

    // RAL-349: the ring can be swapped for a table of the same stories, with the count and the Watchman's
    // line kept, and back again. The browser keeps the choice.
    let swap = r##"(async () => {
        const until = Date.now() + 20000;
        while (!document.querySelector(".seg") && Date.now() < until) await new Promise((r) => setTimeout(r, 50));
        const press = (name) => [...document.querySelectorAll(".switch button")].find((b) => b.textContent === name).click();
        const now = () => ({
            pressed: [...document.querySelectorAll(".switch button")].filter((b) => b.getAttribute("aria-pressed") === "true").map((b) => b.textContent),
            segments: document.querySelectorAll(".seg").length,
            rows: [...document.querySelectorAll("#stories tbody tr")].map((row) =>
                [row.cells[0].textContent, row.cells[1].textContent, row.cells[2].textContent, row.querySelector("small").textContent.split(" ")[0]]),
            middle: document.getElementById("middle").textContent,
            key: document.getElementById("key").textContent,
            kept: (document.cookie.split("; ").find((c) => c.startsWith("rally-lantern-view=")) || "").split("=")[1] || null,
        });
        const first = now();
        press("Table");
        const table = now();
        const focus = document.activeElement.textContent;
        const link = document.querySelector("#stories a").getAttribute("href");
        const markup = document.querySelectorAll("#sky img, #sky script").length;
        press("Ring");
        return { first, table, focus, link, markup, back: now() };
    })()"##;
    let (ok, seen, stderr) = run_browser_env(
        &viewer,
        &chrome,
        Some(swap),
        None,
        None,
        &[("RALLY_BROWSER_PAGE", "/")],
    );
    assert!(ok, "{seen}\n{stderr}");
    let probe = &seen["probe"];
    let (first, table) = (&probe["first"], &probe["table"]);
    assert_eq!(first["pressed"], json!(["Ring"]), "{seen}");
    assert_eq!(first["segments"], 2, "{seen}");
    assert_eq!(first["kept"], json!(null), "{seen}");
    assert_eq!(table["pressed"], json!(["Table"]), "{seen}");
    assert_eq!(table["segments"], 0, "{seen}");
    assert_eq!(table["kept"], "table", "{seen}");
    assert_eq!(
        table["rows"],
        json!([
            ["APP-1", ATTACK, "team-1", "Claimed"],
            ["APP-2", "Second", "", "Ready"]
        ]),
        "{seen}"
    );
    assert_eq!(table["middle"], first["middle"], "{seen}");
    assert_eq!(table["key"], first["key"], "{seen}");
    assert_eq!(probe["link"], "/details#/story/APP-1", "{seen}");
    assert_eq!(probe["markup"], 0, "{seen}");
    assert_eq!(probe["back"], *first, "{seen}");

    // RAL-283: the Board names the same stories, each in its column, and opens their details.
    let board = r##"(async () => {
        const until = Date.now() + 20000;
        while (!document.querySelector("#columns li") && Date.now() < until) await new Promise((r) => setTimeout(r, 50));
        return {
            columns: [...document.querySelectorAll("#columns section")].map((s) =>
                [s.querySelector("h2").firstChild.textContent, ...[...s.querySelectorAll("a")].map((a) => a.textContent)]),
            link: document.querySelector("#columns a").getAttribute("href"),
            here: document.querySelector("nav [aria-current]").textContent,
            markup: document.querySelectorAll("#sky img, #sky script").length,
        };
    })()"##;
    let (ok, seen, stderr) = run_browser_env(
        &viewer,
        &chrome,
        Some(board),
        None,
        None,
        &[("RALLY_BROWSER_PAGE", "/board")],
    );
    assert!(ok, "{seen}\n{stderr}");
    assert_eq!(
        seen["probe"],
        json!({
            "columns": [["Ready", "Second"], ["Claimed or sent back", ATTACK], ["In review"], ["Verified"]],
            "link": "/details#/story/APP-2", "here": "Board", "markup": 0,
        }),
        "{seen}"
    );
}

/// RAL-301: a closed rally says what was planned and never started, by name, on each page, beside a count
/// that stays as it was. Names are text, whatever they hold.
#[test]
fn a_closed_rally_names_what_was_planned_and_never_started() {
    const ATTACK: &str = "<img src=x onerror=alert(1)>";
    let titles = || {
        let more = (2..=12).map(|n| format!("Story {n}"));
        std::iter::once(ATTACK.to_owned())
            .chain(more)
            .collect::<Vec<_>>()
    };
    let Some(chrome) = browser() else { return };
    let viewer = start_after("[]", None, 60, |db, dir| {
        let write = |args: &[&str]| {
            let out = on(db, dir)
                .args(["--credential", "a1", "--as", "author"])
                .args(args)
                .output()
                .unwrap();
            let why = String::from_utf8_lossy(&out.stderr);
            assert!(out.status.success(), "{args:?}: {why}");
        };
        for title in titles() {
            write(&[
                "new-story",
                "APP",
                "--title",
                &title,
                "--roadmap",
                "/dev/null",
            ]);
        }
        write(&["open-rally", "--name", "First", "--project", "APP"]);
        write(&["close-rally", "--note", "stood down"]);
    });
    let look = |page: &str, wait: &str, probe: &str| {
        let probe = format!(
            r##"(async () => {{
                const until = Date.now() + 20000;
                while (!document.querySelector("{wait}") && Date.now() < until) await new Promise((r) => setTimeout(r, 50));
                const texts = (what) => [...document.querySelectorAll(what)].map((n) => n.textContent);
                return {{ shown: {probe}, markup: document.querySelectorAll("img[src=x]").length }};
            }})()"##
        );
        let env = [("RALLY_BROWSER_PAGE", page)];
        let (ok, seen, stderr) = run_browser_env(&viewer, &chrome, Some(&probe), None, None, &env);
        assert!(ok, "{seen}\n{stderr}");
        assert_eq!(seen["probe"]["markup"], 0, "{page}: {seen}");
        seen["probe"]["shown"].clone()
    };
    for page in ["/", "/board"] {
        assert_eq!(
            look(
                page,
                ".planned",
                r##"[...texts("#middle .title"), ...texts(".planned p, .planned li")]"##
            ),
            json!([
                "No stories were started",
                "12 planned, not started",
                ATTACK,
                "Story 2",
                "Story 3",
                "and 9 more"
            ]),
            "{page}"
        );
    }
    let details = look("/details#/rally/13", ".planned", r##"texts(".planned")"##);
    assert_eq!(
        details,
        json!([format!(
            "12 planned, not started: APP-1 {ATTACK}; {}; and 2 more",
            (2..=10)
                .map(|n| format!("APP-{n} Story {n}"))
                .collect::<Vec<_>>()
                .join("; ")
        )])
    );
    // With some work done, the middle keeps its count, and the Board names the first ten.
    let counted = r##"(() => {
        const story = { id: "APP-9", title: "Done", state: "verified" };
        status.lantern = { ...status.lantern, total: 1, checked: 1, goals: [{ name: "APP", stories: [story] }] };
        draw(true);
        return texts("#middle p, #board > p, .planned p, .planned li");
    })()"##;
    let ring = look("/", ".planned", counted);
    let ring = ring.as_array().unwrap();
    assert!(
        ring.contains(&json!("of 1 verified")) && ring.contains(&json!("12 planned, not started")),
        "{ring:?}"
    );
    assert_eq!(
        look("/board", ".planned", counted),
        json!(
            [
                "1 of 1 verified".to_owned(),
                "12 planned, not started".to_owned()
            ]
            .into_iter()
            .chain(titles().into_iter().take(10))
            .chain(["and 2 more".to_owned()])
            .collect::<Vec<_>>()
        )
    );
}

/// With no rally yet, it doesn't send anyone to a Watchman's terminal that isn't there.
#[test]
fn before_a_rally_the_main_screen_says_where_the_watchman_is() {
    let Some(chrome) = browser() else { return };
    let viewer = start();
    let probe = r##"(async () => {
        const until = Date.now() + 20000;
        while (!document.querySelector("#middle .title") && Date.now() < until) await new Promise((r) => setTimeout(r, 50));
        return [{ running: true }, { running: null, not_started: "starting" }, { running: false }].map((watchman) => {
            status.lantern = { ...status.lantern, watchman: { waiting: 0, ...watchman } };
            draw(true);
            return [...document.querySelectorAll("#middle p")].map((line) => line.textContent);
        });
    })()"##;
    let (ok, seen, stderr) = run_browser_env(
        &viewer,
        &chrome,
        Some(probe),
        None,
        None,
        &[("RALLY_BROWSER_PAGE", "/")],
    );
    assert!(ok, "{seen}\n{stderr}");
    assert_eq!(
        seen["probe"],
        json!([
            [
                "No open rally",
                "Watchman",
                "Give the Watchman the work in its terminal."
            ],
            [
                "No open rally",
                "Watchman is starting",
                "Once it has started, give it the work in its terminal."
            ],
            [
                "No open rally",
                "Watchman isn't running",
                "Run rally in a terminal to start it, then give the Watchman the work."
            ],
        ]),
        "{seen}"
    );
}

/// After a restart, a team the Watchman hasn't started yet is only waiting; one that died is red (RAL-311).
#[test]
fn a_team_not_started_yet_isn_t_drawn_as_one_that_stopped() {
    let Some(chrome) = browser() else { return };
    let viewer = start();
    for (page, item) in [("/", "#teams li"), ("/board", "#columns li")] {
        let probe = format!(
            r##"(async () => {{
            const until = Date.now() + 20000;
            while (!status?.lantern && Date.now() < until) await new Promise((r) => setTimeout(r, 50));
            const story = {{ id: "APP-1", title: "One", state: "claimed", team: "team-1", at_ms: 1 }};
            const look = (team) => {{
                status.lantern = {{ ...status.lantern, phase: "open", total: 1, checked: 0,
                    goals: [{{ name: "APP", stories: [story] }}],
                    teams: [{{ name: "team-1", story: "APP-1", title: "One", state: "claimed", at_ms: 1, ...team }}] }};
                draw(true);
                const item = document.querySelector("{item}");
                return [[...item.querySelectorAll("small")].at(-1).textContent,
                    item.classList.contains("off") || !!item.querySelector(".wrong")];
            }};
            return [look({{ running: null, not_started: "waiting" }}), look({{ running: false }}),
                look({{ running: true, waiting_for_you: Date.now() - 200000 }}),
                look({{ running: true, waiting_for_you: Date.now() - 200000, not_begun: true }})];
        }})()"##
        );
        let (ok, seen, stderr) = run_browser_env(
            &viewer,
            &chrome,
            Some(&probe),
            None,
            None,
            &[("RALLY_BROWSER_PAGE", page)],
        );
        assert!(ok, "{seen}\n{stderr}");
        assert_eq!(
            seen["probe"],
            json!([
                ["Waiting for the Watchman to start it", false],
                ["Not running", true],
                ["Needs input, 3 min: rally attach team-1", false],
                ["Not begun, may need input: rally attach team-1", false]
            ]),
            "{page}: {seen}"
        );
    }
}

/// A click on a story opens it, though its project isn't listed and has no roadmap (RAL-312). What
/// agents wrote stays text.
#[test]
fn a_story_opens_on_a_page_of_its_own() {
    let sha = "0123456789abcdef0123456789abcdef01234567";
    let viewer = start_after("[]", None, 60, |db, dir| {
        let write = |credential: &str, name: &str, args: &[&str]| {
            let out = on(db, dir)
                .args(["--credential", credential, "--as", name])
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        let title = format!("Export {ATTACK}. Done when: it's saved");
        let evidence = format!("local:app@{sha}");
        write("a1", "watchman", &["new-story", "APP", "--title", &title]);
        write("a1", "team-1", &["claim", "APP-1", "--team", "team-1"]);
        let submit = [
            "submit",
            "APP-1",
            "--team",
            "team-1",
            "--evidence",
            &evidence,
        ];
        let untested = ["--untested", "Phones", "--not-checkable"];
        write("a1", "team-1", &[&submit[..], &untested].concat());
        let note = format!("Empty when there are no notes {ATTACK}");
        write("b2", "watchman", &["send-back", "APP-1", "--note", &note]);
        write(
            "a1",
            "team-1",
            &[
                "block",
                "--team",
                "team-1",
                "--story",
                "APP-1",
                "--on-team",
                "operator",
                "--note",
                "Which format?",
            ],
        );
    });
    let (code, text) = get(&viewer, "/api/story?id=APP-1");
    assert_eq!(code, 200, "{text}");
    assert_eq!(get(&viewer, "/api/story?id=APP-2").0, 404);
    for bad in ["", "?id=APP", "?id=../APP-1", "?id=APP-1&before=x"] {
        assert_eq!(get(&viewer, &format!("/api/story{bad}")).0, 400, "{bad}");
    }
    assert_eq!(
        bare(&viewer, "GET", "/api/story?id=APP-1", &viewer.address, "").0,
        401
    );

    let Some(chrome) = browser() else { return };
    let probe = r##"(async () => {
        const wait = async (ready) => {
            const until = Date.now() + 20000;
            while (!ready() && Date.now() < until) await new Promise((r) => setTimeout(r, 50));
        };
        const page = document.getElementById("story-page");
        await wait(() => page.querySelector(".story-history li"));
        const texts = (chosen) => [...page.querySelectorAll(chosen)].map((node) => node.textContent);
        const seen = {
            title: texts("h2"), test: texts(".story-test"), panels: texts("h3"), did: texts(".story-history b"),
            words: page.textContent, note: document.getElementById("focus-note").hidden,
            alone: document.getElementById("overview").hidden && document.getElementById("project-page").hidden,
            markup: page.querySelectorAll("img, script").length,
        };
        location.hash = "#/story/APP-2";
        await wait(() => page.querySelector(".warning"));
        return { ...seen, missing: texts(".warning") };
    })()"##;
    let (ok, seen, stderr) = run_browser_env(
        &viewer,
        &chrome,
        Some(probe),
        None,
        None,
        &[("RALLY_BROWSER_PAGE", "/details#/story/APP-1")],
    );
    assert!(ok, "{seen}\n{stderr}");
    let seen = &seen["probe"];
    assert_eq!(seen["title"], json!([format!("Export {ATTACK}")]), "{seen}");
    assert_eq!(seen["test"], json!(["Done when: it's saved"]), "{seen}");
    assert_eq!(
        seen["panels"],
        json!(["Send-back note", "Blockers", "Evidence", "History"])
    );
    assert_eq!(
        seen["did"],
        json!(["Sent back", "Submitted", "Claimed", "Created"]),
        "{seen}"
    );
    let words = seen["words"].as_str().unwrap();
    for part in [
        "Sent back",
        "Empty when there are no notes",
        "Waiting for the operator: Which format?",
        "Phones",
        sha,
    ] {
        assert!(words.contains(part), "{part}: {words}");
    }
    assert_eq!(
        (&seen["note"], &seen["alone"], &seen["markup"]),
        (&json!(true), &json!(true), &json!(0))
    );
    let missing = seen["missing"].to_string();
    assert!(missing.contains("APP-2 isn't in the ledger"), "{missing}");
}

/// "All services running" is said only when it is, and Rally can be reached (RAL-312).
#[test]
fn everything_is_running_is_said_only_when_it_is() {
    let Some(chrome) = browser() else { return };
    let viewer = start();
    let probe = r##"(async () => {
        const until = Date.now() + 20000;
        while (!status?.lantern && Date.now() < until) await new Promise((r) => setTimeout(r, 50));
        const team = (name, more) => ({ name, story: null, state: null, running: true, ...more });
        const look = (teams, more) => {
            status.lantern = { ...status.lantern, phase: "open", read_at_ms: Date.now(), parts: { ok: true, stopped: [] },
                lamplighter: { running: true, check: "fresh", at_ms: Date.now() }, watchman: { waiting: 0, running: true }, teams, ...more };
            draw(true);
            return document.querySelector("#lamplighter span").textContent;
        };
        const down = { running: false };
        const seen = [look([team("team-1")]), look([team("team-1"), team("team-2", down)]),
            look([team("team-1", down), team("team-2", down)]),
            look([team("team-1", { running: null, not_started: "waiting" })]),
            look([team("team-1")], { watchman: { waiting: 0, running: false } }),
            look([team("team-1", down)], { phase: "closed", closed_at_ms: 1 }),
            // RAL-345: it runs, and what it sends reaches nobody. A team that's down comes first.
            look([team("team-1")], { parts: { ok: true, stopped: [], unsent: ["Not told", "Ask it"] } })
                + "|" + document.querySelector("#lamplighter small").textContent,
            look([team("team-1", down)], { parts: { ok: true, stopped: [], unsent: ["Not told", "Ask it"] } })];
        look([team("team-1")]);
        problem = true;
        tick();
        seen.push(document.querySelector("#lamplighter div").textContent);
        problem = false;
        tick();
        seen.push(document.querySelector("#lamplighter span").textContent);
        return seen;
    })()"##;
    let (ok, seen, stderr) = run_browser_env(
        &viewer,
        &chrome,
        Some(probe),
        None,
        None,
        &[("RALLY_BROWSER_PAGE", "/")],
    );
    assert!(ok, "{seen}\n{stderr}");
    assert_eq!(
        seen["probe"],
        json!([
            "All services running",
            "team-2 isn't running",
            "2 teams aren't running",
            "Teams not started yet",
            "Watchman isn't running",
            "All services running",
            "Not told|Ask it",
            "team-1 isn't running",
            "Can't reach RallyRally may have stopped or restarted. Run rally view to open the dashboard.",
            "All services running"
        ]),
        "{seen}"
    );
}

/// RAL-334, with real key presses: Enter sends an answer once, and only when it's meant to.
#[test]
fn enter_sends_an_answer_once() {
    let Some(chrome) = browser() else { return };
    let viewer = start();
    let probe = r##"(async () => {
        const wait = async (test, what) => {
            const until = Date.now() + 20000;
            while (!test()) {
                if (Date.now() > until) throw new Error("never: " + what);
                await new Promise((r) => setTimeout(r, 20));
            }
        };
        const pause = (ms) => new Promise((r) => setTimeout(r, ms));
        await wait(() => status?.lantern, "a status");
        // The page's own polls would take the made-up question away.
        const sent = [];
        let reply = null;
        window.fetch = (path, options) => {
            if (path !== "/api/answer") return new Promise(() => {});
            sent.push(JSON.parse(options.body).answer);
            return new Promise((resolve, reject) => { reply = { resolve, reject }; });
        };
        const input = (method, params) => new Promise((done) => {
            window.inputDone = done;
            sendInput(JSON.stringify(["Input." + method, params]));
        });
        const enter = { key: "Enter", code: "Enter", windowsVirtualKeyCode: 13 };
        const down = (more) => input("dispatchKeyEvent", { type: "keyDown", text: "\r", ...enter, ...more });
        const up = () => input("dispatchKeyEvent", { type: "keyUp", ...enter });
        const press = async (more) => { await down(more); await up(); };
        const type = (text) => input("insertText", { text });
        const box = () => document.querySelector("[data-answer]");
        const answer = async (code, body) => {
            reply.resolve(new Response(JSON.stringify(body), { status: code }));
            await wait(() => !box() || !box().readOnly, "the reply");
        };
        const open = () => {
            status.answers = { available: true };
            status.tick = { available: true, token: "t" };
            status.lantern = { ...status.lantern, asks: [{ seq: 1, kind: "question", from: "team-1", text: "Which colour?", answerable: true }] };
            drafts.clear();
            drawAsks(true);
            document.querySelector("#asks button").click();
        };
        const seen = {};
        const step = (name) => { seen[name] = { sent: sent.splice(0), box: box() && box().value }; };

        open();
        seen.focused = document.activeElement === box();
        seen.says = document.getElementById(box().getAttribute("aria-describedby")).textContent;
        await press();
        await type("  ");
        await press();
        step("blank");

        open();
        await type("one");
        await press({ modifiers: 8 });
        await type("two");
        step("shift");

        await input("imeSetComposition", { text: "にほ", selectionStart: 2, selectionEnd: 2 });
        let composing = null;
        box().addEventListener("keydown", (event) => { composing = event.isComposing; }, { once: true });
        await down({ text: "" });
        await up();
        seen.midWord = composing;
        step("composing");

        open();
        await type("blue");
        await down();
        for (let i = 0; i < 5; i++) await down({ autoRepeat: true });
        await up();
        await press();
        step("held");
        // Someone else's answer came first. The same quick Enter mustn't replace it unread.
        await answer(409, { error: "Someone answered.", answer: { seq: 9, text: "red" } });
        await press();
        step("quick");
        seen.refused = document.querySelector("#asks form [role=status]").textContent;
        await pause(800);
        await press();
        step("again");
        reply.reject(new Error("gone"));
        await wait(() => !box().readOnly, "the failure");
        step("failed");
        seen.failed.says = document.querySelector("#asks form [role=status]").textContent;

        // By keyboard to the button, which sends too.
        const tab = { key: "Tab", code: "Tab", windowsVirtualKeyCode: 9 };
        await input("dispatchKeyEvent", { type: "keyDown", ...tab });
        await input("dispatchKeyEvent", { type: "keyUp", ...tab });
        seen.tab = document.activeElement.textContent;
        await press();
        step("button");
        await answer(200, {});
        step("done");
        return seen;
    })()"##;
    let (ok, seen, stderr) = run_browser_env(
        &viewer,
        &chrome,
        Some(probe),
        None,
        None,
        &[("RALLY_BROWSER_PAGE", "/")],
    );
    assert!(ok, "{seen}\n{stderr}");
    let p = &seen["probe"];
    assert_eq!(p["focused"], true, "{seen}");
    assert_eq!(p["says"], "Enter to send, Shift+Enter for a new line");
    assert_eq!(p["blank"], json!({"sent": [], "box": "  "}), "{seen}");
    assert_eq!(p["shift"], json!({"sent": [], "box": "one\ntwo"}), "{seen}");
    assert_eq!(
        p["midWord"], true,
        "the key came while a word was composed: {seen}"
    );
    assert_eq!(p["composing"]["sent"], json!([]), "{seen}");
    assert_eq!(
        p["held"],
        json!({"sent": ["blue"], "box": "blue"}),
        "{seen}"
    );
    assert_eq!(p["quick"], json!({"sent": [], "box": "blue"}), "{seen}");
    let refused = p["refused"].as_str().unwrap();
    assert!(refused.contains("“red”"), "{refused}");
    assert_eq!(p["again"]["sent"], json!(["blue"]), "{seen}");
    assert_eq!(p["failed"]["box"], "blue", "{seen}");
    let failed = p["failed"]["says"].as_str().unwrap();
    assert!(failed.contains("didn't reply"), "{failed}");
    assert_eq!(p["tab"], "Send", "{seen}");
    assert_eq!(p["button"]["sent"], json!(["blue"]), "{seen}");
    assert_eq!(p["done"], json!({"sent": [], "box": null}), "{seen}");
}

/// RAL-336: a tab that can't reach Rally says it may have stopped or started again, and to type `rally view`.
#[test]
fn a_tab_that_has_lost_rally_says_how_to_open_it() {
    let Some(chrome) = browser() else { return };
    let viewer = start();
    let probe = r##"(async () => {
        const until = Date.now() + 20000;
        while (!lastStatus && Date.now() < until) await new Promise((r) => setTimeout(r, 50));
        const had = document.getElementById("ledger").textContent.length > 0;
        // As a stopped viewer looks to the page: every fetch fails.
        window.fetch = () => Promise.reject(new TypeError("Failed to fetch"));
        await refresh();
        return {
            had,
            freshness: document.getElementById("freshness").textContent,
            ledger: document.getElementById("ledger").textContent,
        };
    })()"##;
    let (ok, seen, stderr) = run_browser_env(
        &viewer,
        &chrome,
        Some(probe),
        None,
        None,
        &[("RALLY_BROWSER_PAGE", "/details")],
    );
    assert!(ok, "{seen}\n{stderr}");
    let p = &seen["probe"];
    assert_eq!(p["had"], true, "the page drew before it lost Rally: {seen}");
    let freshness = p["freshness"].as_str().unwrap();
    let ledger = p["ledger"].as_str().unwrap();
    assert!(
        freshness.contains("Can't reach Rally") && freshness.contains("rally view"),
        "{freshness}"
    );
    assert!(
        ledger.contains("stopped or started again") && ledger.contains("rally view"),
        "{ledger}"
    );
}

/// RAL-90, in the browser: ages tick between polls, the live indicator shows, Verified is green
/// and In review amber, a commit in evidence is shortened with the whole of it in its title, and
/// IDs and ages don't wrap.
#[test]
fn the_board_keeps_its_ages_current_and_shows_commits_short() {
    let Some(chrome) = browser() else { return };
    let commit = "0123456789abcdef0123456789abcdef01234567";
    let viewer = start_after("[]", None, 60, |db, dir| {
        let write = |args: &[&str]| {
            let out = on(db, dir)
                .args(["--credential", "a1", "--as", "author"])
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        // An open rally fixes the board to RAL, whoever is on this machine's Muster roster.
        write(&[
            "open-rally",
            "--name",
            "test",
            "--project",
            "RAL",
            "--team",
            "rally",
        ]);
        write(&["ready", "RAL-1"]);
        write(&["claim", "RAL-1", "--team", "rally"]);
        let evidence = format!("Castor-o7/rally@{commit}");
        write(&[
            "submit",
            "RAL-1",
            "--team",
            "rally",
            "--evidence",
            &evidence,
            "--not-checkable",
        ]);
    });
    let probe = r##"(async () => {
      const ages = () => [...document.querySelectorAll(".age[data-ts]")].map((n) => n.textContent);
      const before = ages();
      await new Promise((r) => setTimeout(r, 2500));
      const after = ages();
      const commit = document.querySelector("code.commit");
      const colour = (name) => {
        const probe = document.createElement("i");
        probe.className = name;
        document.body.append(probe);
        const value = getComputedStyle(probe).backgroundColor;
        probe.remove();
        return value;
      };
      const firstCell = document.querySelector("#ledger td");
      const ageCell = document.querySelector("td.nowrap .age")?.parentElement;
      return {
        before, after,
        freshness: document.getElementById("freshness").textContent,
        freshnessClass: document.getElementById("freshness").className,
        commit: commit && { text: commit.textContent, title: commit.title },
        verified: colour("s-verified"),
        inReview: colour("s-in_review"),
        firstCellWraps: firstCell ? getComputedStyle(firstCell).whiteSpace : null,
        ageCellWraps: ageCell ? getComputedStyle(ageCell).whiteSpace : null,
        // RAL-96: a state shows once, as a dot and its name.
        stateCell: (() => {
          // The board's table, not the Activity strip's lines (RAL-140).
          const pill = document.querySelector("#ledger table .state-pill");
          const cell = pill?.closest("td");
          const header = cell && cell.closest("table").querySelectorAll("th")[cell.cellIndex];
          return pill && { text: cell.textContent.trim(), dot: Boolean(pill.querySelector(".dot.s-in_review")),
            header: header?.querySelector(".label")?.textContent || null };
        })(),
      };
    })()"##;
    let seen = in_browser(&viewer, &chrome, Some(probe));
    let probe = &seen["probe"];
    assert_eq!(seen["after"]["status"], 200, "{seen}");
    // RAL-190: the probe starts once the board has drawn, so its first read has the ages to read.
    assert_eq!(seen["firstDraw"], "drawn", "{seen}");
    // Some age moved on by itself between polls, with nothing redrawn.
    let before = probe["before"].as_array().unwrap();
    let after = probe["after"].as_array().unwrap();
    assert!(!before.is_empty(), "{probe}");
    assert_eq!(before.len(), after.len(), "{probe}");
    assert_ne!(before, after, "the ages stood still: {probe}");
    let freshness = probe["freshness"].as_str().unwrap();
    assert!(
        freshness.contains("Live") && freshness.contains("updated"),
        "{probe}"
    );
    assert!(
        probe["freshnessClass"].as_str().unwrap().contains("live"),
        "{probe}"
    );
    // The commit is shortened, with the whole evidence in the title.
    assert_eq!(
        probe["commit"]["text"], "Castor-o7/rally@0123456",
        "{probe}"
    );
    assert_eq!(
        probe["commit"]["title"],
        format!("Castor-o7/rally@{commit}"),
        "{probe}"
    );
    // Verified is green and In review amber (light scheme).
    assert_eq!(probe["verified"], "rgb(22, 123, 38)", "{probe}");
    assert_eq!(probe["inReview"], "rgb(154, 90, 0)", "{probe}");
    assert_eq!(probe["firstCellWraps"], "nowrap", "{probe}");
    assert_eq!(probe["ageCellWraps"], "nowrap", "{probe}");
    // RAL-96: the state shows once, as its coloured dot and name, labelled declared while in review.
    // With only in-review stories, the State column is all declared, so it says so in its header
    // and not on the cell (RAL-93).
    assert_eq!(probe["stateCell"]["text"], "in review", "{probe}");
    assert_eq!(probe["stateCell"]["header"], "declared", "{probe}");
    assert_eq!(probe["stateCell"]["dot"], true, "{probe}");
}

/// RAL-91, in the browser: every bar's fill is coloured by what it measures, in both schemes. The
/// ledger's progress is one bar of Verified green, In review amber and Sent back pink; roadmap ticks,
/// which aren't a ledger state, have a neutral colour of their own, which the legend names; and so
/// green only ever means Verified. Before RAL-91 every fill was one blue, whatever it measured.
#[cfg(unix)]
#[test]
fn every_bar_is_coloured_by_what_it_measures() {
    let Some(chrome) = browser() else { return };
    let commit = "0123456789abcdef0123456789abcdef01234567";
    let projects = r#"[{"name": "Rally", "prefix": "RAL", "repo": "Castor-o7/rally",
        "path": "docs/roadmap.md", "tick_meaning": "Verified by the watchman"}]"#;
    let viewer = start_after(projects, Some(FAKE_GH), 60, |db, dir| {
        let write = |name: &str, args: &[&str]| {
            let out = on(db, dir)
                .args(["--credential", "a1", "--as", name])
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        write(
            "author",
            &[
                "open-rally",
                "--name",
                "test",
                "--project",
                "RAL",
                "--team",
                "rally",
            ],
        );
        let evidence = format!("Castor-o7/rally@{commit}");
        for story in ["RAL-1", "RAL-2", "RAL-3"] {
            write("author", &["ready", story]);
            write("author", &["claim", story, "--team", "rally"]);
            write(
                "author",
                &[
                    "submit",
                    story,
                    "--team",
                    "rally",
                    "--evidence",
                    &evidence,
                    "--not-checkable",
                ],
            );
        }
        write(
            "reader",
            &["verify", "RAL-1", "--note", "read it", "--commit", commit],
        );
        write("reader", &["send-back", "RAL-3", "--note", "no test"]);
        write("author", &["ready", "RAL-4"]);
    });
    let probe = r##"(async () => {
      // The roadmap is read in the background, so wait for the project's card to have both figures.
      const ready = () => document.querySelector(".roadmap .bar > .ticked")
        && document.querySelector(".roadmap .bar > .s-verified");
      for (let i = 0; i < 40 && !ready(); i++) {
        await refresh();
        await new Promise((r) => setTimeout(r, 250));
      }
      const colour = (node) => getComputedStyle(node).backgroundColor;
      const card = document.querySelector(".roadmap");
      return {
        fills: [...document.querySelectorAll(".bar > div")]
          .map((node) => ({ class: node.className, colour: colour(node), title: node.title })),
        keys: [...document.querySelectorAll(".legend i")]
          .map((node) => ({ class: node.className, colour: colour(node), text: node.parentElement.textContent })),
        card: card && [...card.querySelectorAll(".figure > .bar")]
          .map((bar) => [...bar.children].map((part) => part.className)),
      };
    })()"##;
    let seen = in_browser_with(&viewer, &chrome, Some(probe), Some("light,dark"));
    assert_eq!(seen["after"]["status"], 200, "{seen}");
    // The colours app.css gives each meaning, as Chrome computes them.
    let expected = |scheme: &str, class: &str| -> &'static str {
        match (scheme, class) {
            ("light", "ticked") => "rgb(81, 82, 86)",
            ("light", "s-ready") => "rgb(133, 134, 138)",
            ("light", "s-claimed") => "rgb(0, 103, 189)",
            ("light", "s-in_review") => "rgb(154, 90, 0)",
            ("light", "s-verified") => "rgb(22, 123, 38)",
            ("light", "s-sent_back") => "rgb(194, 23, 37)",
            ("dark", "ticked") => "rgb(157, 158, 162)",
            ("dark", "s-ready") => "rgb(103, 105, 108)",
            ("dark", "s-claimed") => "rgb(39, 168, 255)",
            ("dark", "s-in_review") => "rgb(230, 141, 0)",
            ("dark", "s-verified") => "rgb(0, 199, 52)",
            ("dark", "s-sent_back") => "rgb(255, 91, 89)",
            _ => panic!("a fill with no meaning: {class:?} ({scheme})"),
        }
    };
    for scheme in ["light", "dark"] {
        let probe = &seen["probes"][scheme];
        let fills = probe["fills"].as_array().unwrap();
        assert!(!fills.is_empty(), "{scheme}: {probe}");
        // Every fill on the page has exactly one meaning, drawn in that meaning's colour.
        for fill in fills {
            let class = fill["class"].as_str().unwrap();
            assert_eq!(fill["colour"], expected(scheme, class), "{scheme}: {fill}");
        }
        // The project's card: its ticks in the ticked colour, then the ledger's progress as Verified,
        // In review and Sent back, one story each, each segment titled with its count.
        assert_eq!(
            probe["card"],
            json!([["ticked"], ["s-verified", "s-in_review", "s-sent_back"]]),
            "{scheme}: {probe}"
        );
        for (class, title) in [
            ("s-verified", "Verified: 1"),
            ("s-in_review", "In review: 1"),
            ("s-sent_back", "Sent back: 1"),
        ] {
            assert!(
                fills
                    .iter()
                    .any(|fill| fill["class"] == class && fill["title"] == title),
                "{scheme}: no {class} titled {title:?}: {probe}"
            );
        }
        // The legend says what the ticked colour means, and keys each state in its colour.
        let keys = probe["keys"].as_array().unwrap();
        let ticked = keys
            .iter()
            .find(|key| key["class"] == "ticked")
            .unwrap_or_else(|| panic!("{scheme}: no key for ticks: {probe}"));
        assert_eq!(ticked["colour"], expected(scheme, "ticked"), "{scheme}");
        assert!(
            ticked["text"]
                .as_str()
                .unwrap()
                .contains("not a state in the ledger"),
            "{scheme}: {ticked}"
        );
        for key in keys {
            let class = key["class"].as_str().unwrap();
            assert_eq!(key["colour"], expected(scheme, class), "{scheme}: {key}");
        }
    }
}

/// RAL-94, in the browser: the watchman's writeup is drawn from its markdown, with headings, lists
/// (nested too), emphasis, code, quotes and tables, built from text nodes only. A `<script>` or an
/// `<img onerror>` in it stays inert text, and so does a `javascript:` link; an https link is a
/// link. Before RAL-94 the whole writeup was one block of preformatted text.
#[cfg(unix)]
#[test]
fn the_writeup_s_markdown_is_drawn_and_its_html_stays_text() {
    let Some(chrome) = browser() else { return };
    let folder = std::cell::RefCell::new(None);
    let writeup = r#"# Rally 0x5

The night went **mostly** well, with *one* slip and `rally gate`.

## What happened
- first item
  - nested, with [the PR](https://example.com/pr/1)
- second, with [a bad link](javascript:window.__pwned=4)
1. one
2. two

> a quote

```
<script>window.__pwned = 1</script>
```

| Team | Stories |
|---|---|
| rally | 3 |

<script>window.__pwned = 2</script>
<img src=x onerror="window.__pwned = 3">
"#;
    // The writeup is read alongside Rally's own entry in the project list.
    let projects = r#"[{"name": "Rally", "prefix": "RAL", "repo": "Castor-o7/rally",
        "path": "docs/roadmap.md", "tick_meaning": "Verified by the watchman"}]"#;
    let viewer = start_after_with(
        projects,
        Some(FAKE_GH),
        60,
        |_, dir| {
            let writeups = dir.join("writeups");
            std::fs::create_dir(&writeups).unwrap();
            std::fs::write(writeups.join("2026-11-06.md"), writeup).unwrap();
            *folder.borrow_mut() = Some(writeups);
        },
        |_| {
            let writeups = folder.borrow().clone().unwrap();
            vec![
                "--watchman-summaries".into(),
                writeups.display().to_string(),
            ]
        },
    );
    let probe = r##"(async () => {
      for (let i = 0; i < 40 && !document.querySelector("#muster .summary"); i++) {
        await refresh();
        await new Promise((r) => setTimeout(r, 250));
      }
      const writeup = document.querySelector("#muster .summary");
      if (!writeup) return { found: false };
      // Long enough for an image's onerror to have fired, had one been made.
      await new Promise((r) => setTimeout(r, 500));
      const texts = (selector) => [...writeup.querySelectorAll(selector)].map((n) => n.textContent);
      return {
        found: true,
        headings: [...writeup.querySelectorAll("h4, h5, h6")].map((n) => n.tagName + " " + n.textContent),
        strong: texts("strong"),
        em: texts("em"),
        code: texts("p code"),
        nested: writeup.querySelector("ul > li > ul > li")?.textContent ?? null,
        ordered: texts("ol > li"),
        quote: texts("blockquote"),
        fenced: texts("pre code"),
        header: texts("th"),
        links: [...writeup.querySelectorAll("a")].map((a) => ({ href: a.href, rel: a.rel, text: a.textContent })),
        inert: texts(".md-link-inert"),
        elements: [...writeup.querySelectorAll("script, img, iframe, object, embed")].length,
        handlers: [...writeup.querySelectorAll("*")]
          .flatMap((n) => [...n.attributes].map((a) => a.name)).filter((name) => name.startsWith("on")),
        pwned: window.__pwned ?? null,
        text: writeup.textContent,
      };
    })()"##;
    let seen = in_browser(&viewer, &chrome, Some(probe));
    let probe = &seen["probe"];
    assert_eq!(probe["found"], true, "{seen}");
    assert_eq!(
        probe["headings"],
        json!(["H4 Rally 0x5", "H5 What happened"]),
        "{probe}"
    );
    assert_eq!(probe["strong"], json!(["mostly"]), "{probe}");
    assert_eq!(probe["em"], json!(["one"]), "{probe}");
    assert_eq!(probe["code"], json!(["rally gate"]), "{probe}");
    assert_eq!(probe["nested"], "nested, with the PR", "{probe}");
    assert_eq!(probe["ordered"], json!(["one", "two"]), "{probe}");
    assert_eq!(probe["quote"], json!(["a quote"]), "{probe}");
    assert_eq!(
        probe["fenced"],
        json!(["<script>window.__pwned = 1</script>"]),
        "{probe}"
    );
    assert_eq!(probe["header"], json!(["Team", "Stories"]), "{probe}");
    // Only the https link is a link, and it carries no referrer or handle back to the viewer.
    assert_eq!(
        probe["links"],
        json!([{"href": "https://example.com/pr/1", "rel": "noopener noreferrer", "text": "the PR"}]),
        "{probe}"
    );
    assert_eq!(
        probe["inert"],
        json!(["a bad link (javascript:window.__pwned=4)"]),
        "{probe}"
    );
    // Nothing in the writeup became an element that runs, or a handler, and nothing ran.
    assert_eq!(probe["elements"], 0, "{probe}");
    assert_eq!(probe["handlers"], json!([]), "{probe}");
    assert_eq!(probe["pwned"], Value::Null, "{probe}");
    let text = probe["text"].as_str().unwrap();
    assert!(
        text.contains("<script>window.__pwned = 2</script>"),
        "{probe}"
    );
    assert!(
        text.contains(r#"<img src=x onerror="window.__pwned = 3">"#),
        "{probe}"
    );
}

/// RAL-96: the 30-second refresh redraws every section, and a section someone opened stays open.
#[cfg(unix)]
#[test]
fn an_open_section_stays_open_across_a_refresh() {
    let Some(chrome) = browser() else { return };
    // A project the rally doesn't name puts a "Not in this rally" section on the board.
    let projects = r#"[{"name": "Rally", "prefix": "RAL", "repo": "Castor-o7/rally",
        "path": "docs/roadmap.md", "tick_meaning": "Verified by the watchman"},
        {"name": "Muster", "prefix": "MUS", "repo": "Castor-o7/muster",
        "path": "docs/roadmap.md", "tick_meaning": "Verified by the watchman"}]"#;
    let viewer = start_after(projects, Some(FAKE_GH), 60, |db, dir| {
        let out = on(db, dir)
            .args(["--credential", "a1", "--as", "author"])
            .args([
                "open-rally",
                "--name",
                "test",
                "--project",
                "RAL",
                "--team",
                "rally",
            ])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    });
    let probe = r##"(async () => {
      // The roadmaps are read in the background, so wait for a section to appear.
      for (let i = 0; i < 40 && !document.querySelector("details"); i++) {
        await refresh();
        await new Promise((r) => setTimeout(r, 250));
      }
      const before = document.querySelector("details");
      if (!before) return { found: false };
      before.open = true;
      const summary = before.querySelector("summary").textContent;
      await refresh();
      const after = [...document.querySelectorAll("details > summary")]
        .find((s) => s.textContent === summary)?.parentElement;
      // A draw with no refresh around it, as on a hash change, keeps it open too (RAL-89).
      show(lastStatus, Date.now());
      return { found: true, summary, kept: before.isConnected && after === before,
               open: Boolean(after && after.open), openAfterShow: before.open };
    })()"##;
    let seen = in_browser(&viewer, &chrome, Some(probe));
    let probe = &seen["probe"];
    assert_eq!(probe["found"], true, "{seen}");
    // RAL-89: the refresh patches the section rather than rebuilding it, so it's the same node.
    assert_eq!(
        probe["kept"], true,
        "the refresh replaced the section: {probe}"
    );
    assert_eq!(probe["open"], true, "the open section closed: {probe}");
    assert_eq!(probe["openAfterShow"], true, "a draw closed it: {probe}");
}

/// RAL-104: the report box belongs to the open rally. A second rally opened the same day doesn't
/// take the first one's writeup, and its events are its own, newest first, while the first keeps
/// its events in its past-rally view.
#[test]
fn the_report_box_belongs_to_the_open_rally_and_lists_its_events() {
    let projects = r#"[{"name": "Rally", "prefix": "RAL", "repo": "Castor-o7/rally",
        "path": "docs/roadmap.md", "tick_meaning": "Verified by the watchman"}]"#;
    let writeups = std::cell::RefCell::new(None);
    let viewer = start_after_with(
        projects,
        // GitHub is never reached: the writeups are read locally.
        Some("#!/bin/sh\necho 'gh: offline' >&2\nexit 1\n"),
        60,
        |db, dir| {
            let write = |args: &[&str]| {
                let out = on(db, dir)
                    .args(["--credential", "a1", "--as", "mellow-weevil"])
                    .args(args)
                    .output()
                    .unwrap();
                assert!(
                    out.status.success(),
                    "{args:?}: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
            };
            write(&["open-rally", "--name", "first", "--project", "RAL"]);
            write(&[
                "event",
                "--headline",
                "the first rally's incident",
                "--severity",
                "incident",
                "--backing",
                "record 2",
            ]);
            // The first rally's writeup, written today, before the second rally opens.
            let folder = dir.join("watchman");
            std::fs::create_dir(&folder).unwrap();
            std::fs::write(folder.join("2026-11-06.md"), "the first rally's day").unwrap();
            *writeups.borrow_mut() = Some(folder);
            std::thread::sleep(std::time::Duration::from_millis(20));
            write(&["close-rally", "--note", "done"]);
            write(&["open-rally", "--name", "second", "--project", "RAL"]);
            write(&[
                "event",
                "--headline",
                "a sha that didn't exist",
                "--severity",
                "incident",
                "--backing",
                "Castor-o7/marshal#11",
            ]);
            write(&[
                "event",
                "--headline",
                "the tmpfs filled",
                "--severity",
                "notice",
            ]);
        },
        |_| {
            let folder = writeups.borrow().clone().unwrap();
            vec!["--watchman-summaries".into(), folder.display().to_string()]
        },
    );
    let mut status = Value::Null;
    for _ in 0..200 {
        let (_, text) = get(&viewer, "/api/status");
        status = serde_json::from_str(body_of(&text)).unwrap_or(Value::Null);
        if status["muster_summary"]["for_rally"].is_string() && status["rally"]["events"].is_array()
        {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    // Dated today, but written before this rally opened: not this rally's.
    assert_eq!(
        status["muster_summary"]["for_rally"], "before_it_opened",
        "{status}"
    );
    assert!(
        status["muster_summary"]["written_at_ms"].is_i64(),
        "{status}"
    );
    let rally = &status["rally"];
    assert_eq!(rally["name"], "second");
    let headlines: Vec<&str> = rally["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["headline"].as_str())
        .collect();
    // Newest first, and none of the first rally's.
    assert_eq!(
        headlines,
        ["the tmpfs filled", "a sha that didn't exist"],
        "{rally}"
    );
    let bare = &rally["events"][0];
    assert_eq!(bare["severity"], "notice");
    assert_eq!(bare["kind"], "declared");
    assert_eq!(bare["by"], "mellow-weevil");
    assert_eq!(
        bare["backing"],
        json!([]),
        "nothing backs it, and that's shown"
    );
    // The first rally keeps its events in its past-rally view.
    let opened = rally["past"][0]["opened_seq"].as_u64().unwrap();
    let (code, text) = get(&viewer, &format!("/api/past?rally={opened}"));
    assert_eq!(code, 200, "{text}");
    let past: Value = serde_json::from_str(body_of(&text)).unwrap();
    assert_eq!(
        past["rally"]["events"][0]["headline"],
        "the first rally's incident"
    );
    assert_eq!(past["rally"]["events"].as_array().unwrap().len(), 1);

    // In the browser, the report box says so, and lists the events above it.
    let Some(chrome) = browser() else { return };
    let probe = r##"(async () => {
      for (let i = 0; i < 100 && !document.querySelector("#muster ul.events"); i++) {
        await new Promise((r) => setTimeout(r, 100));
      }
      const box = document.getElementById("muster");
      const incident = box.querySelector("ul.events li.incident > .label");
      return {
        text: box.textContent,
        incident: incident && getComputedStyle(incident).color,
        notice: getComputedStyle(box.querySelector("ul.events li.notice > .label")).color,
      };
    })()"##;
    let seen = in_browser(&viewer, &chrome, Some(probe));
    let text = seen["probe"]["text"].as_str().unwrap_or_default();
    assert!(text.contains("This rally's events (2)"), "{seen}");
    assert!(
        text.contains("No writeup for this rally yet") && text.contains("written before it opened"),
        "{seen}"
    );
    assert!(!text.contains("the first rally's"), "{seen}");
    let (newer, older) = (
        text.find("the tmpfs filled").unwrap(),
        text.find("a sha that didn't exist").unwrap(),
    );
    assert!(newer < older, "newest first: {seen}");
    assert!(text.contains("nothing named as backing it"), "{seen}");
    assert!(text.contains("backed by Castor-o7/marshal#11"), "{seen}");
    assert_ne!(seen["probe"]["incident"], seen["probe"]["notice"], "{seen}");
}

/// RAL-93, in the browser: a column whose cells are all known the same way says so once, in its
/// header, and a column that mixes kinds keeps a label on each cell that has one; a legend says what
/// each kind means.
#[test]
fn provenance_goes_in_the_header_unless_a_column_mixes_kinds() {
    let Some(chrome) = browser() else { return };
    let commit = "0123456789abcdef0123456789abcdef01234567";
    let viewer = start_after("[]", None, 60, |db, dir| {
        let write = |name: &str, args: &[&str]| {
            let out = on(db, dir)
                .args(["--credential", "a1", "--as", name])
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        write(
            "author",
            &[
                "open-rally",
                "--name",
                "test",
                "--project",
                "RAL",
                "--team",
                "rally",
            ],
        );
        let evidence = format!("Castor-o7/rally@{commit}");
        for story in ["RAL-1", "RAL-2"] {
            write("author", &["ready", story]);
            write("author", &["claim", story, "--team", "rally"]);
            write(
                "author",
                &[
                    "submit",
                    story,
                    "--team",
                    "rally",
                    "--evidence",
                    &evidence,
                    "--not-checkable",
                ],
            );
        }
        // RAL-2 is verified, so the State column mixes kinds; RAL-1 stays in review.
        write(
            "reader",
            &["verify", "RAL-2", "--note", "read it", "--commit", commit],
        );
    });
    let probe = r##"(async () => {
      for (let i = 0; i < 100 && document.querySelectorAll("#ledger tbody tr").length < 2; i++) {
        await new Promise((r) => setTimeout(r, 100));
      }
      const table = [...document.querySelectorAll("#ledger table")]
        .find((t) => [...t.querySelectorAll("th")].some((th) => th.textContent.startsWith("Evidence")));
      const headers = [...table.querySelectorAll("th")].map((th) => ({
        name: th.firstChild.textContent, label: th.querySelector(".label")?.textContent || null,
      }));
      const column = (name) => {
        const i = headers.findIndex((h) => h.name === name);
        return [...table.querySelectorAll("tbody tr")].map((tr) => ({
          story: tr.children[0].textContent,
          labels: [...tr.children[i].querySelectorAll(".label")].map((l) => l.textContent),
        }));
      };
      const legend = [...document.querySelectorAll("#provenance dt")].map((dt) => dt.textContent);
      return { headers, state: column("State"), evidence: column("Evidence"), legend };
    })()"##;
    let seen = in_browser(&viewer, &chrome, Some(probe));
    let probe = &seen["probe"];
    let header = |name: &str| {
        probe["headers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|h| h["name"] == name)
            .unwrap_or_else(|| panic!("no {name} column: {probe}"))["label"]
            .clone()
    };
    // Every evidence cell is declared: said once, in the header, and on no cell.
    assert_eq!(header("Evidence"), "declared", "{probe}");
    for row in probe["evidence"].as_array().unwrap() {
        assert_eq!(row["labels"], json!([]), "{probe}");
    }
    // The State column mixes a declared state with a verified one: no header label, and the
    // in-review story's cell keeps its own.
    assert_eq!(header("State"), Value::Null, "{probe}");
    let state = |story: &str| {
        probe["state"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["story"] == story)
            .unwrap_or_else(|| panic!("no {story}: {probe}"))["labels"]
            .clone()
    };
    assert_eq!(state("RAL-1"), json!(["declared"]), "{probe}");
    assert_eq!(state("RAL-2"), json!([]), "{probe}");
    assert_eq!(
        probe["legend"],
        json!(["observed", "declared", "verified", "attested"]),
        "{probe}"
    );
}

/// RAL-92, in the browser: on a 1500-pixel window the page uses up to 1200 of it, rather than 960
/// with 40% empty, and it never runs wider than the window.
#[test]
fn the_page_uses_a_wide_window() {
    let Some(chrome) = browser() else { return };
    let viewer = start_after("[]", None, 60, |_, _| {});
    let probe = r##"(async () => {
      return {
        window: window.innerWidth,
        header: document.querySelector("body > header").getBoundingClientRect().width,
        main: document.getElementById("overview").getBoundingClientRect().width,
        overflow: document.documentElement.scrollWidth > document.documentElement.clientWidth,
      };
    })()"##;
    let seen = in_browser(&viewer, &chrome, Some(probe));
    let probe = &seen["probe"];
    assert_eq!(probe["window"], 1500, "{seen}");
    assert_eq!(probe["main"], 1280, "{probe}");
    assert!(probe["header"].as_u64().unwrap() > 1280, "{probe}");
    assert_eq!(probe["overflow"], false, "{probe}");
}

/// RAL-111, in the browser: on an 800-pixel window, as on a half screen, the page fits it. Wide
/// tables scroll inside their own box, and the page itself never scrolls sideways. RAL-125: and on a
/// 390-pixel phone, emulated, as well.
#[test]
fn the_page_fits_a_narrow_window() {
    let Some(chrome) = browser() else { return };
    let commit = "0123456789abcdef0123456789abcdef01234567";
    let viewer = start_after("[]", None, 60, |db, dir| {
        let write = |args: &[&str]| {
            let out = on(db, dir)
                .args(["--credential", "a1", "--as", "author"])
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        write(&[
            "open-rally",
            "--name",
            "test",
            "--project",
            "RAL",
            "--team",
            "rally",
        ]);
        // A story in review, so the evidence table, the widest, is on the page.
        write(&["ready", "RAL-1"]);
        write(&["claim", "RAL-1", "--team", "rally"]);
        let evidence = format!("Castor-o7/rally@{commit}");
        write(&[
            "submit",
            "RAL-1",
            "--team",
            "rally",
            "--evidence",
            &evidence,
            "--not-checkable",
        ]);
    });
    let probe = r##"(async () => {
      for (let i = 0; i < 100 && !document.querySelector("#ledger table"); i++) {
        await new Promise((r) => setTimeout(r, 100));
      }
      const root = document.documentElement;
      // Anything wider than the window that isn't inside a box that scrolls on its own.
      const sticking = [...document.querySelectorAll("body *")]
        .filter((node) => node.getBoundingClientRect().right > root.clientWidth + 1)
        .filter((node) => !node.closest(".table-wrap"))
        .map((node) => node.tagName + (node.id ? "#" + node.id : "") + "." + node.className)
        .slice(0, 5);
      return {
        window: window.innerWidth,
        tables: document.querySelectorAll("table").length,
        overflow: root.scrollWidth > root.clientWidth,
        sticking,
        cut: [...document.querySelectorAll("table.stacks")]
          .filter((node) => node.parentElement.scrollWidth > node.parentElement.clientWidth + 1).length,
        faint: faint(),
      };
      // Text whose contrast with what's behind it is under 4.5 to 1.
      function faint() {
        const rgba = (text) => {
          const parts = text.match(/[\d.]+/g).map(Number);
          return parts.length > 3 ? parts : [...parts, 1];
        };
        const light = (c) => [0.2126, 0.7152, 0.0722].reduce((sum, weight, i) => {
          const v = c[i] / 255;
          return sum + weight * (v <= 0.04045 ? v / 12.92 : ((v + 0.055) / 1.055) ** 2.4);
        }, 0);
        const behind = (node) => {
          const layers = [];
          for (let at = node; at; at = at.parentElement) layers.unshift(rgba(getComputedStyle(at).backgroundColor));
          return layers.reduce((under, over) => under.map((v, i) => over[i] * over[3] + v * (1 - over[3])), [0, 0, 0]);
        };
        return [...document.querySelectorAll(".brand, .muted, .good, .story-id, nav a, #overview a, h3, th, td")]
          .filter((node) => node.checkVisibility() && node.textContent.trim())
          .map((node) => {
            const [a, b] = [light(rgba(getComputedStyle(node).color)), light(behind(node))].sort((x, y) => y - x);
            return [node.tagName + "." + node.className, node.textContent.slice(0, 20), (a + 0.05) / (b + 0.05)];
          })
          .filter(([, , ratio]) => ratio < 4.5);
      }
    })()"##;
    for (window, width) in [("800,1000", 800), ("390,844", 390)] {
        let seen = in_browser_at(&viewer, &chrome, Some(probe), Some(window));
        let probe = &seen["probe"];
        assert_eq!(probe["window"], width, "{seen}");
        assert!(probe["tables"].as_u64().unwrap() > 0, "{probe}");
        assert_eq!(probe["sticking"], json!([]), "{width}: {probe}");
        assert_eq!(probe["overflow"], false, "{width}: {probe}");
        assert_eq!(probe["faint"], json!([]), "{width}: {probe}");
        if width == 390 {
            assert_eq!(probe["cut"], 0, "{probe}");
        }
    }
}

/// RAL-89, in the browser: a refresh patches the page rather than rebuilding it. Every node that
/// hasn't changed is the same node afterwards, so nothing flashes and focus stays put, and text
/// that's out of date is put right in place.
#[test]
fn a_refresh_keeps_every_unchanged_node_and_fixes_what_changed() {
    let Some(chrome) = browser() else { return };
    let commit = "0123456789abcdef0123456789abcdef01234567";
    let viewer = start_after("[]", None, 60, |db, dir| {
        let write = |args: &[&str]| {
            let out = on(db, dir)
                .args(["--credential", "a1", "--as", "author"])
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        write(&[
            "open-rally",
            "--name",
            "test",
            "--project",
            "RAL",
            "--team",
            "rally",
        ]);
        write(&["ready", "RAL-1"]);
        write(&["claim", "RAL-1", "--team", "rally"]);
        let evidence = format!("Castor-o7/rally@{commit}");
        write(&[
            "submit",
            "RAL-1",
            "--team",
            "rally",
            "--evidence",
            &evidence,
            "--not-checkable",
        ]);
    });
    let probe = r##"(async () => {
      for (let i = 0; i < 100 && !document.querySelector("#ledger table"); i++) {
        await new Promise((r) => setTimeout(r, 100));
      }
      const sections = ["ledger", "roadmaps", "teams", "muster"];
      const nodes = sections.flatMap((id) => [...document.getElementById(id).querySelectorAll("*")]);
      // Something on the page now says the wrong thing, as if it had gone out of date.
      const cell = document.querySelector("#ledger td");
      const text = [...cell.childNodes].find((n) => n.nodeType === Node.TEXT_NODE && n.nodeValue.trim())
        || cell.firstChild;
      const truth = text.textContent;
      text.textContent = "out of date";
      // A field someone is in keeps its focus and what they typed.
      const input = document.querySelector("#ledger input");
      input.focus();
      input.value = "7";
      // busyReading() would skip the redraw while a field has focus, so draw directly.
      show(lastStatus, Date.now());
      return {
        nodes: nodes.length,
        kept: nodes.filter((n) => n.isConnected).length,
        cellKept: cell.isConnected,
        fixed: cell.textContent.includes(truth) && !cell.textContent.includes("out of date"),
        focused: document.activeElement === input,
        typed: input.value,
      };
    })()"##;
    let seen = in_browser(&viewer, &chrome, Some(probe));
    let probe = &seen["probe"];
    assert!(probe["nodes"].as_u64().unwrap() > 20, "{seen}");
    assert_eq!(probe["kept"], probe["nodes"], "a node was rebuilt: {probe}");
    assert_eq!(probe["cellKept"], true, "{probe}");
    assert_eq!(probe["fixed"], true, "the stale text stayed: {probe}");
    assert_eq!(probe["focused"], true, "{probe}");
    assert_eq!(probe["typed"], "7", "{probe}");
}

/// A redraw updates inline styles too. The page's CSP doesn't apply a style attribute set with
/// setAttribute, so the board's state bar kept its first draw's widths until a reload, while the
/// counts beside it moved on. After a redraw with one more story, the drawn widths follow the counts.
#[test]
fn a_redraw_moves_the_state_bar_with_the_counts() {
    let Some(chrome) = browser() else { return };
    let viewer = start_after("[]", None, 60, |db, dir| {
        let write = |args: &[&str]| {
            let out = on(db, dir)
                .args(["--credential", "a1", "--as", "author"])
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        write(&[
            "open-rally",
            "--name",
            "test",
            "--project",
            "RAL",
            "--team",
            "rally",
        ]);
        write(&["ready", "RAL-1"]);
        write(&["ready", "RAL-2"]);
        write(&["claim", "RAL-2", "--team", "rally"]);
    });
    // RAL-182: the probe waits on what it reads, never on a fixed time. It waits for the board's
    // first draw and says so if there's none; it reads the widths once the bar's transitions have
    // finished, however slowly a loaded machine runs them (a fixed 1 s read a width mid-transition
    // when frames were starved); and if the page's own 30 s poll redrew the bar in between, with
    // the service's status rather than this one, it draws this one again.
    let probe = r##"(async () => {
      const until = Date.now() + 20000;
      const bar = () => document.querySelector("#ledger .bar.tall");
      while (!(lastStatus && bar()) && Date.now() < until) {
        await new Promise((r) => setTimeout(r, 100));
      }
      if (!(lastStatus && bar())) return { error: "the board drew no state bar within 20 s" };
      const settled = () =>
        Promise.all(bar().getAnimations({ subtree: true }).map((a) => a.finished.catch(() => {})));
      const drawn = () => Object.fromEntries([...bar().querySelectorAll(":scope > div")]
        .map((part) => [part.className, getComputedStyle(part).flexGrow]));
      await settled();
      const before = drawn();
      // One more ready story, as the next poll would bring.
      const status = structuredClone(lastStatus);
      status.ledger.stories["RAL-3"] = { ...status.ledger.stories["RAL-1"] };
      if (status.rally && status.rally.board) status.rally.board.stories.push("RAL-3");
      let redrawnByPoll = 0;
      for (;;) {
        const polled = lastStatus;
        show(status, Date.now());
        await settled();
        if (lastStatus === polled || redrawnByPoll === 3) break;
        redrawnByPoll += 1;
      }
      return { before, after: drawn(), redrawnByPoll };
    })()"##;
    let seen = in_browser(&viewer, &chrome, Some(probe));
    let probe = &seen["probe"];
    assert!(probe["error"].is_null(), "{seen}");
    assert_eq!(probe["before"]["s-ready"], "1", "{seen}");
    assert_eq!(probe["before"]["s-claimed"], "1", "{seen}");
    assert_eq!(
        probe["after"]["s-ready"], "2",
        "the bar kept its first draw: {probe}"
    );
    assert_eq!(probe["after"]["s-claimed"], "1", "{probe}");
}

/// RAL-138: a change between polls cues what changed, and an unchanged poll cues nothing. The story
/// whose state moved, the legend count that moved and the live indicator (a new record) each get a
/// cue; a redraw with nothing new leaves no cue anywhere.
#[test]
fn a_change_cues_what_changed_and_an_unchanged_poll_cues_nothing() {
    let Some(chrome) = browser() else { return };
    let viewer = start_after("[]", None, 60, |db, dir| {
        let write = |args: &[&str]| {
            let out = on(db, dir)
                .args(["--credential", "a1", "--as", "author"])
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        write(&[
            "open-rally",
            "--name",
            "test",
            "--project",
            "RAL",
            "--team",
            "rally",
        ]);
        let evidence = "Castor-o7/rally@0123456789abcdef0123456789abcdef01234567";
        for id in ["RAL-1", "RAL-2"] {
            write(&["ready", id]);
            write(&["claim", id, "--team", "rally"]);
            write(&[
                "submit",
                id,
                "--team",
                "rally",
                "--evidence",
                evidence,
                "--not-checkable",
            ]);
        }
    });
    let probe = r##"(async () => {
      for (let i = 0; i < 100 && !document.querySelector("#ledger tbody tr"); i++) {
        await new Promise((r) => setTimeout(r, 100));
      }
      const redraw = (status) => {
        const legendBefore = legendCounts();
        show(status, Date.now());
        cueChanges(status, legendBefore);
      };
      const cued = () => [...document.querySelectorAll("[class*='cue-']")]
        .map((n) => (n.id || n.textContent.trim().slice(0, 24)) + ":" + [...n.classList].filter((c) => c.startsWith("cue-")).join(","));
      // The first poll drew already: as the next one would, it brings one record and RAL-2 verified.
      const status = structuredClone(lastStatus);
      status.ledger.as_of += 1;
      status.ledger.stories["RAL-2"].state = "verified";
      redraw(status);
      const changed = cued();
      const row = storyRow("RAL-2");
      const colour = row ? row.style.getPropertyValue("--cue") : null;
      // Wait out the cues, then poll again with nothing new.
      await new Promise((r) => setTimeout(r, 2700));
      const afterwards = cued();
      redraw(structuredClone(status));
      // With the cues gone, nothing on the page is animating: it idles between changes.
      await new Promise((r) => setTimeout(r, 2700));
      const running = document.getAnimations()
        .filter((a) => a.playState === "running").length;
      return { changed, colour, afterwards, unchanged: cued(), running };
    })()"##;
    let seen = in_browser(&viewer, &chrome, Some(probe));
    let probe = &seen["probe"];
    let changed: Vec<String> = serde_json::from_value(probe["changed"].clone()).unwrap();
    assert!(
        changed.iter().any(|c| c == "freshness:cue-arrive"),
        "a new record cues the live indicator: {probe}"
    );
    assert!(
        changed
            .iter()
            .any(|c| c.starts_with("RAL-2") && c.ends_with("cue-changed")),
        "the story that moved is cued: {probe}"
    );
    assert!(
        !changed.iter().any(|c| c.starts_with("RAL-1")),
        "the story that didn't move isn't: {probe}"
    );
    assert!(
        changed.iter().filter(|c| c.ends_with("cue-count")).count() == 2,
        "In review and Verified moved, and only they are cued: {probe}"
    );
    assert_eq!(probe["colour"], "var(--s-verified)", "{probe}");
    assert_eq!(
        probe["afterwards"],
        json!([]),
        "a cue goes by itself: {probe}"
    );
    assert_eq!(
        probe["unchanged"],
        json!([]),
        "an unchanged poll cues nothing: {probe}"
    );
    assert_eq!(
        probe["running"], 0,
        "nothing animates while nothing changes: {probe}"
    );
}

/// RAL-340: nothing on any page moves at rest, and nothing glows: no animation runs once the page is
/// drawn, and no element has a filter, a text shadow, a gradient or a picture.
#[test]
fn the_pages_are_still_and_plain_at_rest() {
    let Some(chrome) = browser() else { return };
    let viewer = start();
    for page in ["/", "/board", "/details"] {
        let probe = r##"(async () => {
          const drawn = () => document.querySelector("#middle p, #ledger p");
          for (let i = 0; i < 100 && !drawn(); i++) await new Promise((r) => setTimeout(r, 100));
          await new Promise((r) => setTimeout(r, 500));
          const dressed = [...document.querySelectorAll("*")].flatMap((node) => ["", "::before", "::after"].map((part) => {
            const style = getComputedStyle(node, part || null);
            return style.filter !== "none" || style.textShadow !== "none" || style.backgroundImage !== "none"
              ? node.tagName + part : null;
          })).filter(Boolean);
          return { drawn: Boolean(drawn()), dressed,
            running: document.getAnimations().filter((a) => a.playState === "running").length };
        })()"##;
        let (ok, seen, stderr) = run_browser_env(
            &viewer,
            &chrome,
            Some(probe),
            None,
            None,
            &[("RALLY_BROWSER_PAGE", page)],
        );
        assert!(ok, "{seen}\n{stderr}");
        assert_eq!(
            seen["probe"],
            json!({"drawn": true, "dressed": [], "running": 0}),
            "{page}: {seen}"
        );
    }
}

/// RAL-140: the Activity strip lists the rally's busy sessions with what they say they're doing, as
/// text, and the latest story changes, newest first; a redraw that changes a story cues its line there.
#[test]
fn the_activity_strip_shows_who_is_working_and_what_just_changed() {
    let Some(chrome) = browser() else { return };
    let viewer = start_after("[]", None, 60, |db, dir| {
        let write = |args: &[&str]| {
            let out = on(db, dir)
                .args(["--credential", "a1", "--as", "author"])
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        write(&[
            "open-rally",
            "--name",
            "test",
            "--project",
            "RAL",
            "--team",
            "rally",
        ]);
        write(&["ready", "RAL-1"]);
        write(&["ready", "RAL-2"]);
        write(&["claim", "RAL-2", "--team", "rally"]);
    });
    let probe = r##"(async () => {
      for (let i = 0; i < 100 && !document.querySelector("#ledger .activity"); i++) {
        await new Promise((r) => setTimeout(r, 100));
      }
      const redraw = (status) => {
        const legendBefore = legendCounts();
        show(status, Date.now());
        cueChanges(status, legendBefore);
      };
      const status = structuredClone(lastStatus);
      status.roster = { sessions: [
        { nickname: "busy-bee", project: "rally", activity: "busy", activity_at: Date.now() - 90000,
          current_task: "<b>fixing</b> the bar" },
        { nickname: "new-moth", project: "rally", activity: "busy", current_task: "" },
        { nickname: "idle-ox", project: "rally", activity: "idle", activity_at: Date.now() - 5000 },
      ] };
      redraw(status);
      const now = [...document.querySelectorAll(".activity-now li")].map((li) => li.textContent);
      const injected = document.querySelector(".activity-now b") !== null;
      const recent = [...document.querySelectorAll(".activity-recent li")].map((li) => li.dataset.story);
      // The next poll: RAL-1 is claimed, so it's the newest change.
      const next = structuredClone(status);
      next.ledger.as_of += 1;
      next.ledger.stories["RAL-1"].state = "claimed";
      next.ledger.stories["RAL-1"].last = next.ledger.as_of;
      redraw(next);
      const recentAfter = [...document.querySelectorAll(".activity-recent li")].map((li) => li.dataset.story);
      const cued = document.querySelector(".activity li[data-story='RAL-1']").classList.contains("cue-changed");
      return { now, injected, recent, recentAfter, cued };
    })()"##;
    let seen = in_browser(&viewer, &chrome, Some(probe));
    let probe = &seen["probe"];
    let now: Vec<String> = serde_json::from_value(probe["now"].clone()).unwrap();
    assert_eq!(now.len(), 2, "only the busy sessions: {probe}");
    assert!(
        now[0].contains("busy-bee") && now[0].contains("busy for"),
        "{probe}"
    );
    assert!(
        now[0].contains("<b>fixing</b> the bar"),
        "the task shows as text: {probe}"
    );
    assert_eq!(
        probe["injected"], false,
        "agent-written text is never markup: {probe}"
    );
    assert!(
        now[1].contains("new-moth") && now[1].contains("since: not reported by its roster"),
        "{probe}"
    );
    assert!(!now.iter().any(|n| n.contains("idle-ox")), "{probe}");
    assert_eq!(
        probe["recent"],
        json!(["RAL-2", "RAL-1"]),
        "newest first: {probe}"
    );
    assert_eq!(probe["recentAfter"], json!(["RAL-1", "RAL-2"]), "{probe}");
    assert_eq!(
        probe["cued"], true,
        "the change is cued in the strip: {probe}"
    );
}

/// Writes an executable `name` in `dir` that prints `stdout` and exits with `code`, standing in
/// for a shim's `roster`.
fn fake_roster_command(dir: &std::path::Path, name: &str, stdout: &str, code: i32) -> String {
    let path = dir.join(name);
    let body = stdout.replace('\'', "'\\''");
    rally::script::write(
        &path,
        format!("#!/bin/sh\nprintf '%s' '{body}'\nexit {code}\n"),
    )
    .unwrap();
    path.display().to_string()
}

/// What the roster panel shows once a roster has been read: its text, and each label in the table.
const ROSTER_PROBE: &str = r##"(async () => {
  const deadline = Date.now() + 20000;
  const panel = () => [...document.querySelectorAll("#teams .group")]
    .find((g) => g.querySelector("h3")?.textContent === "On the roster");
  while (Date.now() < deadline && !(panel()?.textContent || "").includes("Read with")) {
    await new Promise((r) => setTimeout(r, 250));
  }
  const group = panel();
  return {
    text: group ? group.textContent : null,
    headers: group ? [...group.querySelectorAll("th")].map((th) => th.textContent) : [],
    labels: group ? [...group.querySelectorAll("td .label")].map((l) => l.textContent) : [],
    fallbacks: group ? group.querySelectorAll(".roster-fallback").length : 0,
  };
})()"##;

/// RAL-116, in the browser: with no sessions on Marshal's daemon, `marshal-shim roster` fails, so
/// Muster's is read and the page says so, with Muster's own labels; with Marshal's read, the page
/// shows Marshal's labels and no fallback.
#[test]
fn the_roster_shows_every_source_and_keeps_each_sources_labels() {
    let Some(chrome) = browser() else { return };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let muster = serde_json::json!({"sessions": [{
        "nickname": "plush-tortoise", "wake": "waiting",
        "attested": {"machine": "Murph", "operator": "someone@example.com"},
        "declared": {"project": "rally", "activity": "busy", "connected_at": now - 3_600_000,
                     "last_activity_at": now - 5_000, "last_tool": "send_message",
                     "last_tool_at": now - 7_000, "current_task": "RAL-116"},
        "observed": {"bound_to_connection": true, "waiting": true, "waiting_until": now + 60_000},
    }]})
    .to_string();
    let viewer = start_after_with(
        "[]",
        None,
        60,
        |_, _| {},
        |dir| {
            let marshal = fake_roster_command(dir, "marshal-shim", "", 1);
            let muster = fake_roster_command(dir, "muster-shim", &muster, 0);
            vec!["--roster-from".into(), format!("{marshal},{muster}")]
        },
    );
    let seen = in_browser(&viewer, &chrome, Some(ROSTER_PROBE));
    let probe = &seen["probe"];
    let text = probe["text"].as_str().unwrap_or_default();
    assert!(text.contains("muster-shim roster."), "{probe}");
    assert!(
        text.contains("marshal-shim's roster couldn't be read"),
        "{probe}"
    );
    assert!(text.contains("it reported a failure"), "{probe}");
    assert!(text.contains("so its sessions aren't shown"), "{probe}");
    assert_eq!(probe["fallbacks"], 1, "{probe}");
    // Muster's sessions are shown, each naming its roster (RAL-126).
    assert!(text.contains("via muster-shim"), "{probe}");
    assert!(!text.contains("example.com"), "{probe}");
    // Muster's labels: the machine attested (said once, in its header), the wait and connection
    // observed, and the times as ages.
    let headers = probe["headers"].to_string();
    assert!(headers.contains("Machine attested"), "{probe}");
    let labels = probe["labels"].to_string();
    assert!(
        labels.contains("observed") && labels.contains("declared"),
        "{probe}"
    );
    assert!(
        text.contains("bound to a connection, waiting until"),
        "{probe}"
    );
    assert!(text.contains("connected 1h ago"), "{probe}");
    let tool = text.split("send_message · ").nth(1).unwrap_or_default();
    assert!(
        tool.starts_with(|c: char| c.is_ascii_digit()) && tool.contains("s ago"),
        "{probe}"
    );

    let marshal = serde_json::json!({"sessions": [{
        "nickname": "wise-leopard", "wake": "waiting",
        "declared": {"machine": "Murph", "operator": "someone@example.com", "project": "marshal",
                     "activity": "idle", "connected_at": now - 120_000,
                     "last_activity_at": now - 5_000, "current_task": "MAR-16"},
        "recorded": {"bound_to_connection": false, "waiting": true, "waiting_until": now + 60_000},
    }]})
    .to_string();
    let viewer = start_after_with(
        "[]",
        None,
        60,
        |_, _| {},
        |dir| {
            let marshal = fake_roster_command(dir, "marshal-shim", &marshal, 0);
            // Muster's daemon is up with nobody on it: both are read, and only Marshal's
            // sessions show.
            let muster = fake_roster_command(dir, "muster-shim", r#"{"sessions": []}"#, 0);
            vec!["--roster-from".into(), format!("{marshal},{muster}")]
        },
    );
    let seen = in_browser(&viewer, &chrome, Some(ROSTER_PROBE));
    let probe = &seen["probe"];
    let text = probe["text"].as_str().unwrap_or_default();
    assert!(text.contains("marshal-shim roster and "), "{probe}");
    assert!(text.contains("muster-shim roster."), "{probe}");
    assert_eq!(probe["fallbacks"], 0, "{probe}");
    assert!(text.contains("via marshal-shim"), "{probe}");
    assert!(!text.contains("via muster-shim"), "{probe}");
    // Marshal's labels: the machine declared, the wait and connection recorded; never observed
    // or attested, which are Muster's words.
    let labels = probe["labels"].to_string();
    assert!(labels.contains("recorded"), "{probe}");
    assert!(
        !labels.contains("observed") && !labels.contains("attested"),
        "{probe}"
    );
    assert!(
        !probe["headers"].to_string().contains("attested"),
        "{probe}"
    );
    assert!(
        text.contains("not bound to a connection, waiting until"),
        "{probe}"
    );
    // Unbound but waiting: live, but never "connected", since no shim was ever bound (RAL-202).
    assert!(text.contains("on the roster since 2m ago"), "{probe}");
    assert!(!text.contains("stale session"), "{probe}");

    // Both with sessions, as while they move (RAL-126): both teams, each naming its roster, and
    // each machine under its own roster's label.
    let viewer = start_after_with(
        "[]",
        None,
        60,
        |_, _| {},
        |dir| {
            let marshal = fake_roster_command(dir, "marshal-shim", &marshal, 0);
            let muster = fake_roster_command(dir, "muster-shim", &muster, 0);
            vec!["--roster-from".into(), format!("{marshal},{muster}")]
        },
    );
    let seen = in_browser(&viewer, &chrome, Some(ROSTER_PROBE));
    let probe = &seen["probe"];
    let text = probe["text"].as_str().unwrap_or_default();
    assert!(
        text.contains("wise-leopard") && text.contains("plush-tortoise"),
        "{probe}"
    );
    assert!(
        text.contains("via marshal-shim") && text.contains("via muster-shim"),
        "{probe}"
    );
    let labels = probe["labels"].to_string();
    assert!(
        labels.contains("recorded") && labels.contains("observed"),
        "{probe}"
    );
    assert!(labels.contains("attested"), "{probe}");
}

/// RAL-135, in the browser: a project added to the open rally joins its board at once, and the
/// rally's panel says when and by whom, with what it opened with.
#[test]
fn a_project_added_to_the_open_rally_shows_on_its_panel() {
    let Some(chrome) = browser() else { return };
    let viewer = start_after("[]", None, 60, |db, dir| {
        let write = |args: &[&str]| {
            let out = on(db, dir)
                .args(["--credential", "a1", "--as", "mellow-weevil"])
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        write(&[
            "open-rally",
            "--name",
            "0x7",
            "--project",
            "MAR",
            "--project",
            "ROO",
        ]);
        write(&[
            "rally-project",
            "add",
            "RAL",
            "--note",
            "the rally team joins",
        ]);
    });
    let probe = r##"(async () => {
      const text = () => document.body.textContent;
      for (let i = 0; i < 100 && !text().includes("Projects changed"); i++) {
        await new Promise((r) => setTimeout(r, 100));
      }
      return { text: text() };
    })()"##;
    let seen = in_browser(&viewer, &chrome, Some(probe));
    let text = seen["probe"]["text"].as_str().unwrap_or_default();
    assert!(text.contains("Projects: MAR, ROO, RAL"), "{seen}");
    assert!(
        text.contains(
            "Projects changed since it opened (declared): added RAL at record 2 by mellow-weevil"
        ) && text.contains("opened with MAR, ROO"),
        "{seen}"
    );
}

/// RAL-136, in the browser: the holds, conditions and grants in force show beside the rally, each
/// labelled declared, and one that's ended doesn't.
#[test]
fn the_holds_and_grants_in_force_show_beside_the_rally() {
    let Some(chrome) = browser() else { return };
    let viewer = start_after("[]", None, 60, |db, dir| {
        let write = |args: &[&str]| {
            let out = on(db, dir)
                .args(["--credential", "a1", "--as", "mellow-weevil"])
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        write(&["open-rally", "--name", "0x7", "--project", "MAR"]);
        write(&[
            "hold",
            "--team",
            "watchman",
            "--note",
            "cutover in progress",
            "--releases",
            "step 7 passes",
        ]);
        write(&[
            "condition",
            "--team",
            "watchman",
            "--note",
            "marshal binds loopback",
        ]);
        write(&[
            "hold",
            "--team",
            "watchman",
            "--note",
            "an old hold",
            "--releases",
            "x",
        ]);
        write(&["end-standing", "4", "--note", "released"]);
    });
    let probe = r##"(async () => {
      const box = () => document.querySelector(".standings");
      for (let i = 0; i < 100 && !(box() && box().querySelector("table")); i++) {
        await new Promise((r) => setTimeout(r, 100));
      }
      return { text: box() ? box().textContent : "" };
    })()"##;
    let seen = in_browser(&viewer, &chrome, Some(probe));
    let text = seen["probe"]["text"].as_str().unwrap_or_default();
    assert!(text.contains("Rules in force"), "{seen}");
    assert!(
        text.contains("cutover in progress") && text.contains("step 7 passes"),
        "{seen}"
    );
    assert!(text.contains("marshal binds loopback"), "{seen}");
    assert!(
        !text.contains("an old hold"),
        "an ended hold isn't in force: {seen}"
    );
    assert!(text.contains("by mellow-weevil"), "{seen}");
}

/// RAL-123, in the browser: a reader's own correction of its verify note shows beside the read, in
/// the Evidence table, labelled declared.
#[test]
fn a_readers_note_on_its_own_read_shows_beside_it() {
    let Some(chrome) = browser() else { return };
    let commit = "0123456789abcdef0123456789abcdef01234567";
    let viewer = start_after("[]", None, 60, |db, dir| {
        let write = |name: &str, args: &[&str]| -> Value {
            let out = on(db, dir)
                .args(["--credential", "a1", "--as", name])
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            serde_json::from_slice(&out.stdout).unwrap_or(Value::Null)
        };
        write(
            "author",
            &[
                "open-rally",
                "--name",
                "test",
                "--project",
                "RAL",
                "--team",
                "rally",
            ],
        );
        let evidence = format!("Castor-o7/rally@{commit}");
        write("author", &["ready", "RAL-1"]);
        write("author", &["claim", "RAL-1", "--team", "rally"]);
        write(
            "author",
            &[
                "submit",
                "RAL-1",
                "--team",
                "rally",
                "--evidence",
                &evidence,
                "--not-checkable",
            ],
        );
        let verify = write(
            "reader",
            &[
                "verify",
                "RAL-1",
                "--note",
                "read it at 0123457",
                "--commit",
                commit,
            ],
        );
        let seq = verify["recorded"]
            .as_u64()
            .expect("the verify's record number");
        // The reader corrects its own note, as the watchman, which no team held or named.
        write(
            "reader",
            &[
                "annotate",
                "--corrects",
                &seq.to_string(),
                "--team",
                "watchman",
                "--note",
                "the commit is 0123456, not 0123457",
            ],
        );
    });
    let probe = r##"(async () => {
      const find = () => [...document.querySelectorAll("#ledger table")]
        .find((t) => [...t.querySelectorAll("th")].some((th) => th.textContent.startsWith("Notes on the read")));
      for (let i = 0; i < 100 && !find(); i++) {
        await new Promise((r) => setTimeout(r, 100));
      }
      const table = find();
      if (!table) return { found: false };
      const heads = [...table.querySelectorAll("th")].map((th) => th.textContent);
      const column = heads.findIndex((h) => h.startsWith("Notes on the read"));
      const cell = table.querySelector("tbody tr").children[column];
      return { found: true, heads, cell: cell.textContent };
    })()"##;
    let seen = in_browser(&viewer, &chrome, Some(probe));
    let probe = &seen["probe"];
    assert_eq!(probe["found"], true, "{seen}");
    let cell = probe["cell"].as_str().unwrap_or_default();
    assert!(
        cell.contains("watchman: the commit is 0123456, not 0123457"),
        "{probe}"
    );
    // The whole column is declared, so its header says so once (RAL-93).
    assert!(
        probe["heads"]
            .as_array()
            .unwrap()
            .iter()
            .any(|h| h.as_str() == Some("Notes on the read declared")),
        "{probe}"
    );
}

/// RAL-124, in the browser: a session whose shim declares when its activity changed reads "busy for
/// 3m", counting on; one whose shim doesn't reads "idle, last active 7s ago" from the time the roster
/// has (RAL-202), never "idle for" an age taken from its last tool or prompt.
#[test]
fn the_roster_says_how_long_a_session_has_been_busy_only_when_declared() {
    let Some(chrome) = browser() else { return };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let roster = serde_json::json!({"sessions": [
        {"nickname": "plush-tortoise", "wake": "waiting",
         "declared": {"machine": "Murph", "project": "rally", "activity": "busy",
                      "activity_at": now - 180_000, "connected_at": now - 3_600_000,
                      "last_activity_at": now - 5_000, "current_task": "RAL-124"},
         "recorded": {"bound_to_connection": true, "waiting": false, "waiting_until": null}},
        {"nickname": "wise-leopard", "wake": "waiting",
         "declared": {"machine": "Murph", "project": "marshal", "activity": "idle",
                      "connected_at": now - 3_600_000, "last_activity_at": now - 7_000,
                      "current_task": "MAR-58"},
         "recorded": {"bound_to_connection": true, "waiting": true, "waiting_until": null}},
    ]})
    .to_string();
    let viewer = start_after_with(
        "[]",
        None,
        60,
        |_, _| {},
        |dir| {
            let marshal = fake_roster_command(dir, "marshal-shim", &roster, 0);
            vec!["--roster-from".into(), marshal]
        },
    );
    let seen = in_browser(&viewer, &chrome, Some(ROSTER_PROBE));
    let probe = &seen["probe"];
    let text = probe["text"].as_str().unwrap_or_default();
    assert!(text.contains("busy for 3m"), "{probe}");
    assert!(text.contains("idle, last active"), "{probe}");
    assert!(!text.contains("idle for"), "{probe}");
}

/// A viewer on the host that may tick inbox items off as `operator-box` (RAL-146), on a ledger
/// holding an urgent item, a notice and a question to the operator.
fn start_ticking() -> Viewer {
    start_after_full(
        "[]",
        None,
        60,
        |db, dir| {
            let write = |args: &[&str]| {
                let out = on(db, dir)
                    .args(["--credential", "a1", "--as", "earnest-raccoon"])
                    .args(args)
                    .output()
                    .unwrap();
                assert!(
                    out.status.success(),
                    "{args:?}: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
            };
            write(&[
                "inbox", "add", "--team", "ral", "--notice", "--note", "a notice",
            ]);
            write(&[
                "inbox",
                "add",
                "--team",
                "ral",
                "--action",
                "--urgent",
                "--note",
                "restart the service",
                "--ask",
                "sudo systemctl restart rally",
                "--holds-up-service",
            ]);
            write(&[
                "block",
                "--team",
                "ral",
                "--on-team",
                "operator",
                "--note",
                "may we?",
            ]);
        },
        |_| Vec::new(),
        &[("RALLY_CREDENTIAL", "operator-box")],
    )
}

/// The status, once the viewer has read the inbox and it shows `open` items.
///
/// Only for a change that moves that count. For any other, name what changed, with [`status_when`].
fn inbox_status(viewer: &Viewer, open: u64) -> Value {
    status_when(viewer, &format!("{open} open"), |status| {
        status["ledger"]["inbox"]["open"] == open
    })
}

/// The status, once the viewer has read what makes `shows` true. `what` names it if it never does.
fn status_when(viewer: &Viewer, what: &str, shows: impl Fn(&Value) -> bool) -> Value {
    let mut status = Value::Null;
    for _ in 0..200 {
        let (_, text) = get(viewer, "/api/status");
        status = serde_json::from_str(body_of(&text)).unwrap_or(Value::Null);
        if shows(&status) {
            return status;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    panic!("the status never showed {what}: {status}");
}

/// A tick as the page sends it, with these extra headers.
fn post_tick(viewer: &Viewer, item: u64, extra: &str) -> (u16, String) {
    let body = format!("{{\"item\": {item}}}");
    let headers = format!(
        "Cookie: rally_view={}\r\nOrigin: http://{}\r\nSec-Fetch-Site: same-origin\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\n{extra}",
        viewer.session,
        viewer.address,
        body.len()
    );
    bare_with_body(
        viewer,
        "POST",
        "/api/tick",
        &viewer.address,
        &headers,
        &body,
    )
}

/// RAL-146: the inbox reaches the viewer, urgent first then oldest first, and a viewer on the host
/// without a credential to write as draws no tick and takes none.
#[test]
fn the_inbox_reaches_the_viewer_and_a_read_only_viewer_takes_no_tick() {
    let viewer = start_after("[]", None, 60, |db, dir| {
        let out = on(db, dir)
            .args(["--credential", "a1", "--as", "earnest-raccoon"])
            .args(["inbox", "add", "--team", "ral", "--notice", "--note", "fyi"])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    });
    let status = inbox_status(&viewer, 1);
    assert_eq!(status["ledger"]["inbox"]["items"][0]["note"], "fyi");
    assert_eq!(status["tick"]["available"], false, "{status}");
    assert!(status["tick"].get("token").is_none());
    let (code, text) = post_tick(&viewer, 2, "x-rally-tick: anything\r\n");
    assert_eq!(code, 404, "{text}");
}

/// RAL-146: a tick is taken only from a signed-in session of the page, carrying its session's
/// token, and is recorded as the operator's, declared, with the viewer's credential; the item then
/// leaves the inbox. A question to the operator ticked off is answered directly.
#[test]
fn a_tick_from_the_page_closes_an_item_and_nothing_else_can() {
    let viewer = start_ticking();
    let status = inbox_status(&viewer, 3);
    let items = status["ledger"]["inbox"]["items"].as_array().unwrap();
    let order: Vec<&str> = items.iter().map(|i| i["note"].as_str().unwrap()).collect();
    assert_eq!(order, ["restart the service", "a notice", "may we?"]);
    let urgent = items[0]["seq"].as_u64().unwrap();
    let question = items[2]["seq"].as_u64().unwrap();
    assert_eq!(status["tick"]["available"], true, "{status}");
    let token = status["tick"]["token"].as_str().unwrap().to_owned();
    let with_token = format!("x-rally-tick: {token}\r\n");

    // No token, a wrong one, another site, and no session: each refused, nothing written.
    assert_eq!(post_tick(&viewer, urgent, "").0, 403);
    assert_eq!(
        post_tick(
            &viewer,
            urgent,
            &format!("x-rally-tick: {}\r\n", "0".repeat(64))
        )
        .0,
        403
    );
    let body = format!("{{\"item\": {urgent}}}");
    let cross = format!(
        "Cookie: rally_view={}\r\nOrigin: http://evil.example\r\nSec-Fetch-Site: cross-site\r\n\
         Content-Length: {}\r\n{with_token}",
        viewer.session,
        body.len()
    );
    assert_eq!(
        bare_with_body(&viewer, "POST", "/api/tick", &viewer.address, &cross, &body).0,
        403
    );
    let unsigned = format!("Content-Length: {}\r\n{with_token}", body.len());
    assert_eq!(
        bare_with_body(
            &viewer,
            "POST",
            "/api/tick",
            &viewer.address,
            &unsigned,
            &body
        )
        .0,
        401
    );
    assert_eq!(inbox_status(&viewer, 3)["ledger"]["inbox"]["open"], 3);

    // The page's own tick. The item leaves the open count, and stays a while as ticked (RAL-234).
    let (code, text) = post_tick(&viewer, urgent, &with_token);
    assert_eq!(code, 200, "{text}");
    let status = inbox_status(&viewer, 2);
    let row = status["ledger"]["inbox"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["seq"] == urgent)
        .cloned()
        .unwrap_or_else(|| panic!("the ticked item isn't shown: {status}"));
    assert_eq!(row["closed"]["by"], "operator", "{row}");
    assert_eq!(status["ledger"]["inbox"]["urgent"], 0, "{status}");
    let (code, text) = post_tick(&viewer, question, &with_token);
    assert_eq!(code, 200, "{text}");
    inbox_status(&viewer, 1);
    // Ticked twice: it's done, so the answer says who closed it and when, and writes nothing
    // (RAL-234). A record that isn't an item at all is still refused.
    let before = ledger_head(&viewer);
    let (code, text) = post_tick(&viewer, urgent, &with_token);
    assert_eq!(code, 200, "{text}");
    let again: Value = serde_json::from_str(body_of(&text)).unwrap();
    assert_eq!(again["already_closed"]["by"], "operator", "{again}");
    assert!(again.get("recorded").is_none(), "{again}");
    assert_eq!(post_tick(&viewer, 999, &with_token).0, 502);
    assert_eq!(ledger_head(&viewer), before, "nothing written");
    // Written as the operator, declared, from the viewer, with the viewer's credential.
    let all = rally()
        .arg("--db")
        .arg(&viewer._db.url)
        .arg("--head-file")
        .arg(viewer._dir.path().join("ledger.head"))
        .args(["inbox", "--all"])
        .output()
        .unwrap();
    assert!(
        all.status.success(),
        "{}",
        String::from_utf8_lossy(&all.stderr)
    );
    let all: Value = serde_json::from_slice(&all.stdout).unwrap();
    let closed = all["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["seq"] == urgent)
        .unwrap();
    assert_eq!(closed["closed"]["by"], "operator", "{all}");
    assert_eq!(closed["closed"]["kind"], "declared");
    assert_eq!(closed["closed"]["via"], "viewer");
    assert_eq!(closed["closed"]["credential"], "operator-box");
    let answered = all["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["seq"] == question)
        .unwrap();
    assert_eq!(answered["closed"]["answer"]["from"], "direct", "{all}");
    // RAL-150: and marked as ticked in the viewer, so the team is told it carries no answer.
    assert_eq!(answered["closed"]["via"], "viewer", "{all}");
}

/// The record count of the viewer's ledger, as `rally inbox --all` gives it.
fn ledger_head(viewer: &Viewer) -> u64 {
    let out = rally()
        .arg("--db")
        .arg(&viewer._db.url)
        .arg("--head-file")
        .arg(viewer._dir.path().join("ledger.head"))
        .args(["inbox", "--all"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice::<Value>(&out.stdout).unwrap()["as_of"]
        .as_u64()
        .unwrap()
}

/// Ticks `item` off at a terminal, as `name`, as an agent would.
fn done_at_terminal(viewer: &Viewer, item: u64, name: &str) {
    let out = rally()
        .arg("--db")
        .arg(&viewer._db.url)
        .arg("--head-file")
        .arg(viewer._dir.path().join("ledger.head"))
        .args(["--credential", "a1", "--as", name, "inbox", "done"])
        .arg(item.to_string())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// RAL-234: an item ticked off elsewhere, at a terminal, shows in the viewer within seconds, not at
/// its 30-second read, as a ticked row saying who closed it and when, outside the open count; and
/// a tick from the page in the gap is answered with that close, and writes nothing.
#[test]
fn an_item_ticked_elsewhere_shows_as_ticked_within_seconds() {
    let viewer = start_ticking();
    let status = inbox_status(&viewer, 3);
    let notice = status["ledger"]["inbox"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["note"] == "a notice")
        .unwrap()["seq"]
        .as_u64()
        .unwrap();
    let token = status["tick"]["token"].as_str().unwrap().to_owned();
    let generation = |viewer: &Viewer| -> u64 {
        let (_, text) = get(viewer, "/api/fresh");
        serde_json::from_str::<Value>(body_of(&text)).unwrap()["generation"]
            .as_u64()
            .unwrap()
    };
    let read_before = generation(&viewer);
    let closed_at = std::time::Instant::now();
    done_at_terminal(&viewer, notice, "lucid-stag");
    // Far sooner than the viewer's 30-second read.
    let status = inbox_status(&viewer, 2);
    assert!(
        closed_at.elapsed() < std::time::Duration::from_secs(15),
        "took {:?}",
        closed_at.elapsed()
    );
    assert!(generation(&viewer) > read_before);
    let row = status["ledger"]["inbox"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["seq"] == notice)
        .cloned()
        .unwrap_or_else(|| panic!("the ticked item isn't shown: {status}"));
    assert_eq!(row["closed"]["by"], "lucid-stag", "{row}");
    assert!(row["closed"]["at_ms"].as_i64().is_some(), "{row}");
    assert_eq!(status["ledger"]["inbox"]["open"], 2);

    // The page's tick in the gap: answered with the close, nothing more written.
    let before = ledger_head(&viewer);
    let (code, text) = post_tick(&viewer, notice, &format!("x-rally-tick: {token}\r\n"));
    assert_eq!(code, 200, "{text}");
    let answer: Value = serde_json::from_str(body_of(&text)).unwrap();
    assert_eq!(answer["already_closed"]["by"], "lucid-stag", "{answer}");
    assert_eq!(answer["already_closed"]["at_ms"], row["closed"]["at_ms"]);
    assert_eq!(ledger_head(&viewer), before, "no second close");
}

/// RAL-146, in the browser: the operator's inbox panel shows the urgent item first, marked, with
/// a box to tick; ticking it takes it off the open list, and it stays a while as a ticked row, last
/// and dimmed, its box ticked and disabled (RAL-234).
#[test]
fn ticking_an_item_in_the_browser_takes_it_off_the_list() {
    let Some(chrome) = browser() else { return };
    let viewer = start_ticking();
    inbox_status(&viewer, 3);
    let probe = r##"(async () => {
      const wait = async (test) => {
        for (let i = 0; i < 150 && !test(); i++) await new Promise((r) => setTimeout(r, 100));
        return test();
      };
      const rows = () => [...document.querySelectorAll("#inbox .inbox-item")];
      await wait(() => rows().length === 3);
      const before = rows().map((row) => ({
        text: row.textContent, urgent: row.classList.contains("urgent"),
        box: Boolean(row.querySelector("input.inbox-tick")),
      }));
      const heading = document.getElementById("inbox-title").textContent;
      const question = rows().find((row) => row.textContent.includes("may we?"));
      const questionText = question ? question.textContent : "";
      const questionLabel = question ? question.querySelector("input.inbox-tick").getAttribute("aria-label") : "";
      const count = (document.querySelector(".inbox-count") || {}).textContent || "";
      rows()[0].querySelector("input.inbox-tick").click();
      const gone = await wait(() => rows().length === 3
        && document.getElementById("inbox-title").textContent.includes("2 items open")
        && rows()[2].classList.contains("done")
        && rows()[2].textContent.includes("restart the service")
        && rows()[2].textContent.includes("✓ operator, "));
      const last = rows()[2];
      const lastBox = last.querySelector("input.inbox-tick");
      return { before, heading, count, gone, questionText, questionLabel,
        doneBox: { checked: lastBox.checked, disabled: lastBox.disabled },
        doneOpacity: getComputedStyle(last).opacity, doneUrgent: last.classList.contains("urgent"),
        after: rows().map((row) => row.textContent) };
    })()"##;
    let seen = in_browser(&viewer, &chrome, Some(probe));
    let probe = &seen["probe"];
    assert_eq!(probe["before"][0]["urgent"], true, "{seen}");
    assert!(
        probe["before"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .contains("sudo systemctl restart rally"),
        "{seen}"
    );
    assert_eq!(probe["before"][0]["box"], true, "{seen}");
    assert!(
        probe["heading"]
            .as_str()
            .unwrap_or_default()
            .contains("3 items open, 1 urgent"),
        "{seen}"
    );
    assert!(
        probe["count"]
            .as_str()
            .unwrap_or_default()
            .contains("3 items open"),
        "{seen}"
    );
    assert_eq!(probe["gone"], true, "{seen}");
    assert_eq!(
        probe["doneBox"],
        json!({"checked": true, "disabled": true}),
        "{seen}"
    );
    assert_eq!(probe["doneOpacity"], "0.55", "{seen}");
    assert_eq!(probe["doneUrgent"], false, "{seen}");
    // RAL-150: a question's row says what its tick means.
    assert!(
        probe["questionText"]
            .as_str()
            .unwrap_or_default()
            .contains("Ticking it records that it was answered elsewhere"),
        "{seen}"
    );
    assert!(
        probe["questionLabel"]
            .as_str()
            .unwrap_or_default()
            .starts_with("Answered elsewhere"),
        "{seen}"
    );
    inbox_status(&viewer, 2);
}

/// RAL-234, in the browser: an item ticked at a terminal shows as a ticked row naming who and when.
/// A click on an item someone closed in the gap before the page knew is shown ticked, in the good
/// style, never red; a real refusal (a token not this page's) is still red.
#[test]
fn an_item_ticked_elsewhere_shows_ticked_and_a_late_click_is_never_red() {
    let Some(chrome) = browser() else { return };
    let viewer = start_ticking();
    let status = inbox_status(&viewer, 3);
    let notice = status["ledger"]["inbox"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["note"] == "a notice")
        .unwrap()["seq"]
        .as_u64()
        .unwrap();
    done_at_terminal(&viewer, notice, "lucid-stag");
    inbox_status(&viewer, 2);
    let probe = r##"(async () => {
      const wait = async (test) => {
        for (let i = 0; i < 150 && !test(); i++) await new Promise((r) => setTimeout(r, 100));
        return test();
      };
      const rows = () => [...document.querySelectorAll("#inbox .inbox-item")];
      const row = (note) => rows().find((r) => r.textContent.includes(note));
      await wait(() => rows().length === 3 && row("a notice") && row("a notice").classList.contains("done"));
      const elsewhere = row("a notice");
      const elsewhereLine = elsewhere.querySelector(".inbox-ticked");
      const elsewhereBox = elsewhere.querySelector("input.inbox-tick");
      const first = {
        line: elsewhereLine ? elsewhereLine.textContent : "",
        lineClass: elsewhereLine ? elsewhereLine.className : "",
        checked: elsewhereBox.checked, disabled: elsewhereBox.disabled,
        heading: document.getElementById("inbox-title").textContent,
      };
      // Hold the page on what it has, as if its next read hadn't come yet, and close the urgent
      // item behind its back; then click it.
      const real = window.fetch.bind(window);
      const held = await (await real("/api/status", { cache: "no-store" })).text();
      let badToken = false;
      window.fetch = (url, options) => {
        if (url === "/api/status") return Promise.resolve(new Response(held, { status: 200, headers: { "content-type": "application/json" } }));
        if (url === "/api/fresh") return Promise.resolve(new Response('{"generation":0}', { status: 200 }));
        if (url === "/api/tick" && badToken) {
          options = { ...options, headers: { ...options.headers, "x-rally-tick": "0".repeat(64) } };
        }
        return real(url, options);
      };
      const token = lastStatus.tick.token;
      const urgent = row("restart the service");
      const urgentSeq = Number(urgent.dataset.seq);
      const behind = await real("/api/tick", { method: "POST", cache: "no-store",
        headers: { "content-type": "application/json", "x-rally-tick": token },
        body: JSON.stringify({ item: urgentSeq }) });
      urgent.querySelector("input.inbox-tick").click();
      await wait(() => { const r = row("restart the service"); const p = r && r.querySelector(".inbox-ticked, .warning");
        return p && !p.textContent.startsWith("Ticking"); });
      const late = row("restart the service").querySelector(".inbox-ticked, .warning");
      // A real refusal: the question, with a token not this page's.
      badToken = true;
      row("may we?").querySelector("input.inbox-tick").click();
      await wait(() => row("may we?").querySelector(".warning"));
      const refused = row("may we?").querySelector(".warning, .inbox-ticked");
      return { first, behind: behind.status,
        late: { text: late.textContent, cls: late.className },
        refused: refused ? { text: refused.textContent, cls: refused.className } : null };
    })()"##;
    let seen = in_browser(&viewer, &chrome, Some(probe));
    let probe = &seen["probe"];
    let line = probe["first"]["line"].as_str().unwrap_or_default();
    assert!(line.starts_with("✓ lucid-stag, "), "{seen}");
    assert!(
        probe["first"]["lineClass"]
            .as_str()
            .unwrap_or_default()
            .contains("good"),
        "{seen}"
    );
    assert_eq!(probe["first"]["checked"], true, "{seen}");
    assert_eq!(probe["first"]["disabled"], true, "{seen}");
    assert!(
        probe["first"]["heading"]
            .as_str()
            .unwrap_or_default()
            .contains("2 items open, 1 urgent"),
        "{seen}"
    );
    assert_eq!(probe["behind"], 200, "{seen}");
    let late = probe["late"]["text"].as_str().unwrap_or_default();
    assert!(late.starts_with("✓ operator, "), "{seen}");
    assert!(
        probe["late"]["cls"]
            .as_str()
            .unwrap_or_default()
            .contains("good"),
        "{seen}"
    );
    assert!(
        !probe["late"]["cls"]
            .as_str()
            .unwrap_or_default()
            .contains("warning"),
        "{seen}"
    );
    assert!(
        probe["refused"]["text"]
            .as_str()
            .unwrap_or_default()
            .starts_with("Not ticked: that tick isn't from this page"),
        "{seen}"
    );
    assert_eq!(probe["refused"]["cls"], "warning", "{seen}");
}

/// RAL-352: the viewer takes a new port at each start, and what the browser remembers outlasts that: the
/// Lantern's table, and the folded inbox on Details. One browser goes from one viewer to
/// another, on another port.
#[test]
fn what_the_browser_remembers_outlasts_a_new_port() {
    let Some(chrome) = browser() else { return };
    let rally = |db: &Database, dir: &std::path::Path| {
        for args in [
            &[
                "open-rally",
                "--name",
                "Launch",
                "--project",
                "APP",
                "--team",
                "team-1",
            ][..],
            &[
                "new-story",
                "APP",
                "--title",
                "First",
                "--roadmap",
                "/dev/null",
            ][..],
        ] {
            let status = on(db, dir)
                .args(["--credential", "a1", "--as", "team-1"])
                .args(args)
                .status()
                .unwrap();
            assert!(status.success(), "{args:?}");
        }
    };
    let lantern = |last: &str| {
        format!(
            r##"(async () => {{
        const until = Date.now() + 20000;
        while (!document.querySelector(".switch") && Date.now() < until) await new Promise((r) => setTimeout(r, 50));
        const seen = {{ port: location.port, chosen: Boolean(document.getElementById("stories")) }};
        {last}
        return seen;
    }})()"##
        )
    };
    let details = |last: &str| {
        format!(
            r##"(() => {{
        const fold = document.getElementById("inbox-fold");
        const seen = {{ port: location.port, chosen: fold.getAttribute("aria-expanded") === "false" }};
        {last}
        return seen;
    }})()"##
        )
    };
    for (page, choose, look) in [
        (
            "/",
            lantern(r#"document.querySelector(".switch button:last-child").click();"#),
            lantern(""),
        ),
        ("/details", details("fold.click();"), details("")),
    ] {
        let (first, second) = (
            start_after("[]", None, 60, rally),
            // A longer code, since it's used only after the first viewer's page.
            start_after("[]", None, 300, rally),
        );
        let there = format!("http://{}{}", second.address, login(&second));
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), &look).unwrap();
        let (ok, seen, stderr) = run_browser_env(
            &first,
            &chrome,
            Some(&choose),
            None,
            None,
            &[
                ("RALLY_BROWSER_PAGE", page),
                ("RALLY_BROWSER_MOVED_URL", &there),
                ("RALLY_BROWSER_MOVED_PROBE", file.path().to_str().unwrap()),
            ],
        );
        assert!(ok, "{seen}\n{stderr}");
        nothing_of_the_browser_survives(&seen);
        let (before, after) = (&seen["probe"], &seen["moved"]);
        assert_eq!(before["chosen"], false, "{page}: {seen}");
        assert_ne!(before["port"], after["port"], "{page}: {seen}");
        assert_eq!(after["chosen"], true, "{page}: {seen}");
    }
}

/// RAL-193, in the browser: the arrow beside the operator inbox's heading folds its panel away, by
/// a button that says whether it's open; folded, the heading still gives the counts, the urgent one
/// too, in the urgent colour; it stays folded across a reload, and unfolds again.
#[test]
fn the_operator_inbox_folds_away_and_stays_folded_across_a_reload() {
    let Some(chrome) = browser() else { return };
    let viewer = start_ticking();
    inbox_status(&viewer, 3);
    // Each read waits on what it reads: the board's first draw, then the inbox's rows.
    let state = r##"
      const wait = async (test) => {
        for (let i = 0; i < 200 && !test(); i++) await new Promise((r) => setTimeout(r, 100));
        return test();
      };
      const button = () => document.getElementById("inbox-fold");
      const body = () => document.getElementById("inbox-body");
      const state = () => ({
        expanded: button().getAttribute("aria-expanded"),
        controls: button().getAttribute("aria-controls"),
        tag: button().tagName,
        bodyHidden: body().hidden,
        panelShown: document.getElementById("inbox").getBoundingClientRect().height > 0,
        heading: document.getElementById("inbox-title").textContent,
        urgent: document.getElementById("inbox-title").dataset.urgent,
        stored: (document.cookie.split("; ").find((c) => c.startsWith("rally-inbox-folded=")) || "").split("=")[1] || null,
      });
      await wait(() => document.querySelectorAll("#inbox .inbox-item").length === 3);
    "##;
    let probe = format!(
        r##"(async () => {{ {state}
      const open = state();
      button().focus();
      button().click();
      const folded = state();
      return {{ open, folded, focused: document.activeElement === button() }};
    }})()"##
    );
    let reload = format!(
        r##"(async () => {{ {state}
      const afterReload = state();
      button().click();
      const unfolded = state();
      return {{ afterReload, unfolded }};
    }})()"##
    );
    let reload_file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(reload_file.path(), &reload).unwrap();
    let (ok, seen, stderr) = run_browser_env(
        &viewer,
        &chrome,
        Some(&probe),
        None,
        None,
        &[(
            "RALLY_BROWSER_RELOAD_PROBE",
            reload_file.path().to_str().unwrap(),
        )],
    );
    assert!(ok, "{seen}\n{stderr}");
    nothing_of_the_browser_survives(&seen);
    let (first, again) = (&seen["probe"], &seen["reloaded"]);
    // Open by default, through a button that says so and names what it controls.
    let open = &first["open"];
    assert_eq!(open["tag"], "BUTTON", "{seen}");
    assert_eq!(open["expanded"], "true", "{seen}");
    assert_eq!(open["controls"], "inbox-body", "{seen}");
    assert_eq!(open["panelShown"], true, "{seen}");
    assert!(open["stored"].is_null(), "{seen}");
    // Folded: the panel is gone, the heading keeps every count and the urgent colour.
    for folded in [&first["folded"], &again["afterReload"]] {
        assert_eq!(folded["expanded"], "false", "{seen}");
        assert_eq!(folded["bodyHidden"], true, "{seen}");
        assert_eq!(folded["panelShown"], false, "{seen}");
        assert!(
            folded["heading"]
                .as_str()
                .unwrap_or_default()
                .contains("3 items open, 1 urgent"),
            "{seen}"
        );
        assert_eq!(folded["urgent"], "yes", "{seen}");
        assert_eq!(folded["stored"], "yes", "{seen}");
    }
    assert_eq!(first["focused"], true, "{seen}");
    // And unfolded again, forgotten.
    let unfolded = &again["unfolded"];
    assert_eq!(unfolded["expanded"], "true", "{seen}");
    assert_eq!(unfolded["panelShown"], true, "{seen}");
    assert!(unfolded["stored"].is_null(), "{seen}");
}

/// What the roster panel shows, in order, for RAL-202: the live table's teams, the folded stale
/// section's summary and its teams, and the "Now" strip's busy names.
const STALE_PROBE: &str = r##"(async () => {
  const deadline = Date.now() + 20000;
  const panel = () => [...document.querySelectorAll("#teams .group")]
    .find((g) => g.querySelector("h3")?.textContent === "On the roster");
  while (Date.now() < deadline && !(panel()?.textContent || "").includes("Read with")) {
    await new Promise((r) => setTimeout(r, 250));
  }
  const group = panel();
  const folded = group && group.querySelector("details.stale-sessions");
  const firstCell = (table) => table ? [...table.querySelectorAll("tr")].slice(1)
    .map((tr) => tr.querySelector("td")?.textContent || "") : [];
  const liveTable = group && [...group.querySelectorAll(".table-wrap")]
    .find((wrap) => !wrap.closest("details"));
  return {
    live: firstCell(liveTable),
    stale_summary: folded ? folded.querySelector("summary").textContent : null,
    stale_open: folded ? folded.open : null,
    stale: firstCell(folded && folded.querySelector(".table-wrap")),
    now: [...document.querySelectorAll(".activity-now li")].map((li) => li.dataset.session),
  };
})()"##;

/// RAL-202, in the browser: live sessions come first, the most recently active first; rows no live
/// shim backs (bound to no connection, or pid 0) fold under one "stale sessions" line with a count,
/// closed until clicked, each saying why it's stale and never "connected N ago"; and a stale row's
/// "busy" never shows as someone working now.
#[test]
fn the_roster_puts_live_sessions_first_and_folds_stale_ones_away() {
    let Some(chrome) = browser() else { return };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let row = |nick: &str, pid: u64, bound: bool, active_ago: u64, activity: &str| {
        serde_json::json!({"nickname": nick, "wake": "none",
            "declared": {"machine": "Murph", "project": "rally", "pid": pid, "activity": activity,
                         "connected_at": now - 3_600_000, "last_activity_at": now - active_ago},
            "recorded": {"bound_to_connection": bound, "waiting": false, "waiting_until": null}})
    };
    let roster = serde_json::json!({"sessions": [
        row("older-live", 11, true, 600_000, "idle"),
        // Leftovers: no hook for longer than RAL-253's 10 minutes, so nothing backs them.
        row("ghost-unbound", 12, false, 1_200_000, "busy"),
        row("newer-live", 13, true, 5_000, "busy"),
        row("ghost-no-pid", 0, true, 1_800_000, "idle"),
    ]})
    .to_string();
    let viewer = start_after_with(
        "[]",
        None,
        60,
        |_, _| {},
        |dir| {
            let marshal = fake_roster_command(dir, "marshal-shim", &roster, 0);
            vec!["--roster-from".into(), marshal]
        },
    );
    let seen = in_browser(&viewer, &chrome, Some(STALE_PROBE));
    let probe = &seen["probe"];
    println!("{probe:#}");
    let live: Vec<&str> = probe["live"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(
        live[0].starts_with("newer-live") && live[1].starts_with("older-live"),
        "{probe}"
    );
    assert_eq!(live.len(), 2, "{probe}");
    assert!(
        live.iter().all(|cell| cell.contains("connected")),
        "{probe}"
    );
    let summary = probe["stale_summary"].as_str().unwrap_or_default();
    assert!(summary.starts_with("2 stale sessions"), "{probe}");
    assert_eq!(probe["stale_open"], false, "folded until clicked: {probe}");
    let stale: Vec<&str> = probe["stale"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(
        stale[0].starts_with("ghost-unbound")
            && stale[0].contains("stale: bound to no connection [recorded]"),
        "{probe}"
    );
    assert!(
        stale[1].starts_with("ghost-no-pid") && stale[1].contains("stale: its pid is 0 [declared]"),
        "{probe}"
    );
    assert!(
        stale.iter().all(|cell| !cell.contains("connected ")),
        "never connected-ago: {probe}"
    );
    assert!(
        !probe["now"]
            .as_array()
            .unwrap()
            .iter()
            .any(|n| n == "ghost-unbound"),
        "{probe}"
    );
}

/// RAL-208: `#/inbox/<record>`, the route `rally view --window --at` opens, marks that item and opens
/// a folded inbox for it; one that isn't open, or a team the rally doesn't show, is said under the
/// header rather than nothing happening; and leaving the route clears both.
#[test]
fn a_route_marks_the_item_it_names_or_says_it_isnt_there() {
    let Some(chrome) = browser() else { return };
    let viewer = start_ticking();
    let status = inbox_status(&viewer, 3);
    let seq = status["ledger"]["inbox"]["items"][1]["seq"]
        .as_u64()
        .unwrap();
    let probe = format!(
        r##"(async () => {{
      const wait = async (test) => {{
        for (let i = 0; i < 200 && !test(); i++) await new Promise((r) => setTimeout(r, 50));
        return test();
      }};
      await wait(() => document.querySelectorAll("#inbox .inbox-item").length === 3);
      const seen = () => {{
        const note = document.getElementById("focus-note");
        return {{
          marked: [...document.querySelectorAll("[data-focus]")].map((n) => n.dataset.seq || n.tagName),
          note: note.hidden ? null : note.textContent,
          inboxShown: !document.getElementById("inbox-body").hidden,
        }};
      }};
      const go = async (hash, test) => {{
        location.hash = hash;
        await wait(test);
        return seen();
      }};
      foldInbox(true, false);
      const item = await go("#/inbox/{seq}", () => document.querySelector("[data-focus]"));
      // A redraw patches the mark away, and the next draw puts it back.
      show(structuredClone(lastStatus), Date.now());
      const redrawn = seen();
      const gone = await go("#/inbox/999999", () => !document.getElementById("focus-note").hidden);
      const team = await go("#/team/no-such-team", () => /no-such-team/.test(document.getElementById("focus-note").textContent));
      const home = await go("#/", () => document.getElementById("focus-note").hidden);
      return {{ item, redrawn, gone, team, home }};
    }})()"##
    );
    let seen = in_browser(&viewer, &chrome, Some(&probe));
    let p = &seen["probe"];
    for at in ["item", "redrawn"] {
        assert_eq!(p[at]["marked"], json!([seq.to_string()]), "{at}: {seen}");
        assert_eq!(p[at]["note"], Value::Null, "{at}: {seen}");
        assert_eq!(
            p[at]["inboxShown"], true,
            "a folded inbox opens for it: {seen}"
        );
    }
    assert_eq!(p["gone"]["marked"], json!([]), "{seen}");
    assert!(
        p["gone"]["note"]
            .as_str()
            .unwrap_or_default()
            .contains("#999999 isn't open"),
        "{seen}"
    );
    assert!(
        p["team"]["note"]
            .as_str()
            .unwrap_or_default()
            .contains("No team no-such-team"),
        "{seen}"
    );
    assert_eq!(p["home"]["marked"], json!([]), "{seen}");
    assert_eq!(p["home"]["note"], Value::Null, "{seen}");
}

/// A child killed when it goes out of scope.
struct Stopped(std::process::Child);

impl Drop for Stopped {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Starts `command` and gives what its first line says.
fn started(command: &mut Command) -> (std::process::Child, Value) {
    let mut child = command.stdout(Stdio::piped()).spawn().unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    (child, serde_json::from_str(&line).unwrap())
}

/// RAL-284, through a real service: a viewer with the dashboard's own pairing (`add-machine
/// --viewer`) and nothing beside it ticks and answers, an answer comes only from its page, and one
/// Marshal can't take is kept, shown as waiting, and found by the team at `rally next`.
#[test]
fn the_page_answers_a_question_through_the_dashboards_own_pairing() {
    let dir = tempfile::tempdir().unwrap();
    let db = scratch_pg::shared().database();
    let state = dir.path().join("state");
    let (service, said) = started(
        on(&db, dir.path())
            .args([
                "serve",
                "--bind",
                "127.0.0.1:0",
                "--min-free-bytes",
                "0",
                "--answers",
            ])
            .args([
                "--burst",
                "1000",
                "--write-burst",
                "1000",
                "--heavy-burst",
                "1000",
            ])
            .arg("--state-dir")
            .arg(&state),
    );
    let _service = Stopped(service);
    let at = said["listening"].as_str().unwrap().to_owned();
    for _ in 0..600 {
        if TcpStream::connect(&at).is_ok() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let pair = |name: &str, flags: &[&str]| {
        let code = dir.path().join(format!("{name}.pair"));
        let out = rally()
            .args(["add-machine", name, "--address", &at])
            .args(flags)
            .arg("--state-dir")
            .arg(&state)
            .arg("--out")
            .arg(&code)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let pairing = rally::access::Pairing::parse(&std::fs::read_to_string(&code).unwrap());
        let config = dir.path().join(format!("{name}.json"));
        std::fs::write(&config, serde_json::to_string(&pairing.unwrap()).unwrap()).unwrap();
        config
    };
    let team = pair("a1", &[]);
    let dashboard = pair("dashboard", &["--viewer"]);
    let elsewhere = tempfile::tempdir().unwrap();
    let as_team = |args: &[&str]| -> Value {
        let out = rally()
            .env("RALLY_CONFIG", &team)
            .env("RALLY_NAME", "calm-otter")
            .current_dir(elsewhere.path())
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    };
    as_team(&[
        "block",
        "--team",
        "ral",
        "--on-team",
        "operator",
        "--note",
        "which colour?",
    ]);
    as_team(&[
        "inbox",
        "add",
        "--team",
        "ral",
        "--action",
        "--note",
        "restart it",
    ]);

    let projects = dir.path().join("projects.json");
    std::fs::write(&projects, "[]").unwrap();
    let key_file = dir.path().join("web-key");
    let (child, said) = started(
        rally()
            .env("RALLY_CONFIG", &dashboard)
            .args(["web", "--bind", "127.0.0.1:0", "--projects"])
            .arg(&projects)
            .arg("--key-file")
            .arg(&key_file),
    );
    let mut viewer = Viewer {
        child,
        address: said["listening"].as_str().unwrap().to_owned(),
        key: std::fs::read_to_string(&key_file).unwrap(),
        key_file,
        session: String::new(),
        _db: db,
        _dir: dir,
    };
    viewer.session = sign_in(&viewer);

    let status = inbox_status(&viewer, 2);
    assert_eq!(status["answers"]["available"], true, "{status}");
    assert_eq!(status["tick"]["available"], true, "{status}");
    assert_eq!(status["ledger"]["inbox"]["items"][0]["answerable"], true);
    let token = format!(
        "x-rally-tick: {}\r\n",
        status["tick"]["token"].as_str().unwrap()
    );
    let post = |origin: &str, extra: &str, body: &Value| {
        let body = body.to_string();
        let headers = format!(
            "Cookie: rally_view={}\r\nOrigin: {origin}\r\nContent-Length: {}\r\n{extra}",
            viewer.session,
            body.len()
        );
        let (code, text) = bare_with_body(
            &viewer,
            "POST",
            "/api/answer",
            &viewer.address,
            &headers,
            &body,
        );
        let said = serde_json::from_str(body_of(&text)).unwrap_or(Value::Null);
        (code, said)
    };
    let here = format!("http://{}", viewer.address);
    let blue = json!({"item": 1, "answer": "blue", "key": "0123456789abcdef"});
    assert_eq!(post(&here, "", &blue).0, 403, "without the page's token");
    assert_eq!(post("http://evil.example", &token, &blue).0, 403);

    let (code, said) = post(&here, &token, &blue);
    assert_eq!(
        (code, &said["delivery"]),
        (200, &json!("waiting")),
        "{said}"
    );
    assert_eq!(said["recorded"], 3, "{said}");
    assert_eq!(post(&here, &token, &blue).1["repeat"], true);
    let (code, said) = post(&here, &token, &json!({"item": 1, "answer": "red"}));
    assert_eq!(
        (code, &said["answer"]["text"]),
        (409, &json!("blue")),
        "{said}"
    );
    let red = json!({"item": 1, "answer": "red", "replaces": 3});
    assert_eq!(post(&here, &token, &red).1["recorded"], 4);

    // The first answer already left one open, so the count can't say that the second has been read.
    let answered = |status: &Value| {
        let items = status["ledger"]["inbox"]["items"].as_array()?;
        items.iter().find(|row| row["seq"] == 1).cloned()
    };
    let status = status_when(&viewer, "the changed answer", |status| {
        answered(status).is_some_and(|row| row["answer"]["text"] == "red")
    });
    assert_eq!(status["ledger"]["inbox"]["open"], 1, "{status}");
    let row = answered(&status).unwrap();
    assert_eq!(row["answer"]["replaced"], 1, "{row}");
    assert_eq!(row["answer"]["delivery"], "waiting", "{row}");
    let next = as_team(&["next", "--team", "ral"]);
    let told = &next["answers"]["from_the_dashboard"][0];
    assert_eq!(
        (&told["asked"], &told["answer"]),
        (&json!("which colour?"), &json!("red")),
        "{next}"
    );

    // Its tick goes through the same pairing.
    let (code, text) = post_tick(&viewer, 2, &token);
    assert_eq!(code, 200, "{text}");
    let all = as_team(&["inbox", "--all"]);
    let ticked = all["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["seq"] == 2);
    assert_eq!(
        ticked.unwrap()["closed"]["credential"],
        "dashboard",
        "{all}"
    );
}

/// RAL-367: the page shows what `rally role` does, for a role with instructions, one with nothing, and one whose
/// priorities are older than what came since. The words are the agents', so none of them is markup.
#[test]
fn each_role_s_name_opens_what_it_is_told_and_is_doing() {
    let Some(chrome) = browser() else { return };
    let viewer = start_after("[]", None, 60, |db, dir| {
        let write = |who: &str, args: &[&str]| {
            let out = on(db, dir)
                .args(["--credential", "a1", "--as", who])
                .args(args)
                .output()
                .unwrap();
            let why = String::from_utf8_lossy(&out.stderr);
            assert!(out.status.success(), "{args:?}: {why}");
        };
        let told = |scope: &str, words: &str| {
            let what = [
                "grant", "--team", "watchman", "--scope", scope, "--direct", "--note", words,
            ];
            write("watchman", &what);
        };
        write(
            "watchman",
            &[
                "open-rally",
                "--name",
                "Launch",
                "--project",
                "APP",
                "--team",
                "team-1",
                "--team",
                "team-2",
            ],
        );
        for (story, team) in [("APP-1", "team-1"), ("APP-2", "team-2")] {
            write("watchman", &["ready", story]);
            write(team, &["claim", story, "--team", team]);
        }
        told(
            "instruction",
            "merge everything once it's <b>checked</b>, but ask me before a release",
        );
        told("instruction in shop", "never on a Friday");
        write(
            "watchman",
            &[
                "team-state",
                "watchman",
                "working",
                "--note",
                "checking APP-7 from team-1; then the release notes",
            ],
        );
        write(
            "team-1",
            &[
                "block",
                "--team",
                "team-1",
                "--on-team",
                "watchman",
                "--story",
                "APP-1",
                "--note",
                "which port?",
            ],
        );
    });
    let probe = r##"(async () => {
        const wait = async (test, what) => {
            const until = Date.now() + 20000;
            while (!test()) {
                if (Date.now() > until) throw new Error("never: " + what);
                await new Promise((r) => setTimeout(r, 20));
            }
        };
        await wait(() => document.querySelector("#roles") && document.querySelector("#teams"), "the roles");
        const box = document.querySelector("#role");
        const names = [...document.querySelectorAll("[data-role]")];
        const seen = { names: names.map((one) => one.textContent), line: document.querySelector("#roles span").textContent };
        const open = (who) => {
            document.querySelector(`[data-role="${who}"]`).click();
            const lines = [...box.querySelectorAll("h2, h3, p, li")].map((one) => one.textContent);
            return lines.map((line) => line.replace(/\d\d:\d\d/g, "TIME").replace(day(Date.now()), "DAY"));
        };
        seen.watchman = open("watchman");
        seen.markup = box.querySelector("b") !== null;
        seen.modal = box.matches(":modal");
        // Drawn again while it's open, and closed: the focus goes back to the name.
        draw(true);
        seen.still = box.open;
        box.querySelector("button").click();
        await wait(() => document.activeElement.dataset.role, "the focus");
        seen.back = [box.open, document.activeElement.dataset.role];
        seen.team = open("team-2");
        box.close();
        // A service too old to say: the names are only names.
        status.lantern = { ...status.lantern, roles: null };
        draw(true);
        seen.old = [document.querySelectorAll("[data-role]").length, document.querySelector("#roles"), document.querySelector("#teams b").textContent];
        return seen;
    })()"##;
    let (ok, seen, stderr) = run_browser_env(
        &viewer,
        &chrome,
        Some(probe),
        None,
        None,
        &[("RALLY_BROWSER_PAGE", "/")],
    );
    assert!(ok, "{seen}\n{stderr}");
    let seen = &seen["probe"];
    assert_eq!(
        seen["names"],
        json!(["Watchman", "Lamplighter", "team-1", "team-2"]),
        "{seen}"
    );
    assert_eq!(
        seen["line"],
        "checking APP-7 from team-1; then the release notes"
    );
    assert_eq!(
        seen["watchman"],
        json!([
            "The Watchman",
            "Talks with you, splits the work, starts the teams, checks what they finish and reports.",
            "Your instructions",
            "DAYmerge everything once it's <b>checked</b>, but ask me before a release",
            "DAY, in shopnever on a Friday",
            "Now, as of TIME",
            "checking APP-7 from team-1; then the release notes",
            "Since then",
            "team-1 waits for the watchman on APP-1 (TIME)"
        ]),
        "{seen}"
    );
    assert_eq!(
        (&seen["markup"], &seen["modal"], &seen["still"]),
        (&json!(false), &json!(true), &json!(true))
    );
    assert_eq!(seen["back"], json!([false, "watchman"]));
    assert_eq!(
        seen["team"],
        json!([
            "team-2",
            "Does the stories the Watchman gives it, in its own copy of the project.",
            "Your instructions",
            "None on record.",
            "In hand",
            "Nothing noted yet."
        ]),
        "{seen}"
    );
    assert_eq!(seen["old"], json!([0, null, "team-1"]));
}
