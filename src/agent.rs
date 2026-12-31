//! The agent a session runs (RAL-290): everything Rally knows about one agent program and not about
//! agents in general. The launcher, the background parts and the setup questions ask here.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::home::{HOME_ENV, Home};
use crate::key;
use crate::own_marshal;
use crate::parts::write_whole;
use crate::settings::allowed_commands;
use crate::terminal;

/// Where another agent's command takes its first message.
pub const START: &str = "{start}";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Agent {
    Claude,
    /// Started by the person's own command, one word each. Rally can open it and nothing more: it
    /// can't send it messages, resume its conversation or tell whether it's signed in.
    Other(Vec<String>),
}

/// What Rally relies on an agent for, each apart from the others (RAL-345). What one can't do is said where the
/// person looks, and never passed over.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Can {
    /// Be sent a message, which it has at its next step at the latest.
    pub receive: bool,
    /// Begin a turn for a message that comes while it's idle.
    pub wake: bool,
    /// Go on with an earlier conversation.
    pub resume: bool,
    /// Tell Rally that its session has begun.
    pub say_begun: bool,
    /// Tell Rally that it has stopped at a question only the person can answer.
    pub say_waiting: bool,
}

impl Can {
    pub const ALL: Self = Self {
        receive: true,
        wake: true,
        resume: true,
        say_begun: true,
        say_waiting: true,
    };
    pub const NONE: Self = Self {
        receive: false,
        wake: false,
        resume: false,
        say_begun: false,
        say_waiting: false,
    };
}

/// Rally's own Marshal, as an agent's session reaches it.
pub struct Marshal<'a> {
    pub shim: &'a str,
    /// Where its hooks go.
    pub hooks: &'a str,
}

/// The files written for one agent's session, which it is started with.
#[derive(Clone, Debug, Default)]
pub struct Files {
    pub mcp_config: Option<PathBuf>,
    pub settings: Option<PathBuf>,
}

/// One start of one agent.
pub struct Start<'a> {
    pub who: &'a str,
    pub files: &'a Files,
    pub role: &'a Path,
    /// A folder it may use besides the one it starts in.
    pub other_folder: Option<&'a Path>,
    pub conversation: &'a str,
    pub resume: bool,
    /// What it's told first.
    pub line: &'a str,
}

impl Agent {
    /// What the person calls it.
    pub fn name(&self) -> &str {
        match self {
            Self::Claude => "Claude Code",
            Self::Other(_) => self.program(),
        }
    }

    /// The command that starts it.
    pub fn program(&self) -> &str {
        match self {
            Self::Claude => "claude",
            Self::Other(command) => command.first().map_or("", String::as_str),
        }
    }

