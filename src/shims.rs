//! Rally's way to Muster or Marshal (RAL-120): one ordered list of sources, read from
//! `RALLY_ROSTER_FROM` (comma-separated). By default it's `marshal`, Rally reading Marshal's daemon
//! itself as a Myko client (RAL-199, [`crate::marshal`]); any other entry is a shim command. The viewer
//! reads the roster with it (RAL-116), and so do `rally stalls`, `rally wake` and `rally brief`;
//! `rally wake` and `rally digest` send through it.
//!
//! During the move from Muster's daemon to Marshal's, each session lives on exactly one daemon. So the
//! roster is every command's merged, each row naming its source (RAL-126), and a message is sent through the first
//! command that knows its recipient. A send falls back to the next command only when the shim says
//! nothing was sent because the recipient isn't on its roster or its daemon couldn't be reached, or
//! when the command can't be run at all. Any other failure stops there and is reported, so a shim
//! that delivered and then failed can't lead to a second copy through the other daemon.

use std::path::Path;
use std::process::Command;

use serde_json::Value;

/// The environment variable holding the list, comma-separated.
pub const ENV: &str = "RALLY_ROSTER_FROM";

/// The list by default: Rally reading Marshal's daemon itself (RAL-199). Muster is retired, and
/// upstream `marshal-shim` has no `roster`, so neither shim is asked unless it's listed.
pub const DEFAULT: [&str; 1] = [crate::marshal::SOURCE];

/// The list from `RALLY_ROSTER_FROM`, or [`DEFAULT`] when it's unset or empty.
pub fn from_env() -> Vec<String> {
    parse(std::env::var(ENV).ok().as_deref())
}

/// The list from a `RALLY_ROSTER_FROM` value.
pub fn parse(value: Option<&str>) -> Vec<String> {
    let listed: Vec<String> = value
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|command| !command.is_empty())
        .map(str::to_owned)
        .collect();
    if listed.is_empty() {
        DEFAULT.map(String::from).to_vec()
    } else {
        listed
    }
}

/// Whether `command` can be run here: a path that's a file, or a name found on `PATH`.
pub fn on_path(command: &str) -> bool {
    if command.contains('/') {
        return Path::new(command).is_file();
    }
    std::env::var_os("PATH")
        .is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join(command).is_file()))
}

/// Whether any source in `list` can send from here: Marshal's daemon, which Rally reaches itself
/// ([`crate::marshal::SOURCE`]), or a command on `PATH`.
pub fn available(list: &[String]) -> bool {
    list.iter()
        .any(|command| command == crate::marshal::SOURCE || on_path(command))
}

/// Every source's roster merged, the commands that gave one, and why any others didn't (RAL-126).
#[derive(Clone, Debug)]
pub struct Roster {
    /// `{"sessions": [...]}`, each session carrying the `source` it came from.
    pub value: Value,
    pub sources: Vec<String>,
    pub passed_over: Vec<(String, String)>,
}

/// Reads `<command> roster` with every one of `list`, and merges what they give (RAL-126). While
/// sessions move from Muster's daemon to Marshal's, both have some, so neither alone is the roster.
/// `Err` with why each failed when none gave one.
pub fn roster(list: &[String]) -> Result<Roster, Vec<(String, String)>> {
    let mut passed_over = Vec::new();
    let mut rosters = Vec::new();
    for command in list {
        match read_one(command) {
            Ok(value) => rosters.push((command.clone(), value)),
            Err(reason) => passed_over.push((command.clone(), reason)),
        }
    }
    if rosters.is_empty() {
        return Err(passed_over);
    }
    // A stale row is never a team's live session (RAL-202): left out, and counted.
    let (live, stale): (Vec<Value>, Vec<Value>) = merge(&rosters)
        .into_iter()
        .partition(|row| stale(row).is_none());
    Ok(Roster {
        value: serde_json::json!({"sessions": live, "stale_sessions": stale.len()}),
        sources: rosters.into_iter().map(|(command, _)| command).collect(),
        passed_over,
    })
}

