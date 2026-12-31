//! The agent a session runs (RAL-290): what Rally asks of any agent program. What it knows about one is in that
//! program's own data file (RAL-346, `agent_file.rs`). The launcher, the background parts and the setup questions ask
//! here.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::agent_file::{AgentFile, Filling, KNOWN, NotNeeded, When, fill, names};
use crate::home::Home;
use crate::key;
use crate::parts::write_whole;
use crate::settings::allowed_commands;
use crate::terminal;

/// Where another agent's command takes its first message.
pub const START: &str = "{start}";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Agent {
    /// One that a file describes.
    Known(Arc<AgentFile>),
    /// Started by the person's own command. Rally can open it and nothing more: it can't send it messages, resume its
    /// conversation or tell whether it's signed in.
    Own(Own),
}

/// The person's own command for an agent that no file describes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Own {
    /// One word each.
    pub command: Vec<String>,
    /// The variable it reads its API key from.
    pub key_variable: Option<String>,
    /// The name its key is kept under.
    pub key_name: String,
}

/// The one used until the person chooses.
impl Default for Agent {
    fn default() -> Self {
        Self::Known(KNOWN[0].clone())
    }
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

/// What's written for one agent's session, which it is started with, by the names its data file gives.
#[derive(Clone, Debug, Default)]
pub struct Files {
    pub paths: BTreeMap<String, PathBuf>,
    /// What goes on the command line instead of in a file.
    pub settings: BTreeMap<String, String>,
}

/// One start of one agent.
pub struct Start<'a> {
    pub who: &'a str,
    pub files: &'a Files,
    pub role: &'a Path,
    /// A folder it may use besides the one it starts in.
    pub other_folder: Option<&'a Path>,
    /// Whether the person lets it have the network, when it has [`Agent::limits`].
    pub network: bool,
    /// The folders of git's that it may write to, by the same yes.
    pub git_folders: &'a [PathBuf],
    pub conversation: &'a str,
    pub resume: bool,
    /// What it's told first.
    pub line: &'a str,
}

/// Whether an agent that's signed out can work as it is: with a model on this computer, say.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum WithoutSignIn {
    /// It needs the sign-in, as far as Rally knows.
    #[default]
    No,
    Yes,
    /// It needs no sign-in, but something else, which it says in a sentence.
    Lacks(String),
    CantTell,
}

impl Agent {
    /// The one described by the file called `id`.
    pub fn known(id: &str) -> Option<Self> {
        let file = KNOWN.iter().find(|file| file.id == id)?;
        Some(Self::Known(file.clone()))
    }

    /// Every one that a file describes.
    pub fn all() -> impl Iterator<Item = Self> {
        KNOWN.iter().cloned().map(Self::Known)
    }

    fn file(&self) -> Option<&AgentFile> {
        match self {
            Self::Known(file) => Some(file),
            Self::Own(_) => None,
        }
    }

    /// What the person calls it.
    pub fn name(&self) -> &str {
        self.file().map_or(self.program(), |file| &file.name)
    }

    /// The command that starts it.
    pub fn program(&self) -> &str {
        match self {
            Self::Known(file) => &file.program,
            Self::Own(own) => own.command.first().map_or("", String::as_str),
        }
    }

    pub fn install_from(&self) -> Option<&str> {
        self.file()?.install_from.as_deref()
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
    pub fn sign_in_check(&self) -> Option<&[String]> {
        Some(&self.file()?.sign_in.as_ref()?.check)
    }

    pub fn can(&self) -> Can {
        self.file().map_or(Can::NONE, |file| file.can)
    }

    /// What Rally can't do with it, each to follow "Rally can't:". None for one that does it all.
    pub fn gaps(&self) -> Vec<&'static str> {
        let can = self.can();
        let mut gaps = Vec::new();
        if !can.receive {
            gaps.push(
                "wake it. When the dashboard shows something new, tell the Watchman yourself",
            );
        } else if !can.wake {
            gaps.push("wake it. It reads its messages when it next works, so tell it when something is new");
        }
        if !can.resume {
            gaps.push(
                "continue an earlier conversation. After a stop, each session starts afresh and reads\n\
                 \x20   where things stand",
            );
        }
        if !can.say_waiting {
            gaps.push("see when it waits for your answer. `rally attach` shows each session");
        }
        if !can.say_begun {
            gaps.push("see whether a session has begun, or is still asking you something first");
        }
        if self.sign_in_check().is_none() {
            gaps.push("tell whether it's signed in");
        }
        gaps
    }