    pub fn install_from(&self) -> Option<&'static str> {
        match self {
            Self::Claude => Some("https://claude.com/claude-code"),
            Self::Other(_) => None,
        }
    }

    pub fn find(&self) -> Result<PathBuf, String> {
        terminal::find(self.program()).ok_or_else(|| {
            let see = self
                .install_from()
                .map(|from| format!(". See {from}"))
                .unwrap_or_default();
            let (name, program) = (self.name(), self.program());
            format!("{name} isn't installed, or `{program}` isn't on the PATH{see}")
        })
    }

    /// The arguments that make it say whether it's signed in: see [`Agent::signed_in`]. `None`: it
    /// can't be asked.
    pub fn sign_in_check(&self) -> Option<&'static [&'static str]> {
        match self {
            Self::Claude => Some(&["auth", "status", "--json"]),
            Self::Other(_) => None,
        }
    }

    pub fn can(&self) -> Can {
        match self {
            Self::Claude => Can::ALL,
            Self::Other(_) => Can::NONE,
        }
    }

    /// The first message for the person to give it by hand, when its command has no place for one.
    pub fn to_paste(&self, role: &Path) -> Option<String> {
        match self {
            Self::Other(command) if !command.iter().any(|word| word.contains(START)) => {
                Some(first_message(role))
            }
            _ => None,
        }
    }

    /// Whether it asks, once for each project, if it may work there. The first session is then
    /// let ask before another is started out of sight.
    pub fn asks_to_trust(&self) -> bool {
        match self {
            Self::Claude => true,
            Self::Other(_) => false,
        }
    }

    /// What `printed`, the answer to [`Agent::sign_in_check`], says. `None`: it can't be told.
    pub fn signed_in(&self, printed: &str) -> Option<bool> {
        match self {
            Self::Claude => serde_json::from_str::<serde_json::Value>(printed)
                .ok()
                .and_then(|status| status["loggedIn"].as_bool()),
            Self::Other(_) => None,
        }
    }

    /// The variable whose key it uses before any other, ours included.
    pub fn key_variable(&self) -> Option<&'static str> {
        match self {
            Self::Claude => Some("ANTHROPIC_API_KEY"),
            Self::Other(_) => None,
        }
    }

    /// The name its key is kept under.
    pub fn key_name(&self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Other(_) => "other",
        }
    }

    /// What it's paid with when the person is signed in.
    pub fn plan(&self) -> &'static str {
        match self {
            Self::Claude => "your Claude plan",
            Self::Other(_) => "its own account",
        }
    }

    /// Whether it has saved a conversation with this id. Without one, resuming would fail.
    pub fn has_conversation(&self, id: &str) -> bool {
        self.conversation(id).is_some()
    }

    /// Whether anything was said in that conversation at or after `at_ms`, in milliseconds since the Unix epoch.
    pub fn spoke_since(&self, id: &str, at_ms: i64) -> bool {
        self.conversation(id)
            .and_then(|file| file.metadata().ok()?.modified().ok())
            .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok())
            .is_some_and(|at| at.as_millis() as i64 >= at_ms)
    }

    fn conversation(&self, id: &str) -> Option<PathBuf> {
        match self {
            Self::Claude => {
                let file = format!("{id}.jsonl");
                std::fs::read_dir(claude_folder()?.join("projects"))
                    .ok()?
                    .flatten()
                    .map(|dir| dir.path().join(&file))
                    .find(|file| file.is_file())
            }
            Self::Other(_) => None,
        }
    }

    /// The words after the program's own name.
    pub fn arguments(&self, start: &Start) -> Vec<OsString> {
        match self {
            Self::Claude => {
                let mut args: Vec<OsString> = Vec::new();
                // First: it takes every word up to the next option.
                if let Some(config) = &start.files.mcp_config {
                    args.extend(["--mcp-config".into(), config.into()]);
                }
                if let Some(settings) = &start.files.settings {
                    args.extend(["--settings".into(), settings.into()]);
                }
                if let Some(folder) = start.other_folder {
                    args.extend(["--add-dir".into(), folder.into()]);
                }
                let which = if start.resume {
                    "--resume"
                } else {
                    "--session-id"
                };
                args.extend(["--name", start.who, which, start.conversation].map(OsString::from));
                args.extend(["--append-system-prompt-file".into(), start.role.into()]);
                args.push(start.line.into());
                args
            }
            // The role is a file, so the first message names it: no other way suits every agent.
            Self::Other(command) => {
                let line = first_message(start.role);
                command
                    .iter()
                    .skip(1)
                    .map(|word| word.replace(START, &line).into())
                    .collect()
            }
        }
    }

    /// Writes, in `dir`, the files that put `who` on our Marshal and, after the person's yes, let it
    /// run its everyday `rally` commands without asking.
    pub fn write_files(
        &self,
        home: &Home,
        rally: &Path,
        dir: &Path,
        who: &str,
        marshal: &Marshal,
        allow_rally_commands: bool,
    ) -> Result<Files, String> {
        match self {
            Self::Claude => {
                // This reads the token and becomes the shim: in this file, or in the session, more could
                // read it. The shim's settings are set for the shim alone, so the agent's git and gh keep
                // the person's.
                let mcp = json!({"mcpServers": {"marshal": {
                    "command": rally,
                    "args": [own_marshal::SHIM_COMMAND, marshal.shim],
                    "env": {HOME_ENV: home.root(), "MARSHAL_BASE_URL": marshal.hooks},
                }}});
                // The same hooks as Marshal's own plugin, run by the shim we brought.
                let command = |what: &str| {
                    format!(
                        "{HOME_ENV}={} MARSHAL_BASE_URL={} {} {} {} claude-hook {what}",
                        quoted(&home.root().display().to_string()),
                        quoted(marshal.hooks),
                        quoted(&rally.display().to_string()),
                        own_marshal::SHIM_COMMAND,
                        quoted(marshal.shim),
                    )
                };
                let hook = |what: &str| json!({"type": "command", "timeout": 10, "command": command(what)});
                let wait = json!({"type": "command", "asyncRewake": true, "timeout": 2_592_000,
                                  "command": command("wait")});
                let mut settings = json!({"hooks": {
                    "SessionStart": [{"hooks": [hook("session-start"), wait]}],
                    "Stop": [{"hooks": [wait]}],
                    "StopFailure": [{"hooks": [hook("stop-failure")]}],
                    "UserPromptSubmit": [{"hooks": [hook("prompt-submit")]}],
                    "PostToolUse": [{"hooks": [hook("post-tool-use")]}],
                    "SessionEnd": [{"hooks": [hook("session-end")]}],
                }});
                for (event, hook) in crate::prompts::hooks(rally, dir, who) {
                    let hooks = &mut settings["hooks"][event];
                    match hooks.as_array_mut() {
                        Some(hooks) => hooks.push(hook),
                        None => *hooks = json!([hook]),
                    }
                }
                // Marshal's plugin, if the person has it, would put this agent on their own Marshal
                // as well.
                let theirs: serde_json::Map<String, serde_json::Value> = claude_marshal_plugins()
                    .into_iter()
                    .map(|plugin| (plugin, json!(false)))
                    .collect();
                if !theirs.is_empty() {
                    settings["enabledPlugins"] = theirs.into();
                }
                settings["permissions"] = json!({"deny": key::denied_rules(home)});
                if allow_rally_commands {
                    settings["permissions"]["allow"] = json!(claude_rules(who));
                }
                // Only when there's a key: Claude Code uses it before the person's own sign-in.
                if key::kept(home, self.key_name()) {
                    settings["apiKeyHelper"] = json!(key::helper(home, rally, self.key_name()));
                }
                let files = Files {
                    mcp_config: Some(dir.join(format!("{who}.mcp.json"))),
                    settings: Some(dir.join(format!("{who}.settings.json"))),
                };
                for (path, value) in [(&files.mcp_config, &mcp), (&files.settings, &settings)] {
                    if let Some(path) = path {
                        write_whole(path, value)?;
                    }
                }
                Ok(files)
            }
            Self::Other(_) => Ok(Files::default()),
        }
    }
}

