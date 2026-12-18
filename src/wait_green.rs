//! `rally wait-green <PR or sha>` (RAL-185): wait until every check on a pinned head has finished,
//! and say whether each passed. On 2026-11-14 a team's home-made waiter, a jq loop, never exited,
//! so for a whole night green pull requests sat unsubmitted while the merge queue waited on them.
//! This is the one waiter every team can use instead.
//!
//! Observed, recording nothing. Which checks to wait for is read, not assumed: every check that ran
//! on the base branch's tip (GitHub's check runs and commit statuses, such as ci-local's
//! `local/check`), unless `--check` names them. So a head whose GitHub checks have finished but
//! whose local statuses haven't been posted yet is still waiting, not green. A pull request's head
//! is pinned when the wait starts: if the pull request moves to another commit, the wait ends and
//! says so, since a green on the old head says nothing about the new one.

use std::collections::BTreeMap;
use std::time::Duration;

use serde_json::{Value, json};

/// One check on a commit, the newest of its name: a check run or a commit status.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Check {
    pub name: String,
    /// `pending`, `success`, or what else it ended as (`failure`, `cancelled`, `timed_out`, ...).
    pub state: String,
    pub url: Option<String>,
}

/// The checks on a commit, from `GET /repos/{repo}/commits/{sha}/check-runs` and `.../status`.
/// A check run re-run under the same name is given once, its newest run.
pub fn checks(check_runs: &Value, status: &Value) -> Vec<Check> {
    let mut by_name: BTreeMap<String, (u64, Check)> = BTreeMap::new();
    for run in check_runs["check_runs"].as_array().into_iter().flatten() {
        let Some(name) = run["name"].as_str() else {
            continue;
        };
        let id = run["id"].as_u64().unwrap_or(0);
        let state = if run["status"] == "completed" {
            run["conclusion"].as_str().unwrap_or("unknown").to_owned()
        } else {
            "pending".to_owned()
        };
        let check = Check {
            name: name.to_owned(),
            state,
            url: run["html_url"].as_str().map(str::to_owned),
        };
        match by_name.get(name) {
            Some((newer, _)) if *newer > id => {}
            _ => {
                by_name.insert(name.to_owned(), (id, check));
            }
        }
    }
    // GitHub's combined status already gives the newest status of each context.
    for status in status["statuses"].as_array().into_iter().flatten() {
        let Some(name) = status["context"].as_str() else {
            continue;
        };
        let state = match status["state"].as_str() {
            Some("success") => "success",
            Some("pending") => "pending",
            Some("error") => "error",
            _ => "failure",
        };
        by_name.insert(
            name.to_owned(),
            (
                u64::MAX,
                Check {
                    name: name.to_owned(),
                    state: state.to_owned(),
                    url: status["target_url"].as_str().map(str::to_owned),
                },
            ),
        );
    }
    by_name.into_values().map(|(_, check)| check).collect()
}

/// Whether a finished check passed: a success, or a check GitHub skipped or found neutral.
fn passed(state: &str) -> bool {
    matches!(state, "success" | "neutral" | "skipped")
}

/// Where the checks on a head stand against the ones expected.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Standing {
    /// Every expected check is there and finished, and every check there passed.
    Green,
    /// A check finished and didn't pass: the first such is enough to end the wait.
    Red(Vec<Check>),
    /// Still running, or an expected check hasn't appeared yet: what's pending and what's missing.
    Waiting {
        pending: Vec<String>,
        missing: Vec<String>,
    },
}

/// Judges `checks` against `expected` (names). With nothing expected, at least one check must be
/// there, so a head nothing has started on yet isn't called green.
pub fn judge(checks: &[Check], expected: &[String]) -> Standing {
    let red: Vec<Check> = checks
        .iter()
        .filter(|check| check.state != "pending" && !passed(&check.state))
        .cloned()
        .collect();
    if !red.is_empty() {
        return Standing::Red(red);
    }
    let pending: Vec<String> = checks
        .iter()
        .filter(|check| check.state == "pending")
        .map(|check| check.name.clone())
        .collect();
    let mut missing: Vec<String> = expected
        .iter()
        .filter(|name| !checks.iter().any(|check| &check.name == *name))
        .cloned()
        .collect();
    if checks.is_empty() && missing.is_empty() {
        missing.push("any check".to_owned());
    }
    if pending.is_empty() && missing.is_empty() {
        Standing::Green
    } else {
        Standing::Waiting { pending, missing }
    }
}