    /// The first message for the person to give it by hand, when its command has no place for one.
    pub fn to_paste(&self, role: &Path) -> Option<String> {
        match self {
            Self::Own(own) if !own.command.iter().any(|word| word.contains(START)) => {
                Some(first_message(role))
            }
            _ => None,
        }
    }

    /// Whether it asks, once for each project, if it may work there. The first session is then
    /// let ask before another is started out of sight.
    pub fn asks_to_trust(&self) -> bool {
        self.file().is_some_and(|file| file.trust.is_some())
    }

    /// What to say when it closed before it began: how that question may have closed it, and what to do.
    pub fn may_have_been_refused(&self) -> Option<String> {
        let trust = self.file()?.trust.as_ref()?;
        Some(format!(
            "If {} asked whether you trust this folder, {}.\nType `rally` to be asked again, and {} if you trust it.",
            self.name(),
            trust.to_refuse,
            trust.to_accept
        ))
    }

    /// [`Agent::may_have_been_refused`], for one line of `rally status`.
    pub fn to_begin_again(&self) -> Option<String> {
        let trust = self.file()?.trust.as_ref()?;
        Some(format!(
            "type `rally`, and {} if {} asks and you trust the folder",
            trust.to_accept,
            self.name()
        ))
    }

    /// What `printed`, the answer to [`Agent::sign_in_check`], says, or whether it ended well, `ok`. `None`: it can't be told.
    pub fn signed_in(&self, ok: bool, printed: &str) -> Option<bool> {
        match &self.file()?.sign_in.as_ref()?.field {
            Some(field) => serde_json::from_str::<Value>(printed).ok()?[field].as_bool(),
            None => Some(ok),
        }
    }

    fn not_needed(&self) -> Option<&NotNeeded> {
        self.file()?.sign_in.as_ref()?.not_needed.as_ref()
    }

    /// The arguments that make it say whether it needs a sign-in, once it's signed out: see [`Agent::without_sign_in`].
    pub fn not_needed_check(&self) -> Option<&[String]> {
        Some(&self.not_needed()?.check)
    }

    /// What `printed`, the answer to [`Agent::not_needed_check`], says.
    pub fn without_sign_in(&self, printed: &str) -> WithoutSignIn {
        let read = || {
            let no = self.not_needed()?;
            let said: Value = serde_json::from_str(printed).ok()?;
            let status = said.pointer(&no.status)?.as_str()?;
            let not_needed = said.pointer(&no.field);
            if !not_needed
                .is_some_and(|needed| *needed == json!("false") || *needed == json!(false))
            {
                return Some(WithoutSignIn::No);
            }
            if status == "ok" {
                return Some(WithoutSignIn::Yes);
            }
            let missing = said.pointer(&no.missing)?.as_str()?;
            let missing = missing.split_whitespace().collect::<Vec<_>>().join(" ");
            let missing = missing.trim_end_matches('.');
            (!missing.is_empty()).then(|| WithoutSignIn::Lacks(format!("{missing}.")))
        };
        read().unwrap_or(WithoutSignIn::CantTell)
    }

    /// Whether it keeps its sessions off the network and out of git's folders until the person says otherwise.
    pub fn has_limits(&self) -> bool {
        self.file().is_some_and(|file| file.limits.is_some())
    }