/// A typed command as its words. Quotes and backslashes keep a word together, as in a shell; nothing
/// else means anything, so a `$`, `|` or `~` is only itself.
pub fn words(typed: &str) -> Result<Vec<String>, String> {
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut quote = None;
    let mut chars = typed.chars();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(open), c) if c == open => quote = None,
            (None, '"' | '\'') => {
                quote = Some(c);
                word.get_or_insert_default();
            }
            (None | Some('"'), '\\') => {
                let next = chars.next().ok_or("it ends with a backslash")?;
                word.get_or_insert_default().push(next);
            }
            (None, c) if c.is_whitespace() => words.extend(word.take()),
            (_, c) => word.get_or_insert_default().push(c),
        }
    }
    if quote.is_some() {
        return Err("a quote in it is never closed".to_owned());
    }
    words.extend(word);
    Ok(words)
}

/// The words as they could be typed, for [`words`] to read back.
pub fn as_typed(words: &[String]) -> String {
    let plain = |c: char| !c.is_whitespace() && !matches!(c, '"' | '\'' | '\\');
    let typed = words.iter().map(|word| {
        if !word.is_empty() && word.chars().all(plain) {
            word.clone()
        } else {
            format!("\"{}\"", word.replace('\\', r"\\").replace('"', "\\\""))
        }
    });
    typed.collect::<Vec<_>>().join(" ")
}

fn first_message(role: &Path) -> String {
    format!("Read {} and do what it says.", role.display())
}

/// Whether a variable ties a program to the agent session it was started from, whichever agent that
/// was. The person's own choices, such as `CLAUDE_CONFIG_DIR` or a sign-in token, don't.
pub fn is_a_session_s(name: &str) -> bool {
    [
        "CLAUDECODE",
        "CLAUDE_PID",
        "CLAUDE_EFFORT",
        "CLAUDE_CODE_ENTRYPOINT",
        "CLAUDE_CODE_EXECPATH",
        "CLAUDE_CODE_SSE_PORT",
        "CLAUDE_CODE_STARTER_READS_FOLDER_SETTINGS",
        "AI_AGENT",
    ]
    .contains(&name)
        || [
            "CLAUDE_CODE_SESSION_",
            "CLAUDE_CODE_CHILD_",
            "CLAUDE_CODE_MESSAGING_",
        ]
        .iter()
        .any(|start| name.starts_with(start))
}