/// How a wait ended.
/// The checks to wait for, by name, from those on the base branch's tip and its first parent
/// (RAL-238): every one that ran there, except one that was `skipped` or `neutral` on each commit
/// it appears on. A workflow that runs only on a push to the base (Marshal's release jobs) leaves
/// a skipped check on every tip, which a pull request's head never gets; waiting for it held every
/// green wait to its timeout (issue 1.39). A check that does appear on the head is still waited for.
pub fn expected_names(on_base: &[Vec<Check>]) -> Vec<String> {
    let mut ran: Vec<String> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    for commit in on_base {
        for check in commit {
            if !seen.contains(&check.name) {
                seen.push(check.name.clone());
            }
            if !matches!(check.state.as_str(), "skipped" | "neutral") && !ran.contains(&check.name)
            {
                ran.push(check.name.clone());
            }
        }
    }
    ran.sort();
    ran
}

/// The prefix of ci-local's commit statuses on Murph (`local/check`, `local/ci-config`, ...).
pub const LOCAL: &str = "local/";

/// Which checks gate (RAL-246, docs/wait-green.md "Which checks gate"): from `expected` (what ran
/// on the base, or `--check`'s names when `named`), the ones to wait for, and whether ci-local's
/// `local/*` statuses that aren't among them are only reported. The hosted checks gate wherever
/// the base has them (the operator's ruling of 2026-12-17): a `local/*` status there is shown but
/// not waited for, since the local runner queues every pull request behind one target directory
/// and can leave one pending for most of an hour after the hosted checks passed. Where the base
/// has nothing but `local/*` (a private repository such as RootyRoopsDAW, whose workflows only run
/// by hand), those are the gate and are waited for. `--check` names what gates: a `local/*` it
/// names is waited for, one it doesn't is reported.
pub fn gate(expected: Vec<String>, named: bool) -> (Vec<String>, bool) {
    if named {
        return (expected, true);
    }
    if expected.iter().any(|name| !name.starts_with(LOCAL)) {
        let hosted = expected
            .into_iter()
            .filter(|name| !name.starts_with(LOCAL))
            .collect();
        (hosted, true)
    } else {
        (expected, false)
    }
}

/// Whether `check` is only reported, not waited for, given what gates (`waited`) and whether
/// `local/*` outside it is reported (from [`gate`]).
pub fn reported_only(check: &Check, waited: &[String], local_reported: bool) -> bool {
    local_reported && check.name.starts_with(LOCAL) && !waited.contains(&check.name)
}

/// The reported-only checks that finished and didn't pass: not the gate, but a local red with the
/// hosted checks green usually means something real the hosted runners don't exercise.
pub fn finished_red(reported: &[Check]) -> Vec<Check> {
    reported
        .iter()
        .filter(|check| check.state != "pending" && !passed(&check.state))
        .cloned()
        .collect()
}

/// When a wait that starts at `now` gives up, as said when it starts (RAL-238): "gives up at
/// HH:MM UTC, in N min".
pub fn gives_up_at(now: std::time::SystemTime, timeout_ms: u64) -> String {
    let end = now + Duration::from_millis(timeout_ms);
    let secs = end
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let of_day = secs % 86_400;
    format!(
        "gives up at {:02}:{:02} UTC, in {} min",
        of_day / 3600,
        of_day % 3600 / 60,
        timeout_ms.div_ceil(60_000)
    )
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Ended {
    Green,
    Red,
    /// The pull request's head moved off the pinned commit: to this one.
    Moved(String),
    TimedOut,
    /// The pull request is merged or closed (RAL-238): nothing more will run on it. Its state.
    NotOpen(String),
}

impl Ended {
    /// The process's exit code: 0 green, 1 red, 3 moved, 4 timed out, 5 merged or closed (2 is a
    /// usage error).
    pub fn code(&self) -> u8 {
        match self {
            Self::Green => 0,
            Self::Red => 1,
            Self::Moved(_) => 3,
            Self::TimedOut => 4,
            Self::NotOpen(_) => 5,
        }
    }

    pub fn word(&self) -> &'static str {
        match self {
            Self::Green => "green",
            Self::Red => "red",
            Self::Moved(_) => "moved",
            Self::TimedOut => "timed_out",
            Self::NotOpen(_) => "not_open",
        }
    }
}