    /// What the Watchman is told of the limits that stay, whatever the person said.
    pub fn limits_for_watchman(&self) -> Option<&str> {
        self.file()?.limits.as_ref()?.watchman.as_deref()
    }

    /// How the person allows both themselves, for `folders`: the file, and the lines to put in it.
    pub fn to_allow(&self, folders: &[PathBuf]) -> Option<(&str, String)> {
        let limits = self.file()?.limits.as_ref()?;
        let quoted = |folder: &PathBuf| format!("  {},", json!(folder.display().to_string()));
        let all: Vec<String> = folders.iter().map(quoted).collect();
        let lines = limits.lines.trim().replace("{folders}", &all.join("\n"));
        Some((&limits.file, lines))
    }

    /// The arguments that make it say whether it would open with `folder` besides the project's: see
    /// [`Agent::takes_folder`]. `None`: it always does.
    pub fn folder_check(&self, folder: &Path) -> Option<Vec<OsString>> {
        let value = |name: &str| (name == "other_folder").then(|| folder.into());
        let check = &self.file()?.other_folder.as_ref()?.check;
        check.iter().map(|word| fill(word, &value)).collect()
    }

    /// Whether `printed`, the answer to [`Agent::folder_check`], says it would.
    pub fn takes_folder(&self, printed: &str) -> bool {
        self.file()
            .and_then(|file| file.other_folder.as_ref())
            .is_none_or(|one| one.taken.iter().any(|says| printed.contains(says)))
    }

    /// The variable whose key it uses before any other, ours included.
    pub fn key_variable(&self) -> Option<&str> {
        Some(&self.file()?.key.as_ref()?.variable)
    }

    /// The name its key is kept under.
    pub fn key_name(&self) -> &str {
        match self {
            Self::Known(file) => &file.id,
            Self::Own(own) => &own.key_name,
        }
    }

    /// Whether Rally can give it an API key: one that a file describes says how, or it isn't asked for.
    pub fn takes_key(&self) -> bool {
        self.file().is_none_or(|file| {
            let mut also = file.file.iter().flat_map(|written| &written.also);
            also.any(|also| also.when == When::KeyKept)
        })
    }

    /// Whether Rally can give it rules for the commands it may run without asking.
    pub fn takes_rules(&self) -> bool {
        self.file().is_some_and(|file| file.commands.is_some())
    }

    /// Whether it chooses its conversation's id itself, and tells Rally once it has begun.
    pub fn names_its_own(&self) -> bool {
        let conversations = self.file().and_then(|file| file.conversations.as_ref());
        conversations.is_some_and(|conversations| conversations.names_its_own)
    }

    /// How setup marks one that Rally doesn't work with yet, and what it says when it's chosen.
    pub fn not_ready(&self) -> Option<(&str, &str)> {
        let file = self.file()?;
        Some((file.not_ready.as_deref()?, file.not_ready_why.as_deref()?))
    }

    /// What the person has to do the first time.
    pub fn first_time(&self) -> Option<&str> {
        self.file()?.first_time.as_deref()
    }

    /// What it's paid with when the person is signed in.
    pub fn plan(&self) -> &str {
        self.file()
            .and_then(|file| file.plan.as_deref())
            .unwrap_or("its own account")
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
        // One that hasn't told us its id has none, and in a file's name that would match every conversation.
        if id.is_empty() {
            return None;
        }
        self.file()?.conversations.as_ref()?.find(id)
    }

