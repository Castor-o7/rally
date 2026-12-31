//! An agent stopped at a prompt only the person can answer (RAL-330), such as Claude Code's question before it runs
//! a command. Its session may be hidden, so Rally says it on the dashboard, in `rally status` and to the Watchman.
//!
//! Claude Code's `Notification` hook tells of the prompt, about six seconds after the last key, and can't answer it.
//! It leaves a mark. The end of a turn, a new message, and a session's start and end take it away; a tool that
//! finishes doesn't, since another may still be asking. After a Yes nothing says so until then, so a mark counts only
//! while the agent's screen is still: one at work redraws it every second. Looking at a session redraws it too, and
//! the mark counts again once that's over.
//!
//! No hook runs before a session begins, so nothing would tell of a sign-in or the trust question. Rally leaves a mark
//! of its own as it starts an agent, and the session's start takes it away.

use std::io::Read;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::home::Home;

/// The notifications that a person has to act on, as Claude Code names them.
pub const KINDS: [&str; 4] = [
    "permission_prompt",
    "elicitation_dialog",
    "elicitation_url_dialog",
    "agent_needs_input",
];
/// Rally's own kind: started, and its session hasn't begun.
pub const NOT_BEGUN: &str = "not_begun";
/// How long a session may take to begin before that counts.
const BEGIN_MS: i64 = 30_000;
/// How long a screen is unchanged before its agent counts as stopped.
const STILL_MS: i64 = 5_000;

/// What kind of prompt, and when. Never its words or the command it asks about, which can hold a secret.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mark {
    pub kind: String,
    pub at_ms: i64,
}

impl Mark {
    /// Whether an agent started at `started_ms`, whose screen last changed at `active_ms`, is still stopped at it.
    pub fn holds(&self, started_ms: i64, active_ms: i64, now_ms: i64) -> bool {
        let stopped = if self.not_begun() {
            now_ms - self.at_ms >= BEGIN_MS
        } else {
            now_ms - active_ms >= STILL_MS
        };
        self.at_ms >= started_ms && stopped
    }

    pub fn not_begun(&self) -> bool {
        self.kind == NOT_BEGUN
    }
}

fn file(home: &Home, who: &str) -> PathBuf {
    file_in(&home.root().join("parts/agents"), who)
}

fn file_in(dir: &Path, who: &str) -> PathBuf {
    dir.join(format!("{who}.waiting.json"))
}

/// The hooks that keep `who`'s mark in `dir`. Each says nothing, never fails and is never waited for, so that nothing
/// wrong here can disturb the agent.
pub fn hooks(rally: &Path, dir: &Path, who: &str) -> Vec<(&'static str, Value)> {
    let quiet = |command: String| {
        json!({"type": "command", "async": true, "timeout": 10,
               "command": format!("{command} >/dev/null 2>&1 || true")})
    };
    let quoted = |path: &Path| crate::agent::quoted(&path.display().to_string());
    let saw = quiet(format!("{} saw-prompt", quoted(rally)));
    let over = || json!({"hooks": [quiet(format!("rm -f {}", quoted(&file_in(dir, who))))]});
    let mut hooks = vec![(
        "Notification",
        json!({"matcher": KINDS.join("|"), "hooks": [saw]}),
    )];
    for event in [
        "SessionStart",
        "UserPromptSubmit",
        "Stop",
        "StopFailure",
        "SessionEnd",
    ] {
        hooks.push((event, over()));
    }
    hooks
}

/// `rally saw-prompt`, which that hook runs: leaves a mark for the agent it runs in.
pub fn saw(home: &Home, who: &str, told: impl Read, now_ms: i64) -> Result<(), String> {
    let mut text = String::new();
    told.take(1024 * 1024)
        .read_to_string(&mut text)
        .map_err(|why| why.to_string())?;
    let told: Value = serde_json::from_str(&text).map_err(|why| why.to_string())?;
    // Only a word this file knows is kept.
    let Some(kind) = KINDS
        .iter()
        .find(|kind| told["notification_type"] == **kind)
    else {
        return Ok(());
    };
    let mark = Mark {
        kind: (*kind).to_owned(),
        at_ms: now_ms,
    };
    crate::parts::write_whole(&file(home, who), &mark)
}

pub fn read(home: &Home, who: &str) -> Option<Mark> {
    crate::view::read_json(&file(home, who)).ok().flatten()
}

/// Marks `who`, about to be started at `at_ms`, as not begun. It takes the place of any mark left from before.
pub fn starting(home: &Home, who: &str, at_ms: i64) -> Result<(), String> {
    let kind = NOT_BEGUN.to_owned();
    crate::parts::write_whole(&file(home, who), &Mark { kind, at_ms })
}

/// A session that starts has nothing left from the one before.
pub fn forget(home: &Home, who: &str) {
    let _ = std::fs::remove_file(file(home, who));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_session_that_hasnt_begun_counts_after_half_a_minute_whatever_its_screen_does() {
        let mark = Mark {
            kind: NOT_BEGUN.into(),
            at_ms: 100_000,
        };
        assert!(!mark.holds(100_000, 100_000, 129_999), "only starting");
        assert!(mark.holds(100_000, 130_000, 130_000));
        assert!(
            !mark.holds(100_001, 130_000, 130_000),
            "an earlier session's"
        );
    }

    #[test]
    fn a_mark_holds_the_kind_and_the_time_and_no_words() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home::at(dir.path().join("r"));
        std::fs::create_dir_all(home.root().join("parts/agents")).unwrap();
        let told =
            r#"{"notification_type": "permission_prompt", "message": "Bash: curl -H token-1234"}"#;
        saw(&home, "team-2", told.as_bytes(), 7).unwrap();
        let text = std::fs::read_to_string(file(&home, "team-2")).unwrap();
        assert!(!text.contains("curl") && !text.contains("token"), "{text}");
        let kept = read(&home, "team-2").unwrap();
        assert_eq!((kept.kind.as_str(), kept.at_ms), ("permission_prompt", 7));
        forget(&home, "team-2");
        assert_eq!(read(&home, "team-2"), None);
        for other in [r#"{"notification_type": "idle_prompt"}"#, "{}"] {
            saw(&home, "team-2", other.as_bytes(), 8).unwrap();
            assert_eq!(read(&home, "team-2"), None, "{other}");
        }
    }

    #[test]
    fn a_mark_counts_while_the_screen_is_still_and_only_for_its_own_session() {
        let mark = Mark {
            kind: "permission_prompt".into(),
            at_ms: 100_000,
        };
        assert!(mark.holds(50_000, 94_000, 100_000));
        // Working after a Yes, then a look by the person, which redraws the screen.
        assert!(!mark.holds(50_000, 159_000, 160_000));
        assert!(!mark.holds(50_000, 200_000, 204_000));
        assert!(mark.holds(50_000, 200_000, 205_000), "they left it open");
        assert!(
            !mark.holds(100_001, 94_000, 200_000),
            "an earlier session's"
        );
    }
}