/// A pull request as it stands now: its head, and its state if it's no longer open.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrNow {
    pub head: String,
    /// `None` while it's open; else `merged` or `closed` (RAL-240).
    pub closed: Option<String>,
}

/// What the wait reads, given so a test can stand in for GitHub.
pub struct Reads<'a> {
    /// The pull request now, for a wait on a pull request; `None` for a commit. Read each poll,
    /// so a move, a merge or a close mid-wait ends it (RAL-240).
    pub head_now: Option<&'a dyn Fn() -> Result<PrNow, String>>,
    /// The checks on the pinned head.
    pub checks: &'a dyn Fn() -> Result<Vec<Check>, String>,
    pub sleep: &'a dyn Fn(Duration),
}

/// Waits on `head` until its checks are green or red, the pull request moves off it, or `timeout`
/// has passed, reading every `every`. A read that fails is tried again until the timeout, and the
/// last such failure is said. Gives how it ended and the JSON to print.
pub fn wait(
    head: &str,
    expected: &[String],
    reads: &Reads,
    timeout: Duration,
    every: Duration,
) -> (Ended, Value) {
    let mut waited = Duration::ZERO;
    let mut last_error: Option<String> = None;
    // A pull request's head that couldn't be read: the checks on the pinned head still count, but
    // a move can't be seen meanwhile, so it's said.
    let mut head_error: Option<String> = None;
    let mut last: Vec<Check> = Vec::new();
    let mut last_standing = Standing::Waiting {
        pending: Vec::new(),
        missing: Vec::new(),
    };
    let ended = loop {
        if let Some(head_now) = reads.head_now {
            match head_now() {
                Ok(PrNow {
                    closed: Some(state),
                    ..
                }) => break Ended::NotOpen(state),
                Ok(now) if now.head != head => break Ended::Moved(now.head),
                Ok(_) => head_error = None,
                Err(error) => head_error = Some(error),
            }
        }
        match (reads.checks)() {
            Ok(checks) => {
                last_error = None;
                last_standing = judge(&checks, expected);
                last = checks;
                match last_standing {
                    Standing::Green => break Ended::Green,
                    Standing::Red(_) => break Ended::Red,
                    Standing::Waiting { .. } => {}
                }
            }
            Err(error) => last_error = Some(error),
        }
        if waited >= timeout {
            break Ended::TimedOut;
        }
        let step = every.min(timeout - waited).max(Duration::from_millis(1));
        (reads.sleep)(step);
        waited += step;
    };
    let mut out = json!({
        "kind": "observed",
        "recorded": false,
        "verdict": ended.word(),
        "head": head,
        "waited_s": waited.as_secs(),
        "checks": last.iter().map(|check| json!({
            "name": check.name, "state": check.state, "url": check.url,
        })).collect::<Vec<_>>(),
    });
    match &ended {
        Ended::Green => {
            out["said"] = json!(format!(
                "every check passed at {head}: {} of them",
                last.len()
            ));
        }
        Ended::Red => {
            let red: Vec<String> = match &last_standing {
                Standing::Red(red) => red
                    .iter()
                    .map(|check| format!("{} {}", check.name, check.state))
                    .collect(),
                _ => Vec::new(),
            };
            out["said"] = json!(format!("not green at {head}: {}", red.join(", ")));
        }
        Ended::NotOpen(state) => {
            out["state"] = json!(state);
            out["said"] = json!(format!(
                "the pull request is {state}: nothing more will run on it"
            ));
        }
        Ended::Moved(now) => {
            out["moved_to"] = json!(now);
            out["said"] = json!(format!(
                "the pull request's head moved from {head} to {now}: a green on the old head says \
                 nothing about the new one, so wait again on it"
            ));
        }
        Ended::TimedOut => {
            let (pending, missing) = match &last_standing {
                Standing::Waiting { pending, missing } => (pending.clone(), missing.clone()),
                _ => (Vec::new(), Vec::new()),
            };
            out["pending"] = json!(pending);
            out["missing"] = json!(missing);
            out["said"] = json!(format!(
                "still not finished at {head} after {} s: pending {}; not yet there {}",
                waited.as_secs(),
                list(&pending),
                list(&missing)
            ));
        }
    }
    if let Some(error) = last_error {
        out["last_read_failed"] = json!(error);
    }
    if let Some(error) = head_error {
        out["head_read_failed"] = json!(error);
    }
    (ended, out)
}