    /// The words after the program's own name.
    pub fn arguments(&self, start: &Start) -> Vec<OsString> {
        match self {
            Self::Known(file) => {
                let id = |wanted: bool| wanted.then(|| start.conversation.into());
                let value = |name: &str| -> Option<OsString> {
                    match name {
                        "network" => start.network.then(|| "true".into()),
                        "who" => Some(start.who.into()),
                        "role" => Some(start.role.into()),
                        "read_role" => (!start.resume).then(|| first_message(start.role).into()),
                        "resumed_line" => start.resume.then(|| start.line.into()),
                        "line" => Some(start.line.into()),
                        "other_folder" => start.other_folder.map(Into::into),
                        "new_other_folder" => {
                            start.other_folder.filter(|_| !start.resume).map(Into::into)
                        }
                        "new_id" => id(!start.resume),
                        "resumed_id" => id(start.resume),
                        other => match other.split_once(':')? {
                            ("file", slot) => start.files.paths.get(slot).map(Into::into),
                            (_, slot) => start.files.settings.get(slot).map(Into::into),
                        },
                    }
                };
                let group = |words: &Vec<String>| -> Option<Vec<OsString>> {
                    words.iter().map(|word| fill(word, &value)).collect()
                };
                // Once for each folder, and so not at all without one.
                let for_each = |words: &Vec<String>| -> Vec<OsString> {
                    let one = |folder: &PathBuf| -> Option<Vec<OsString>> {
                        let value = |name: &str| match name {
                            "new_git_folder" => Some(folder.into()),
                            _ => value(name),
                        };
                        words.iter().map(|word| fill(word, &value)).collect()
                    };
                    start
                        .git_folders
                        .iter()
                        .filter(|_| !start.resume)
                        .filter_map(one)
                        .flatten()
                        .collect()
                };
                let given = |words: &Vec<String>| match words
                    .iter()
                    .any(|word| names(word, "new_git_folder"))
                {
                    true => for_each(words),
                    false => group(words).unwrap_or_default(),
                };
                file.arguments.iter().flat_map(given).collect()
            }
            // The role is a file, so the first message names it: no other way suits every agent.
            Self::Own(own) => {
                let line = first_message(start.role);
                own.command
                    .iter()
                    .skip(1)
                    .map(|word| word.replace(START, &line).into())
                    .collect()
            }
        }
    }

    /// [`allowed_commands`] as its own permission rules. A command with commands of its own is
    /// allowed only as it stands, so `rally inbox` doesn't bring `rally inbox done` with it.
    pub fn allowed_rules(&self, who: &str) -> Vec<String> {
        let Some(rules) = self.file().and_then(|file| file.commands.as_ref()) else {
            return Vec::new();
        };
        allowed_commands(who)
            .into_iter()
            .flat_map(|command| {
                let alone = rules.alone.replace("{command}", command);
                if command == "inbox" {
                    vec![alone]
                } else {
                    vec![alone, rules.with_more.replace("{command}", command)]
                }
            })
            .collect()
    }

    /// The names of the person's own Marshal, in their settings of this agent.
    fn own_marshal(&self) -> Vec<String> {
        let names = || {
            let file = self.file()?;
            let theirs = file.own_marshal.as_ref()?;
            let settings = file.conversations.as_ref()?.folder()?.join(&theirs.file);
            let settings: Value = crate::view::read_json(&settings).ok()??;
            let all = settings[&theirs.at].as_object()?;
            let all = all.keys().filter(|name| name.starts_with(&theirs.starts));
            Some(all.cloned().collect())
        };
        names().unwrap_or_default()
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
        let mut files = Files::default();
        let Some(file) = self.file() else {
            return Ok(files);
        };
        let theirs = self.own_marshal();
        let filling = Filling {
            who,
            home: home.root(),
            keys: &key::folder(home),
            rally,
            shim: marshal.shim,
            hooks: marshal.hooks,
            mark: &crate::prompts::file_in(dir, who),
            allowed: self.allowed_rules(who),
            own_marshal_off: theirs
                .iter()
                .map(|name| (name.clone(), json!(false)))
                .collect(),
        };
        let holds = |when: When| match when {
            When::CommandsAllowed => allow_rally_commands,
            When::KeyKept => key::kept(home, self.key_name()),
            When::OwnMarshal => !theirs.is_empty(),
        };
        for written in &file.file {
            let path = dir.join(written.name.replace("{who}", who));
            write_whole(&path, &file.json(written, &filling, &holds))?;
            files.paths.insert(written.slot.clone(), path);
        }
        for setting in &file.setting {
            let line = file.on_the_line(setting, &filling);
            files.settings.insert(setting.slot.clone(), line);
        }
        Ok(files)
    }
}

