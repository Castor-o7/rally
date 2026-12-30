//! When the Lamplighter last ran `rally status`, and what it showed (RAL-281).
//!
//! Rally writes this itself, so it's observed: that the check ran, not that anyone read it well.

use serde_json::{Value, json};

use crate::home::Home;

/// The Lamplighter looks about every 15 minutes, so past this its check is late.
pub const LATE_AFTER_MS: i64 = 20 * 60 * 1000;

fn file(home: &Home) -> std::path::PathBuf {
    home.root().join("last-check.json")
}

/// Keeps `status`, which is what `launch::status` gave, as the check made at `at_ms`. The whole file
/// is moved into place, so a reader never sees half of one.
pub fn note(home: &Home, status: &Value, at_ms: i64) -> Result<(), String> {
    let parts: Vec<Value> = status["parts"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|part| json!({"name": part["name"], "ok": part["ok"]}))
        .collect();
    home.sessions()?; // Makes the home itself, private.
    let path = file(home);
    let new = path.with_extension("json.new");
    let text = json!({"at_ms": at_ms, "parts": parts}).to_string() + "\n";
    crate::access::write_private(&new, text.as_bytes()).map_err(|why| why.to_string())?;
    std::fs::rename(&new, &path).map_err(|why| format!("can't save {}: {why}", path.display()))
}

/// The last check, or `None` when there's no file or it can't be read: then it isn't known.
pub fn read(home: &Home) -> Option<Value> {
    let value: Value = serde_json::from_slice(&std::fs::read(file(home)).ok()?).ok()?;
    value["at_ms"].as_i64()?;
    value["parts"].as_array()?;
    Some(value)
}

/// The last check for a person, after `rally status`'s own lines.
pub fn words(last: Option<&Value>, now_ms: i64) -> String {
    let Some(at_ms) = last.and_then(|last| last["at_ms"].as_i64()) else {
        return "The Lamplighter hasn't looked yet.\n".to_owned();
    };
    match (now_ms - at_ms).max(0) / 60_000 {
        0 => "The Lamplighter last looked less than a minute ago.\n".to_owned(),
        1 => "The Lamplighter last looked 1 minute ago.\n".to_owned(),
        minutes @ 2..=119 => format!("The Lamplighter last looked {minutes} minutes ago.\n"),
        minutes => format!("The Lamplighter last looked {} hours ago.\n", minutes / 60),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_check_is_kept_and_an_unreadable_one_isn_t_known() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home::at(dir.path().join("r"));
        assert_eq!(read(&home), None);
        assert!(words(None, 0).contains("hasn't looked"));
        let status = json!({"parts": [{"name": "viewer", "ok": false, "detail": "secret path"}]});
        note(&home, &status, 60_000).unwrap();
        let last = read(&home).unwrap();
        assert_eq!(
            last,
            json!({"at_ms": 60_000, "parts": [{"name": "viewer", "ok": false}]})
        );
        assert!(words(Some(&last), 60_000 * 5).contains("4 minutes ago"));
        for text in [
            "",
            "{",
            "{}",
            r#"{"at_ms": 1}"#,
            r#"{"at_ms": "x", "parts": []}"#,
        ] {
            std::fs::write(file(&home), text).unwrap();
            assert_eq!(read(&home), None, "{text:?}");
        }
    }
}