fn list(names: &[String]) -> String {
    if names.is_empty() {
        "none".to_owned()
    } else {
        names.join(", ")
    }
}

#[cfg(test)]
mod tests {

    fn named(name: &str, state: &str) -> Check {
        Check {
            name: name.into(),
            state: state.into(),
            url: Some(format!("https://example.invalid/{name}")),
        }
    }

    #[test]
    fn the_hosted_checks_gate_where_the_base_has_them() {
        let base = vec![
            "check".to_owned(),
            "local/check".to_owned(),
            "local/ci-config".to_owned(),
        ];
        let (waited, local_reported) = gate(base, false);
        assert_eq!(waited, ["check"]);
        assert!(local_reported);
        let pending = named("local/check", "pending");
        assert!(reported_only(&pending, &waited, local_reported));
        assert!(!reported_only(
            &named("check", "pending"),
            &waited,
            local_reported
        ));
        // A local red is reported, not hidden.
        let reds = finished_red(&[pending, named("local/ci-config", "failure")]);
        assert_eq!(reds.len(), 1);
        assert_eq!(reds[0].name, "local/ci-config");
    }

    #[test]
    fn where_local_is_all_there_is_it_gates() {
        // RootyRoopsDAW: private, its workflows only run by hand.
        let base = vec!["local/check".to_owned(), "local/ci-config".to_owned()];
        let (waited, local_reported) = gate(base.clone(), false);
        assert_eq!(waited, base);
        assert!(!local_reported);
        assert!(!reported_only(
            &named("local/check", "pending"),
            &waited,
            local_reported
        ));
    }

    #[test]
    fn check_names_what_gates_local_included() {
        let (waited, local_reported) = gate(vec!["check".into(), "local/check".into()], true);
        assert!(!reported_only(
            &named("local/check", "pending"),
            &waited,
            local_reported
        ));
        assert!(reported_only(
            &named("local/conformance", "pending"),
            &waited,
            local_reported
        ));
    }

    fn check_named(name: &str, state: &str) -> Check {
        Check {
            name: name.into(),
            state: state.into(),
            url: None,
        }
    }

    #[test]
    fn a_base_tip_with_skipped_push_only_jobs_expects_only_what_ran() {
        // Marshal's main: release.yml's jobs run only on a push to main, and are skipped there.
        let tip = vec![
            check_named("build-macos", "skipped"),
            check_named("check", "success"),
            check_named("release", "skipped"),
            check_named("notify-pulse-deploy", "neutral"),
        ];
        let parent = vec![
            check_named("check", "success"),
            check_named("local/check", "success"),
        ];
        assert_eq!(expected_names(&[tip, parent]), ["check", "local/check"]);
    }

    #[test]
    fn a_check_skipped_on_the_tip_but_run_on_its_parent_is_expected() {
        let tip = vec![check_named("conformance", "skipped")];
        let parent = vec![check_named("conformance", "failure")];
        assert_eq!(expected_names(&[tip, parent]), ["conformance"]);
    }

    #[test]
    fn the_wait_says_when_it_gives_up() {
        let start = std::time::UNIX_EPOCH + Duration::from_secs(5 * 3600 + 57 * 60);
        assert_eq!(
            gives_up_at(start, 3_600_000),
            "gives up at 06:57 UTC, in 60 min"
        );
        assert_eq!(Ended::NotOpen("merged".into()).code(), 5);
        assert_eq!(Ended::NotOpen("closed".into()).word(), "not_open");
    }

    use super::*;
    use std::cell::{Cell, RefCell};

    fn run(name: &str, id: u64, status: &str, conclusion: Option<&str>) -> Value {
        json!({"name": name, "id": id, "status": status, "conclusion": conclusion,
               "html_url": format!("https://github.com/x/y/runs/{id}")})
    }