/// The kind of question `told` is about, when it's one that some agent stops at until the person answers.
pub fn waiting_kind(told: &Value) -> Option<&'static str> {
    KNOWN
        .iter()
        .filter_map(|file| file.waiting.as_ref())
        .find_map(|waiting| {
            let kinds = waiting.kinds.iter();
            kinds
                .map(String::as_str)
                .find(|kind| told[&waiting.field] == **kind)
        })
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

/// Whether a variable ties a program to the agent session it was started from, whichever agent that was.
pub fn is_a_session_s(name: &str) -> bool {
    name == "AI_AGENT" || KNOWN.iter().any(|file| file.ties(name))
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
        let paths = BTreeMap::from([
            ("mcp".into(), "/a/mcp.json".into()),
            ("settings".into(), "/a/settings.json".into()),
        ]);
        let files = Files {
            paths,
            ..Files::default()
        };
        let mut start = Start {
            who: "watchman",
            files: &files,
            role: Path::new("/r/watchman.md"),
            other_folder: Some(Path::new("/w/watchman")),
            network: true,
            git_folders: &[],
            conversation: "an-id",
            resume: false,
            line: "Start.",
        };
        let words = "--mcp-config /a/mcp.json --settings /a/settings.json --add-dir /w/watchman \
                     --name watchman --session-id an-id --append-system-prompt-file \
                     /r/watchman.md Start.";
        assert_eq!(Agent::default().arguments(&start).join(" ".as_ref()), words);
        start.resume = true;
        start.other_folder = None;
        let words = "--mcp-config /a/mcp.json --settings /a/settings.json --name watchman \
                     --resume an-id --append-system-prompt-file /r/watchman.md Start.";
        assert_eq!(Agent::default().arguments(&start).join(" ".as_ref()), words);
    }

    #[test]
    fn another_agent_gets_its_own_command_and_is_told_where_its_role_is() {
        let command = ["my-agent", "--prompt", "{start}", "--note={start}", "a b"];
        let agent = Agent::Own(Own {
            command: command.map(str::to_owned).into(),
            key_variable: None,
            key_name: "other".into(),
        });
        let start = Start {
            who: "team-1",
            files: &Files::default(),
            role: Path::new("/r/team 1.md"),
            other_folder: Some(Path::new("/w")),
            network: true,
            git_folders: &[],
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

    /// RAL-347: whatever an agent lacks, setup has a line for it, and none for one that lacks nothing.
    #[test]
    fn each_capability_that_s_missing_is_said() {
        const REST: &str = "name = \"X\"\nprogram = \"x\"\narguments = []\n[sign_in]\ncheck = []\nfield = \"in\"\n[can]\n";
        let names = ["receive", "wake", "resume", "say_begun", "say_waiting"];
        let gaps = |without: Option<&str>| {
            let can = names.map(|name| format!("{name} = {}\n", Some(name) != without));
            let file = AgentFile::parse("x", &(REST.to_owned() + &can.concat())).unwrap();
            Agent::Known(Arc::new(file)).gaps()
        };
        assert!(gaps(None).is_empty());
        let mut said: Vec<&str> = names.iter().flat_map(|name| gaps(Some(name))).collect();
        assert_eq!(said.len(), names.len(), "{said:?}");
        said.sort();
        said.dedup();
        assert_eq!(said.len(), names.len(), "each has its own: {said:?}");
        let can = serde_json::to_value(Can::ALL).unwrap();
        assert_eq!(
            can.as_object().unwrap().len(),
            names.len(),
            "a new one needs its line"
        );
        assert!(Agent::default().gaps().is_empty());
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
