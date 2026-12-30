//! The person's choices, in `settings.json` in Rally's home (RAL-273). The wizard writes them
//! (RAL-275); everything else only reads them.

use serde::{Deserialize, Serialize};

use crate::home::Home;

pub const MAX_TEAMS: u8 = 12;

/// Where the Lamplighter's session is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Lamplighter {
    #[default]
    Window,
    /// Running, with no window opened. `rally attach lamplighter` shows it.
    Background,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub version: u32,
    pub lamplighter: Lamplighter,
    pub teams: u8,
    /// `auto`, `none`, or a terminal app's name: see `terminal.rs`.
    pub terminal: String,
    /// The person's own yes to agents running `rally` commands without asking each time.
    pub allow_rally_commands: bool,
    /// What a newer Rally wrote and this one doesn't know, kept as it was.
    #[serde(flatten)]
    pub other: serde_json::Map<String, serde_json::Value>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            version: 1,
            lamplighter: Lamplighter::default(),
            teams: 4,
            terminal: "auto".to_owned(),
            allow_rally_commands: false,
            other: serde_json::Map::new(),
        }
    }
}

impl Settings {
    /// The saved settings, or `None` when Rally isn't set up yet.
    pub fn load(home: &Home) -> Result<Option<Self>, String> {
        let path = home.settings_file();
        let bad = |why: String| {
            format!(
                "Rally's settings in {} can't be used: {why}. Run `rally setup` to make new ones.",
                path.display()
            )
        };
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(why) if why.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(why) => return Err(bad(why.to_string())),
        };
        let settings: Self = serde_json::from_str(&text).map_err(|why| bad(why.to_string()))?;
        settings.check().map_err(bad)?;
        Ok(Some(settings))
    }

    /// Writes the whole file, then moves it into place, so a reader never sees half of one.
    pub fn save(&self, home: &Home) -> Result<(), String> {
        self.check()?;
        home.sessions()?; // Makes the home itself, private.
        let path = home.settings_file();
        let new = path.with_extension("json.new");
        let text = serde_json::to_string_pretty(self).map_err(|why| why.to_string())? + "\n";
        crate::access::write_private(&new, text.as_bytes()).map_err(|why| why.to_string())?;
        std::fs::rename(&new, &path).map_err(|why| format!("can't save {}: {why}", path.display()))
    }

    fn check(&self) -> Result<(), String> {
        if (1..=MAX_TEAMS).contains(&self.teams) {
            Ok(())
        } else {
            Err(format!("the number of teams must be 1 to {MAX_TEAMS}"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_come_back_as_saved_with_a_newer_rally_s_fields_kept() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home::at(dir.path().join("r"));
        assert_eq!(Settings::load(&home).unwrap(), None);
        Settings::default().save(&home).unwrap();
        assert_eq!(Settings::load(&home).unwrap(), Some(Settings::default()));

        std::fs::write(home.settings_file(), r#"{"teams": 2, "later": [1]}"#).unwrap();
        let read = Settings::load(&home).unwrap().unwrap();
        assert_eq!((read.teams, read.terminal.as_str()), (2, "auto"));
        read.save(&home).unwrap();
        let text = std::fs::read_to_string(home.settings_file()).unwrap();
        assert!(text.contains("\"later\""), "{text}");
    }

    #[test]
    fn unusable_settings_say_what_to_run() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home::at(dir.path());
        for text in ["{", r#"{"teams": 0}"#, r#"{"lamplighter": "attic"}"#] {
            std::fs::write(home.settings_file(), text).unwrap();
            let why = Settings::load(&home).unwrap_err();
            assert!(why.contains("rally setup"), "{why}");
        }
    }
}
