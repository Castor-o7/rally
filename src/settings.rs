//! The person's choices, in `settings.json` in Rally's home (RAL-273). The wizard writes them
//! (RAL-275); everything else only reads them.

use serde::{Deserialize, Serialize};

use crate::agent::Agent;
use crate::home::Home;

pub const MAX_TEAMS: u8 = 12;

/// The `rally` commands every agent may run without asking, once the person says yes. `inbox done`
/// isn't among them: ticking an item off is the person's. Nor is `unblock`, whose `--direct` records
/// the person's answer.
const EVERY_AGENT: &[&str] = &[
    "amend",
    "assign",
    "block",
    "brief",
    "check",
    "claim",
    "head",
    "inbox",
    "inbox add",
    "merge",
    "new-story",
    "next",
    "release",
    "send-back",
    "show",
    "status",
    "submit",
    "verify",
    "waiting",
];

/// What the agent called `who` may run without asking, once the person says yes. Everything else
/// still asks, such as `stop`, `setup`, `restore` and `pair`.
pub fn allowed_commands(who: &str) -> Vec<&'static str> {
    let own: &[&str] = match who {
        crate::launch::WATCHMAN => &["begin", "close-rally"],
        crate::launch::LAMPLIGHTER => &["restart"],
        _ => &[],
    };
    EVERY_AGENT.iter().chain(own).copied().collect()
}

/// Where an agent's session is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Place {
    #[default]
    Window,
    /// Running, with no window opened. `rally attach` shows it.
    Background,
}

/// Which agent program the sessions run.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AgentChoice {
    #[default]
    Claude,
    /// Not yet: nobody has run Rally with it.
    Codex,
    /// The one [`Settings::agent_command`] starts.
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub version: u32,
    pub agent: AgentChoice,
    /// For [`AgentChoice::Other`]: its command, one word each, with `{start}` where it takes its first
    /// message. Never a key.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub agent_command: Vec<String>,
    /// For [`AgentChoice::Other`]: the variable it reads its API key from. Never the key itself.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_key_variable: Option<String>,
    pub lamplighter: Place,
    pub teams: u8,
    /// `None`: never asked, as with 0.1.0, which opened a window for each (RAL-330).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub teams_in: Option<Place>,
    /// `auto`, `none`, or a terminal app's name: see `terminal.rs`.
    pub terminal: String,
    /// The person's own yes to agents running the commands in [`allowed_commands`] without asking.
    pub allow_rally_commands: bool,
    /// What a newer Rally wrote and this one doesn't know, kept as it was.
    #[serde(flatten)]
    pub other: serde_json::Map<String, serde_json::Value>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            version: 1,
            agent: AgentChoice::default(),
            agent_command: Vec::new(),
            agent_key_variable: None,
            lamplighter: Place::default(),
            teams: 4,
            teams_in: None,
            terminal: "auto".to_owned(),
            allow_rally_commands: false,
            other: serde_json::Map::new(),
        }
    }
}

/// The word setup shows and takes for each.
impl Place {
    pub fn word(self) -> &'static str {
        match self {
            Self::Window => "window",
            Self::Background => "background",
        }
    }

    pub fn typed(word: &str) -> Option<Self> {
        match word {
            "window" | "windows" | "w" => Some(Self::Window),
            "background" | "b" => Some(Self::Background),
            _ => None,
        }
    }
}