    #[test]
    fn checks_take_the_newest_run_of_a_name_and_every_status() {
        let runs = json!({"check_runs": [
            run("check", 1, "completed", Some("failure")),
            run("check", 2, "completed", Some("success")),
            run("dependency-audit", 3, "in_progress", None),
        ]});
        let status = json!({"statuses": [
            {"context": "local/check", "state": "pending", "target_url": null},
            {"context": "local/ci-config", "state": "error"},
        ]});
        let got = checks(&runs, &status);
        let by = |name: &str| got.iter().find(|c| c.name == name).unwrap().state.clone();
        assert_eq!(got.len(), 4);
        assert_eq!(by("check"), "success", "the re-run is the one that counts");
        assert_eq!(by("dependency-audit"), "pending");
        assert_eq!(by("local/check"), "pending");
        assert_eq!(by("local/ci-config"), "error");
    }

    #[test]
    fn green_needs_every_expected_check_there_and_passed() {
        let c = |name: &str, state: &str| Check {
            name: name.into(),
            state: state.into(),
            url: None,
        };
        let expected = vec!["check".to_owned(), "local/check".to_owned()];
        // GitHub's checks finished, the local status not yet posted: waiting, not green.
        assert_eq!(
            judge(&[c("check", "success")], &expected),
            Standing::Waiting {
                pending: vec![],
                missing: vec!["local/check".into()]
            }
        );
        assert_eq!(
            judge(
                &[c("check", "success"), c("local/check", "pending")],
                &expected
            ),
            Standing::Waiting {
                pending: vec!["local/check".into()],
                missing: vec![]
            }
        );
        assert_eq!(
            judge(
                &[c("check", "success"), c("local/check", "success")],
                &expected
            ),
            Standing::Green
        );
        // A red ends it at once, even with another still running.
        assert!(matches!(
            judge(&[c("check", "failure"), c("local/check", "pending")], &expected),
            Standing::Red(red) if red.len() == 1 && red[0].name == "check"
        ));
        // Skipped and neutral pass; nothing at all isn't green.
        assert_eq!(judge(&[c("lint", "skipped")], &[]), Standing::Green);
        assert!(
            matches!(judge(&[], &[]), Standing::Waiting { missing, .. } if missing == ["any check"])
        );
    }