fn read_one(command: &str) -> Result<Value, String> {
    if command == crate::marshal::SOURCE {
        return crate::marshal::roster();
    }
    let out = Command::new(command)
        .arg("roster")
        .output()
        .map_err(|error| format!("couldn't be run ({error})"))?;
    if !out.status.success() {
        return Err(format!(
            "reported a failure: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    match serde_json::from_slice::<Value>(&out.stdout) {
        Ok(value) if value["sessions"].is_array() => Ok(value),
        Ok(_) => Err("printed no roster".to_owned()),
        Err(_) => Err("printed something that isn't JSON".to_owned()),
    }
}

/// `rally roster` (RAL-207): the roster as Rally reads it, for a reader outside Rally (the
/// Yggdrasil cockpit's helper among them). Every source in `list` is read and merged as
/// [`roster`] does, stale rows left out and counted, and the result is shaped as `marshal-roster`
/// prints it, `{read_at, sessions}`, with `stale_sessions`, `read_with` and `passed_over` beside.
/// `rally` itself is never run as a source: listed, it would read itself without end. `Err` says,
/// for each source, why none gave a roster.
pub fn roster_now(list: &[String], now_ms: i64) -> Result<Value, String> {
    let (selves, sources): (Vec<String>, Vec<String>) =
        list.iter().cloned().partition(|command| is_rally(command));
    let mut skipped: Vec<(String, String)> = selves
        .into_iter()
        .map(|command| (command, "is this command, so it isn't run".to_owned()))
        .collect();
    let read = if sources.is_empty() {
        Err(Vec::new())
    } else {
        roster(&sources)
    };
    match read {
        Ok(found) => {
            skipped.extend(found.passed_over);
            Ok(serde_json::json!({
                "read_at": now_ms,
                "sessions": found.value["sessions"],
                "stale_sessions": found.value["stale_sessions"],
                "read_with": found.sources,
                "passed_over": passed(&skipped),
            }))
        }
        Err(failed) => {
            skipped.extend(failed);
            let why: Vec<String> = skipped
                .iter()
                .map(|(command, reason)| format!("{command}: {reason}"))
                .collect();
            Err(if why.is_empty() {
                "no roster: no source to read it from".to_owned()
            } else {
                format!("no roster: {}", why.join("; "))
            })
        }
    }
}

fn is_rally(command: &str) -> bool {
    Path::new(command)
        .file_name()
        .is_some_and(|name| name == "rally")
}

/// Why a roster row is stale rather than a live session (RAL-202), with the label of the fact it
/// rests on, or `None` when it's live as far as the roster says. Stale is a row the daemon holds
/// that nothing live backs: one it records as bound to no connection (a hook registered it, or its
/// shim went), or one whose declared pid is 0. Such rows are hook-only leftovers, not teams. A row
/// whose wait the daemon holds now is never stale: a hook is waiting on it, so it's live.
///
/// RAL-253: nor is one a hook reached in the last 10 minutes
/// ([`crate::marshal::HOOK_ACTIVE_WITHIN_MS`], by its `last_activity_at` or `last_tool_at`): a
/// harness without a shim, or one whose shim hasn't attached yet, is reached at its next hook.
pub fn stale(row: &Value) -> Option<String> {
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64);
    stale_at(row, now_ms)
}

/// [`stale`] as of `now_ms`.
pub fn stale_at(row: &Value, now_ms: i64) -> Option<String> {
    if ["recorded", "observed"]
        .iter()
        .any(|block| row[*block]["waiting"] == Value::Bool(true))
    {
        return None;
    }
    let last_hook_at = ["last_activity_at", "last_tool_at"]
        .iter()
        .filter_map(|field| row["declared"][*field].as_i64())
        .max();
    // A session parked on its usage limit (RAL-258) is waiting on its reset, not a leftover.
    let limited = row["recorded"]["usage_limited"].is_object();
    if crate::marshal::reach(false, false, last_hook_at, limited, now_ms)
        > crate::marshal::Reach::Stale
    {
        return None;
    }
    for (block, label) in [("recorded", "recorded"), ("observed", "observed")] {
        if row[block]["bound_to_connection"] == Value::Bool(false) {
            return Some(format!("bound to no connection [{label}]"));
        }
    }
    if row["declared"]["pid"].as_u64() == Some(0) {
        return Some("its pid is 0 [declared]".to_owned());
    }
    None
}

/// The sessions of every roster, each with the `source` it came from (RAL-126). A session id on
/// more than one keeps the row whose declared `last_activity_at` is latest, the earlier source on a
/// tie, with `also_on` naming the others, so it's shown once and nothing is hidden.
pub fn merge(rosters: &[(String, Value)]) -> Vec<Value> {
    let mut rows: Vec<Value> = Vec::new();
    for (source, roster) in rosters {
        for session in roster["sessions"].as_array().into_iter().flatten() {
            let mut row = session.clone();
            row["source"] = Value::from(source.as_str());
            row["also_on"] = Value::Array(Vec::new());
            let id = session["session_id"].as_str().filter(|id| !id.is_empty());
            let same = id.and_then(|id| rows.iter().position(|r| r["session_id"] == id));
            let Some(at) = same else {
                rows.push(row);
                continue;
            };
            let active = |r: &Value| {
                r["declared"]["last_activity_at"]
                    .as_i64()
                    .unwrap_or(i64::MIN)
            };
            let kept = &mut rows[at];
            if active(&row) > active(kept) {
                let mut also = kept["also_on"].as_array().cloned().unwrap_or_default();
                also.push(kept["source"].clone());
                row["also_on"] = Value::Array(also);
                *kept = row;
            } else if let Some(also) = kept["also_on"].as_array_mut() {
                also.push(Value::from(source.as_str()));
            }
        }
    }
    rows
}

/// The roster as `Option`, for the commands where it's optional, and a note naming the commands it
/// was read with, or why none gave one.
pub fn roster_or_note(list: &[String]) -> (Option<Value>, Value) {
    match roster(list) {
        Ok(found) => {
            let note = serde_json::json!({"read_with": found.sources,
                "passed_over": passed(&found.passed_over),
                // Rows no live shim backs, left out so none is taken for a team (RAL-202).
                "stale_sessions": found.value["stale_sessions"]});
            (Some(found.value), note)
        }
        Err(failed) => (
            None,
            serde_json::json!({"read_with": [], "passed_over": passed(&failed)}),
        ),
    }
}

fn passed(list: &[(String, String)]) -> Value {
    list.iter()
        .map(|(command, reason)| serde_json::json!({"command": command, "reason": reason}))
        .collect()
}

/// Whether a failed `tell`'s message says nothing was sent because the recipient isn't on that
/// daemon's roster or the daemon couldn't be reached: both shims say so in these words.
pub fn try_the_next(stderr: &str) -> bool {
    stderr.contains("nothing was sent") || stderr.contains("no team or session named")
}

/// Sends `message` to `team` through the first of `list` that knows it: `<command> tell <team>
/// <message>`, or Marshal's daemon itself as Rally's own `sender` session (`digest`, `wake`;
/// RAL-199). Returns the source that sent it. Falls back only as the module says.
pub fn tell(list: &[String], sender: &str, team: &str, message: &str) -> Result<String, String> {
    let mut tried = Vec::new();
    for command in list {
        if command == crate::marshal::SOURCE {
            match crate::marshal::send(sender, team, message) {
                crate::marshal::Sent::Delivered { .. } => return Ok(command.clone()),
                crate::marshal::Sent::NotHere(why) => {
                    tried.push(format!("{command}: {why}"));
                    continue;
                }
                // It may have delivered: never send a second copy another way.
                crate::marshal::Sent::Failed(why) => {
                    tried.push(format!("{command}: {why}"));
                    return Err(tried.join("; "));
                }
            }
        }
        match Command::new(command).args(["tell", team, message]).output() {
            Err(error) => tried.push(format!("{command} couldn't be run ({error})")),
            Ok(out) if out.status.success() => return Ok(command.clone()),
            Ok(out) => {
                let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
                if try_the_next(&stderr) {
                    tried.push(format!("{command}: {stderr}"));
                } else {
                    // It may have delivered: never send a second copy through another daemon.
                    tried.push(format!("{command} tell failed: {stderr}"));
                    return Err(tried.join("; "));
                }
            }
        }
    }
    Err(if tried.is_empty() {
        "no shim command is set".to_owned()
    } else {
        tried.join("; ")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_row_no_live_shim_backs_is_stale() {
        let live =
            serde_json::json!({"declared": {"pid": 7}, "recorded": {"bound_to_connection": true}});
        assert_eq!(stale(&live), None);
        let unbound =
            serde_json::json!({"declared": {"pid": 7}, "recorded": {"bound_to_connection": false}});
        assert_eq!(
            stale(&unbound).as_deref(),
            Some("bound to no connection [recorded]")
        );
        let no_pid = serde_json::json!({"declared": {"pid": 0}});
        assert_eq!(stale(&no_pid).as_deref(), Some("its pid is 0 [declared]"));
        // Unbound, or pid 0, but holding a wait the daemon records: a hook is waiting, so it's live.
        let waiting = serde_json::json!({"declared": {"pid": 0}, "recorded": {"bound_to_connection": false, "waiting": true}});
        assert_eq!(stale(&waiting), None);
        // A roster that says neither, as a shim's might, isn't called stale.
        assert_eq!(stale(&serde_json::json!({"nickname": "x"})), None);
    }

    /// RAL-253: an unbound row, pid 0, that a hook reached 9 minutes ago isn't stale; at 11
    /// minutes it is. Either hook stamp counts.
    #[test]
    fn a_row_a_hook_reached_lately_isnt_stale() {
        let now = 100 * 60_000;
        let hooked = |field: &str, ago_min: i64| {
            serde_json::json!({"declared": {"pid": 0, field: now - ago_min * 60_000},
                               "recorded": {"bound_to_connection": false}})
        };
        assert_eq!(stale_at(&hooked("last_activity_at", 9), now), None);
        assert_eq!(stale_at(&hooked("last_tool_at", 9), now), None);
        assert_eq!(
            stale_at(&hooked("last_activity_at", 11), now).as_deref(),
            Some("bound to no connection [recorded]")
        );
    }

    #[test]
    fn the_list_is_marshal_s_daemon_unless_set() {
        assert_eq!(parse(None), ["marshal"]);
        assert_eq!(parse(Some(" , ")), ["marshal"]);
        assert_eq!(parse(Some("muster-shim")), ["muster-shim"]);
        assert_eq!(parse(Some("a, b")), ["a", "b"]);
    }

    #[test]
    fn rosters_merge_and_a_session_on_both_is_shown_once() {
        let row = |id: &str, at: i64| serde_json::json!({"session_id": id, "nickname": id, "declared": {"last_activity_at": at}});
        let marshal = serde_json::json!({"sessions": [row("a", 10), row("both", 50)]});
        let muster = serde_json::json!({"sessions": [row("b", 20), row("both", 40)]});
        let merged = merge(&[
            ("marshal-shim".into(), marshal),
            ("muster-shim".into(), muster),
        ]);
        let ids: Vec<&str> = merged
            .iter()
            .map(|r| r["session_id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["a", "both", "b"]);
        assert_eq!(merged[0]["source"], "marshal-shim");
        assert_eq!(merged[2]["source"], "muster-shim");
        // On both: the more recently active row, naming the other source.
        assert_eq!(merged[1]["source"], "marshal-shim");
        assert_eq!(merged[1]["also_on"], serde_json::json!(["muster-shim"]));
        // The later source wins when it's the more recent.
        let older = serde_json::json!({"sessions": [row("both", 1)]});
        let newer = serde_json::json!({"sessions": [row("both", 2)]});
        let merged = merge(&[
            ("marshal-shim".into(), older),
            ("muster-shim".into(), newer),
        ]);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0]["source"], "muster-shim");
        assert_eq!(merged[0]["also_on"], serde_json::json!(["marshal-shim"]));
        // An empty roster adds nothing.
        let empty = serde_json::json!({"sessions": []});
        let one = serde_json::json!({"sessions": [row("b", 20)]});
        let merged = merge(&[("marshal-shim".into(), empty), ("muster-shim".into(), one)]);
        assert_eq!(merged.len(), 1);
    }

    #[test]
    fn only_nothing_sent_falls_through() {
        assert!(try_the_next(
            "Error: no team or session named `x` on the roster"
        ));
        assert!(try_the_next(
            "Error: couldn't register with the daemon within 10s; nothing was sent"
        ));
        assert!(try_the_next(
            "Error: no active sessions on the roster; nothing was sent"
        ));
        assert!(!try_the_next("Error: 1 of 2 messages weren't sent"));
        assert!(!try_the_next(""));
    }
}