impl Settings {
    pub fn agent(&self) -> Result<Agent, String> {
        match self.agent {
            AgentChoice::Claude => Ok(Agent::Claude),
            AgentChoice::Codex => Err("Rally doesn't work with Codex yet. Type `rally setup` to \
                                       choose another agent."
                .to_owned()),
            AgentChoice::Other => Ok(Agent::Other(self.agent_command.clone())),
        }
    }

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
        if !(1..=MAX_TEAMS).contains(&self.teams) {
            return Err(format!("the number of teams must be 1 to {MAX_TEAMS}"));
        }
        let command = self.agent_command.first();
        if self.agent == AgentChoice::Other && command.is_none_or(|program| program.is_empty()) {
            return Err("they don't say which command starts the agent".to_owned());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::claude_rules as allowed_rules;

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
    fn the_agent_is_claude_code_unless_the_person_chose_another() {
        let agent = |text: &str| serde_json::from_str::<Settings>(text).unwrap().agent();
        assert_eq!(agent("{}"), Ok(Agent::Claude));
        assert_eq!(
            agent(r#"{"agent": "other", "agent_command": ["my-agent", "{start}"]}"#),
            Ok(Agent::Other(vec!["my-agent".into(), "{start}".into()]))
        );
        assert!(agent(r#"{"agent": "codex"}"#).is_err());
    }

    #[test]
    fn a_yes_covers_only_each_role_s_own_list() {
        let may = |who: &str, command: &str| allowed_commands(who).contains(&command);
        assert!(may("watchman", "begin") && !may("team-1", "begin"));
        assert!(may("lamplighter", "restart") && !may("watchman", "restart"));
        for who in ["watchman", "lamplighter", "team-1"] {
            assert!(may(who, "submit") && may(who, "inbox add"));
            for asks in [
                "stop",
                "setup",
                "restore",
                "serve",
                "pair",
                "revoke",
                "designate",
                "adopt-head",
                "inbox done",
                "unblock",
            ] {
                assert!(!may(who, asks), "{who} may {asks}");
            }
            let rules = allowed_rules(who);
            assert!(rules.contains(&"Bash(rally inbox)".to_owned()));
            assert!(!rules.contains(&"Bash(rally inbox *)".to_owned()));
            assert!(
                !rules.iter().any(|rule| rule.starts_with("Bash(rally *")),
                "{rules:?}"
            );
        }
    }

    /// Whether a rule in `rules` lets `command` run, as Claude Code reads the two forms used here.
    fn allowed(rules: &[String], command: &str) -> bool {
        rules.iter().any(|rule| {
            let rule = rule
                .strip_prefix("Bash(")
                .unwrap()
                .strip_suffix(')')
                .unwrap();
            match rule.strip_suffix('*') {
                Some(start) => command.starts_with(start),
                None => command == rule,
            }
        })
    }

    #[test]
    fn a_command_line_off_the_list_still_asks() {
        let [watchman, lamplighter, team] =
            ["watchman", "lamplighter", "team-1"].map(allowed_rules);
        for rules in [&watchman, &lamplighter, &team] {
            for command in [
                "rally claim APP-1 --team team-1",
                "rally block --team team-1 --note x",
                "rally inbox",
                "rally inbox add x",
            ] {
                assert!(allowed(rules, command), "{command}");
            }
            for command in [
                "rally",
                "rally stop",
                "rally setup --yes",
                "rally serve",
                "rally pair",
                "rally revoke x",
                "rally restore x",
                "rally designate x",
                "rally adopt-head",
                "rally grant x",
                "rally inbox done 3",
                "rally unblock 3 --direct",
                "rally --db x show",
                "rally show-me",
                "git push",
            ] {
                assert!(!allowed(rules, command), "{command}");
            }
        }
        for (command, who) in [
            ("rally begin --name x", [true, false, false]),
            ("rally close-rally --note x", [true, false, false]),
            ("rally restart viewer", [false, true, false]),
        ] {
            let got = [&watchman, &lamplighter, &team].map(|rules| allowed(rules, command));
            assert_eq!(got, who, "{command}");
        }
    }

    #[test]
    fn unusable_settings_say_what_to_run() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home::at(dir.path());
        for text in [
            "{",
            r#"{"teams": 0}"#,
            r#"{"lamplighter": "attic"}"#,
            r#"{"agent": "other"}"#,
        ] {
            std::fs::write(home.settings_file(), text).unwrap();
            let why = Settings::load(&home).unwrap_err();
            assert!(why.contains("rally setup"), "{why}");
        }
    }
}