    // Three stand-in reads, each a closure over the test's own state.
    #[allow(clippy::type_complexity)]
    fn reads_from<'a>(
        steps: &'a RefCell<Vec<Vec<Check>>>,
        heads: &'a RefCell<Vec<String>>,
        slept: &'a Cell<u32>,
    ) -> (
        impl Fn() -> Result<Vec<Check>, String> + 'a,
        impl Fn() -> Result<PrNow, String> + 'a,
        impl Fn(Duration) + 'a,
    ) {
        let checks = move || {
            let mut steps = steps.borrow_mut();
            Ok(if steps.len() > 1 {
                steps.remove(0)
            } else {
                steps[0].clone()
            })
        };
        // A head of "merged" or "closed" stands for the pull request in that state.
        let head = move || {
            let mut heads = heads.borrow_mut();
            let head = if heads.len() > 1 {
                heads.remove(0)
            } else {
                heads[0].clone()
            };
            let closed = matches!(head.as_str(), "merged" | "closed").then(|| head.clone());
            Ok(PrNow { head, closed })
        };
        let sleep = move |_: Duration| slept.set(slept.get() + 1);
        (checks, head, sleep)
    }

    #[test]
    fn a_wait_ends_green_red_moved_or_timed_out() {
        let c = |state: &str| {
            vec![Check {
                name: "check".into(),
                state: state.into(),
                url: None,
            }]
        };
        let expected = vec!["check".to_owned()];
        let every = Duration::from_secs(30);
        let timeout = Duration::from_secs(600);
        let h = "a".repeat(40);

        let steps = RefCell::new(vec![c("pending"), c("pending"), c("success")]);
        let heads = RefCell::new(vec![h.clone()]);
        let slept = Cell::new(0);
        let (checks, head, sleep) = reads_from(&steps, &heads, &slept);
        let reads = Reads {
            head_now: Some(&head),
            checks: &checks,
            sleep: &sleep,
        };
        let (ended, out) = wait(&h, &expected, &reads, timeout, every);
        assert_eq!((ended.code(), slept.get()), (0, 2), "{out}");
        assert_eq!(out["verdict"], "green");

        let steps = RefCell::new(vec![c("pending"), c("failure")]);
        let slept = Cell::new(0);
        let (checks, head, sleep) = reads_from(&steps, &heads, &slept);
        let reads = Reads {
            head_now: Some(&head),
            checks: &checks,
            sleep: &sleep,
        };
        let (ended, out) = wait(&h, &expected, &reads, timeout, every);
        assert_eq!(ended.code(), 1, "{out}");
        assert_eq!(out["said"], format!("not green at {h}: check failure"));

        // The pull request is pushed to while it waits: a green afterwards would be another head's.
        let steps = RefCell::new(vec![c("pending")]);
        let heads = RefCell::new(vec![h.clone(), "b".repeat(40)]);
        let slept = Cell::new(0);
        let (checks, head, sleep) = reads_from(&steps, &heads, &slept);
        let reads = Reads {
            head_now: Some(&head),
            checks: &checks,
            sleep: &sleep,
        };
        let (ended, out) = wait(&h, &expected, &reads, timeout, every);
        assert_eq!(ended, Ended::Moved("b".repeat(40)));
        assert_eq!(ended.code(), 3);
        assert_eq!(out["moved_to"], "b".repeat(40));

        // RAL-240: merged while a check is still pending: it ends at that poll, not at its cap.
        let steps = RefCell::new(vec![c("pending")]);
        let heads = RefCell::new(vec![h.clone(), h.clone(), "merged".to_owned()]);
        let slept = Cell::new(0);
        let (checks, head, sleep) = reads_from(&steps, &heads, &slept);
        let reads = Reads {
            head_now: Some(&head),
            checks: &checks,
            sleep: &sleep,
        };
        let (ended, out) = wait(&h, &expected, &reads, timeout, every);
        assert_eq!((ended.code(), slept.get()), (5, 2), "{out}");
        assert_eq!(out["verdict"], "not_open");
        assert_eq!(out["state"], "merged");

        // Never finishes: it stops at the timeout, never past it, and says what was outstanding.
        let steps = RefCell::new(vec![c("pending")]);
        let heads = RefCell::new(vec![h.clone()]);
        let slept = Cell::new(0);
        let (checks, head, sleep) = reads_from(&steps, &heads, &slept);
        let reads = Reads {
            head_now: Some(&head),
            checks: &checks,
            sleep: &sleep,
        };
        let (ended, out) = wait(&h, &expected, &reads, Duration::from_secs(90), every);
        assert_eq!((ended.code(), slept.get()), (4, 3), "{out}");
        assert_eq!(out["waited_s"], 90);
        assert_eq!(out["pending"], json!(["check"]));
    }

    #[test]
    fn a_failed_read_is_tried_again_and_said_if_it_never_recovers() {
        let h = "a".repeat(40);
        let tries = Cell::new(0);
        let checks = || {
            tries.set(tries.get() + 1);
            if tries.get() < 3 {
                Err("gh: offline".to_owned())
            } else {
                Ok(vec![Check {
                    name: "check".into(),
                    state: "success".into(),
                    url: None,
                }])
            }
        };
        let sleep = |_: Duration| {};
        let reads = Reads {
            head_now: None,
            checks: &checks,
            sleep: &sleep,
        };
        let (ended, out) = wait(
            &h,
            &[],
            &reads,
            Duration::from_secs(600),
            Duration::from_secs(30),
        );
        assert_eq!(ended, Ended::Green, "{out}");
        assert!(out.get("last_read_failed").is_none());

        let never = || Err::<Vec<Check>, _>("gh: offline".to_owned());
        let reads = Reads {
            head_now: None,
            checks: &never,
            sleep: &sleep,
        };
        let (ended, out) = wait(
            &h,
            &[],
            &reads,
            Duration::from_secs(60),
            Duration::from_secs(30),
        );
        assert_eq!(ended, Ended::TimedOut);
        assert_eq!(out["last_read_failed"], "gh: offline");
    }
}