/// [`allowed_commands`] as Claude Code's permission rules. A command with commands of its own is
/// allowed only as it stands, so `rally inbox` doesn't bring `rally inbox done` with it.
pub fn claude_rules(who: &str) -> Vec<String> {
    allowed_commands(who)
        .into_iter()
        .flat_map(|command| {
            let alone = format!("Bash(rally {command})");
            if command == "inbox" {
                vec![alone]
            } else {
                vec![alone, format!("Bash(rally {command} *)")]
            }
        })
        .collect()
}

/// Where Claude Code keeps the person's settings and conversations.
fn claude_folder() -> Option<PathBuf> {
    std::env::var_os("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .or_else(|| Some(PathBuf::from(std::env::var_os("HOME")?).join(".claude")))
}

/// The person's own Marshal plugins, by the names Claude Code gives them.
fn claude_marshal_plugins() -> Vec<String> {
    let settings: Option<serde_json::Value> = claude_folder().and_then(|folder| {
        crate::view::read_json(&folder.join("settings.json"))
            .ok()
            .flatten()
    });
    settings
        .as_ref()
        .and_then(|settings| settings["enabledPlugins"].as_object())
        .map(|plugins| {
            plugins
                .keys()
                .filter(|name| name.starts_with("marshal-shim@"))
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}

/// A path as one word in the shell that runs a hook.
pub(crate) fn quoted(path: &str) -> String {
    format!("'{}'", path.replace('\'', r"'\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_code_is_started_as_it_always_was() {
        let files = Files {
            mcp_config: Some("/a/mcp.json".into()),
            settings: Some("/a/settings.json".into()),
        };
        let mut start = Start {
            who: "watchman",
            files: &files,
            role: Path::new("/r/watchman.md"),
            other_folder: Some(Path::new("/w/watchman")),
            conversation: "an-id",
            resume: false,
            line: "Start.",
        };
        let words = "--mcp-config /a/mcp.json --settings /a/settings.json --add-dir /w/watchman \
                     --name watchman --session-id an-id --append-system-prompt-file \
                     /r/watchman.md Start.";
        assert_eq!(Agent::Claude.arguments(&start).join(" ".as_ref()), words);
        start.resume = true;
        start.other_folder = None;
        let words = "--mcp-config /a/mcp.json --settings /a/settings.json --name watchman \
                     --resume an-id --append-system-prompt-file /r/watchman.md Start.";
        assert_eq!(Agent::Claude.arguments(&start).join(" ".as_ref()), words);
    }

    #[test]
    fn another_agent_gets_its_own_command_and_is_told_where_its_role_is() {
        let command = ["my-agent", "--prompt", "{start}", "--note={start}", "a b"];
        let agent = Agent::Other(command.map(str::to_owned).into());
        let start = Start {
            who: "team-1",
            files: &Files::default(),
            role: Path::new("/r/team 1.md"),
            other_folder: Some(Path::new("/w")),
            conversation: "an-id",
            resume: false,
            line: "Start.",
        };
        let told = "Read /r/team 1.md and do what it says.";
        assert_eq!(agent.program(), "my-agent");
        assert_eq!(
            agent.arguments(&start),
            ["--prompt", told, &format!("--note={told}"), "a b"]
        );
    }

    #[test]
    fn a_typed_command_is_split_and_nothing_in_it_is_run() {
        for (typed, wanted) in [
            (
                "my-agent --prompt {start}",
                &["my-agent", "--prompt", "{start}"][..],
            ),
            (
                r#"  "/opt/my agent/run"  -m 'it is $HOME' "#,
                &["/opt/my agent/run", "-m", "it is $HOME"],
            ),
            (
                r#"a b\ c "d\"e" f"" '' $(x)|y"#,
                &["a", "b c", "d\"e", "f", "", "$(x)|y"],
            ),
            ("  ", &[]),
        ] {
            let got = words(typed).unwrap();
            assert_eq!(got, wanted, "{typed}");
            assert_eq!(words(&as_typed(&got)).unwrap(), wanted, "{typed}");
        }
        for bad in ["a 'b", "a \"b", "a \\"] {
            assert!(words(bad).is_err(), "{bad}");
        }
    }
}
