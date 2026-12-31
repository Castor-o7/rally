//! The data file that describes one agent program (RAL-346), such as `agents/claude.toml`: how it's started, the files
//! written for it, and what it can do. What a file says is only read here. `docs/agent-files.md` explains the format.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use serde::Deserialize;
use serde_json::Value;

use crate::agent::Can;

/// The files Rally comes with, in the order setup lists them. The first is the one used until the person chooses.
const OURS: &[(&str, &str)] = &[
    ("claude", include_str!("../agents/claude.toml")),
    ("codex", include_str!("../agents/codex.toml")),
];

pub(crate) static KNOWN: LazyLock<Vec<Arc<AgentFile>>> = LazyLock::new(|| {
    let read = |(id, text): &(&str, &str)| {
        AgentFile::parse(id, text)
            .unwrap_or_else(|why| panic!("Rally's own agents/{id}.toml: {why}"))
    };
    OURS.iter().map(read).map(Arc::new).collect()
});

#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentFile {
    /// Its file's own name, which the settings and its key go by.
    #[serde(skip)]
    pub id: String,
    pub name: String,
    pub program: String,
    /// For one that Rally doesn't work with yet: how setup marks it in its list, and what it says
    /// when it's chosen. Both or neither.
    pub not_ready: Option<String>,
    pub not_ready_why: Option<String>,
    /// What the person has to do the first time, said at setup.
    pub first_time: Option<String>,
    pub install_from: Option<String>,
    pub plan: Option<String>,
    /// The variables that tie a program to a session of this agent. One that ends in `*` is every name starting so.
    #[serde(default)]
    pub session_variables: Vec<String>,
    /// The words after the program's own name, in groups: one with a slot that this start has nothing for is left out.
    pub arguments: Vec<Vec<String>>,
    #[serde(deserialize_with = "known_only")]
    pub can: Can,
    pub trust: Option<Trust>,
    pub sign_in: Option<SignIn>,
    pub other_folder: Option<OtherFolder>,
    pub limits: Option<Limits>,
    pub key: Option<Key>,
    pub conversations: Option<Conversations>,
    pub waiting: Option<Waiting>,
    pub commands: Option<Commands>,
    pub own_marshal: Option<TheirMarshal>,
    /// Slots of this file's own, for what it says more than once.
    #[serde(default)]
    pub words: BTreeMap<String, String>,
    #[serde(default)]
    pub file: Vec<Written>,
    #[serde(default)]
    pub setting: Vec<Setting>,
}

/// What it can do, with a name nobody knows refused. A session's own record keeps one, so that an older Rally can read
/// what a newer one wrote.
fn known_only<'de, D: serde::Deserializer<'de>>(from: D) -> Result<Can, D::Error> {
    use serde::de::Error as _;
    let said = Value::deserialize(from)?;
    let can: Can = serde_json::from_value(said.clone()).map_err(D::Error::custom)?;
    let known = serde_json::to_value(can).map_err(D::Error::custom)?;
    let mut names = said.as_object().into_iter().flat_map(|said| said.keys());
    match names.find(|name| known.get(name.as_str()).is_none()) {
        Some(name) => Err(D::Error::custom(format!(
            "{name:?} is nothing Rally asks of an agent"
        ))),
        None => Ok(can),
    }
}

/// It asks, once for each project, if it may work there.
#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Trust {
    /// How the person says no without meaning to, after its name and "asked whether you trust this folder,".
    pub to_refuse: String,
    /// What they do to say yes, after "type `rally`, and".
    pub to_accept: String,
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignIn {
    /// The arguments that make it say whether it's signed in.
    pub check: Vec<String>,
    /// The field that says so, when it prints JSON. Without one, it exits with 0 when it is.
    pub field: Option<String>,
    pub not_needed: Option<NotNeeded>,
}

/// How one that's signed out says whether what it's set up to use needs a sign-in at all. The last three are JSON pointers
/// into what it prints.
#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NotNeeded {
    /// The arguments that make it say so, in JSON.
    pub check: Vec<String>,
    /// `false`, or that word, when no sign-in is needed.
    pub field: String,
    /// `ok` when nothing else is missing.
    pub status: String,
    /// What to do about it otherwise, as a sentence for the person.
    pub missing: String,
}

/// How it says whether it would open with `{other_folder}`, for one that closes instead when it wouldn't.
#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OtherFolder {
    /// The arguments that make it say so, run in the project's folder.
    pub check: Vec<String>,
    /// It would, if what it prints has one of these in it.
    pub taken: Vec<String>,
}

/// It keeps its sessions off the network and out of git's folders, both of which a session of Rally's needs. Setup asks
/// whether Rally may give them, by `{network}` and `{new_git_folder}` in [`AgentFile::arguments`].
#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Limits {
    /// Its settings file, where the person can allow both themselves.
    pub file: String,
    /// What they'd put there. `{folders}` is the folders, one to a line, each quoted and with a comma after it.
    pub lines: String,
    /// What the Watchman's role says of what it's still refused after a yes, such as `rally begin`.
    pub watchman: Option<String>,
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Key {
    /// The variable whose key it uses before any other.
    pub variable: String,
}

/// Where it saves its conversations.
#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Conversations {
    /// Its folder of the person's settings and conversations. `~/` is their home.
    pub folder: String,
    /// The variable that names another.
    pub folder_variable: Option<String>,
    /// The file of the one called `{id}`, in that folder. A `*` is any part of one name.
    pub saved: String,
    /// It chooses the id, and a hook of its own tells `rally saw-session`. Otherwise Rally chooses.
    #[serde(default)]
    pub names_its_own: bool,
}

/// What it tells `rally saw-prompt` when it stops at a question only the person can answer.
#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Waiting {
    pub field: String,
    /// What the field says then. Anything else isn't such a question.
    pub kinds: Vec<String>,
}

/// Its rules for a `{command}` of `rally` it may run without asking.
#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Commands {
    pub alone: String,
    pub with_more: String,
}

/// How to find Marshal in the person's own settings of it: a JSON object at `at` with the names in it.
#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TheirMarshal {
    pub file: String,
    pub at: String,
    pub starts: String,
}

/// A file written for each session.
#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Written {
    /// `{file:<slot>}` is its path.
    pub slot: String,
    pub name: String,
    pub json: Json,
    #[serde(default)]
    pub also: Vec<Also>,
}

/// A setting given on the command line, as `<key>=<value>` with the value in TOML. Others can read a command line.
#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Setting {
    /// `{setting:<slot>}` is the whole of it.
    pub slot: String,
    pub key: String,
    pub json: Json,
}

/// What a file has besides, at times. Objects are put together, and anything else takes the place of what's there.
#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Also {
    pub when: When,
    pub json: Json,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum When {
    /// The person lets agents run the everyday `rally` commands without asking.
    CommandsAllowed,
    /// Rally keeps a key for it.
    KeyKept,
    /// The person has Marshal in their own settings.
    OwnMarshal,
}

/// JSON, given as text.
#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub struct Json(pub Value);

impl TryFrom<String> for Json {
    type Error = String;
    fn try_from(text: String) -> Result<Self, String> {
        serde_json::from_str(&text)
            .map(Self)
            .map_err(|why| format!("its JSON can't be read: {why}"))
    }
}

/// What the words of [`AgentFile::arguments`] can name, besides the files.
const IN_ARGUMENTS: &[&str] = &[
    "who",
    "role",
    "read_role",
    "resumed_line",
    "line",
    "other_folder",
    "network",
    "new_other_folder",
    "new_git_folder",
    "new_id",
    "resumed_id",
];
/// What the files can name. A name after `sh:` is one word for a shell.
const IN_FILES: &[&str] = &[
    "who",
    "home",
    "keys",
    "rally",
    "shim",
    "hooks",
    "mark",
    "waiting_kinds",
];
/// What a whole text in a file can be: a list or an object in its place.
const WHOLE: &[&str] = &["allowed", "own_marshal_off"];

impl AgentFile {
    /// Reads the file called `<id>.toml`, and refuses one that names something Rally doesn't have.
    pub fn parse(id: &str, text: &str) -> Result<Self, String> {
        let mut file: Self = toml::from_str(text).map_err(|why| why.to_string())?;
        id.clone_into(&mut file.id);
        file.check()?;
        Ok(file)
    }

    fn check(&self) -> Result<(), String> {
        let only = |text: &str, known: &dyn Fn(&str) -> bool| {
            let mut unknown = slots(text).filter(|name| !known(name));
            match unknown.next() {
                Some(name) => Err(format!(
                    "{{{name}}} in {text:?} is nothing Rally can fill in"
                )),
                None => Ok(()),
            }
        };
        let plain = |name: &str| IN_FILES.contains(&name.strip_prefix("sh:").unwrap_or(name));
        let argument = |name: &str| {
            IN_ARGUMENTS.contains(&name)
                || name
                    .strip_prefix("file:")
                    .is_some_and(|slot| self.file.iter().any(|file| file.slot == slot))
                || name
                    .strip_prefix("setting:")
                    .is_some_and(|slot| self.setting.iter().any(|one| one.slot == slot))
        };
        if self.not_ready.is_some() != self.not_ready_why.is_some() {
            return Err("not_ready and not_ready_why go together".to_owned());
        }
        for word in self.arguments.iter().flatten() {
            only(word, &argument)?;
        }
        let mut given = self.arguments.iter().flatten().flat_map(|word| slots(word));
        if given.any(|name| ["network", "new_git_folder"].contains(&name)) != self.limits.is_some()
        {
            return Err(
                "{network} and {new_git_folder} go with [limits], which has the person asked"
                    .to_owned(),
            );
        }
        if let Some(limits) = &self.limits {
            only(&limits.lines, &|name| name == "folders")?;
        }
        for word in self.other_folder.iter().flat_map(|one| &one.check) {
            only(word, &|name| name == "other_folder")?;
        }
        for (name, words) in &self.words {
            if slots(&format!("{{{name}}}")).next().is_none() || plain(name) {
                return Err(format!("{name:?} can't be the name of its own words"));
            }
            only(words, &plain)?;
        }
        for file in &self.file {
            only(&file.name, &|name| name == "who")?;
        }
        let files = self.file.iter().flat_map(|file| {
            std::iter::once(&file.json).chain(file.also.iter().map(|also| &also.json))
        });
        for Json(json) in files.chain(self.setting.iter().map(|one| &one.json)) {
            each_text(json, &mut |text| {
                if whole(text).is_some_and(|name| WHOLE.contains(&name)) {
                    return Ok(());
                }
                only(text, &|name| plain(name) || self.words.contains_key(name))
            })?;
        }
        let not_needed = self
            .sign_in
            .as_ref()
            .and_then(|one| one.not_needed.as_ref());
        if let Some(no) = not_needed {
            for at in [&no.field, &no.status, &no.missing] {
                if !at.starts_with('/') {
                    return Err(format!(
                        "{at:?} doesn't start with /, so it finds nothing in JSON"
                    ));
                }
            }
        }
        if let Some(commands) = &self.commands {
            for rule in [&commands.alone, &commands.with_more] {
                only(rule, &|name| name == "command")?;
            }
        }
        if let Some(conversations) = &self.conversations {
            only(&conversations.saved, &|name| name == "id")?;
        }
        Ok(())
    }

    /// Whether `name` is one of [`AgentFile::session_variables`].
    pub fn ties(&self, name: &str) -> bool {
        self.session_variables
            .iter()
            .any(|tied| match tied.strip_suffix('*') {
                Some(start) => name.starts_with(start),
                None => name == tied,
            })
    }
}

impl Conversations {
    pub fn folder(&self) -> Option<PathBuf> {
        let named = self.folder_variable.as_ref().and_then(std::env::var_os);
        match (named, self.folder.strip_prefix("~/")) {
            (Some(named), _) => Some(named.into()),
            (None, Some(in_home)) => Some(PathBuf::from(std::env::var_os("HOME")?).join(in_home)),
            (None, None) => Some(self.folder.clone().into()),
        }
    }

    /// The file of the conversation called `id`, if it's saved.
    pub fn find(&self, id: &str) -> Option<PathBuf> {
        let parts: Vec<String> = self
            .saved
            .split('/')
            .map(|part| part.replace("{id}", id))
            .collect();
        find(self.folder()?, &parts)
    }
}

fn find(at: PathBuf, parts: &[String]) -> Option<PathBuf> {
    let Some((part, rest)) = parts.split_first() else {
        return at.is_file().then_some(at);
    };
    if !part.contains('*') {
        return find(at.join(part), rest);
    }
    std::fs::read_dir(at)
        .ok()?
        .flatten()
        .filter(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|name| like(name, part))
        })
        .find_map(|entry| find(entry.path(), rest))
}

/// Whether `name` is `pattern`, where a `*` is anything.
fn like(name: &str, pattern: &str) -> bool {
    match pattern.split_once('*') {
        None => name == pattern,
        Some((start, rest)) => name.strip_prefix(start).is_some_and(|name| {
            let mut ends = name.char_indices().map(|(at, _)| at).chain([name.len()]);
            ends.any(|at| like(&name[at..], rest))
        }),
    }
}

/// The name in `text`'s first slot, with what's before and after it. Braces around anything but a name are only braces.
fn next_slot(text: &str) -> Option<(&str, &str, &str)> {
    let mut from = 0;
    while let Some(open) = text[from..].find('{').map(|at| from + at) {
        let name = &text[open + 1..];
        let end = name
            .find(|c: char| !(c.is_ascii_lowercase() || c == '_' || c == ':'))
            .unwrap_or(name.len());
        if end > 0 && name[end..].starts_with('}') {
            return Some((&text[..open], &name[..end], &name[end + 1..]));
        }
        from = open + 1;
    }
    None
}

/// Whether `text` has a slot called `name`.
pub fn names(text: &str, name: &str) -> bool {
    slots(text).any(|slot| slot == name)
}

fn slots(text: &str) -> impl Iterator<Item = &str> {
    let mut left = text;
    std::iter::from_fn(move || {
        let (_, name, after) = next_slot(left)?;
        left = after;
        Some(name)
    })
}

/// The name, when `text` is one slot and nothing else.
fn whole(text: &str) -> Option<&str> {
    next_slot(text)
        .and_then(|(before, name, after)| (before.is_empty() && after.is_empty()).then_some(name))
}

/// `text` with each slot filled in, and what's filled in left as it is. `None`: there's nothing for one of them.
pub fn fill(text: &str, value: &dyn Fn(&str) -> Option<OsString>) -> Option<OsString> {
    let mut out = OsString::new();
    let mut left = text;
    while let Some((before, name, after)) = next_slot(left) {
        out.push(before);
        out.push(value(name)?);
        left = after;
    }
    out.push(left);
    Some(out)
}

fn each_text(json: &Value, look: &mut dyn FnMut(&str) -> Result<(), String>) -> Result<(), String> {
    match json {
        Value::String(text) => look(text),
        Value::Array(all) => all.iter().try_for_each(|one| each_text(one, look)),
        Value::Object(all) => all.values().try_for_each(|one| each_text(one, look)),
        _ => Ok(()),
    }
}

/// What the files are filled in with.
pub struct Filling<'a> {
    pub who: &'a str,
    pub home: &'a Path,
    pub keys: &'a Path,
    pub rally: &'a Path,
    pub shim: &'a str,
    pub hooks: &'a str,
    /// The file that says this agent is stopped at a prompt.
    pub mark: &'a Path,
    pub allowed: Vec<String>,
    pub own_marshal_off: Value,
}

impl AgentFile {
    /// The value of `written`, with what it has besides `when` that `holds`.
    pub fn json(
        &self,
        written: &Written,
        filling: &Filling,
        holds: &dyn Fn(When) -> bool,
    ) -> Value {
        let mut out = self.filled(&written.json.0, filling);
        for also in written.also.iter().filter(|also| holds(also.when)) {
            merge(&mut out, self.filled(&also.json.0, filling));
        }
        out
    }

    /// `setting` as it goes on the command line.
    pub fn on_the_line(&self, setting: &Setting, filling: &Filling) -> String {
        let value = self.filled(&setting.json.0, filling);
        format!("{}={}", setting.key, toml_of(&value))
    }

    fn filled(&self, json: &Value, filling: &Filling) -> Value {
        match json {
            Value::String(text) => match whole(text) {
                Some("allowed") => filling.allowed.clone().into(),
                Some("own_marshal_off") => filling.own_marshal_off.clone(),
                _ => {
                    let value = |name: &str| self.value(name, filling);
                    // `check` let only what's here through.
                    let text = fill(text, &value).unwrap_or_default();
                    text.to_string_lossy().into()
                }
            },
            Value::Array(all) => all.iter().map(|one| self.filled(one, filling)).collect(),
            Value::Object(all) => all
                .iter()
                .map(|(name, one)| (name.clone(), self.filled(one, filling)))
                .collect(),
            other => other.clone(),
        }
    }

    fn value(&self, name: &str, filling: &Filling) -> Option<OsString> {
        if let Some(name) = name.strip_prefix("sh:") {
            let plain = self.value(name, filling)?;
            return Some(crate::agent::quoted(&plain.to_string_lossy()).into());
        }
        let text: &OsStr = match name {
            "who" => filling.who.as_ref(),
            "home" => filling.home.as_ref(),
            "keys" => filling.keys.as_ref(),
            "rally" => filling.rally.as_ref(),
            "shim" => filling.shim.as_ref(),
            "hooks" => filling.hooks.as_ref(),
            "mark" => filling.mark.as_ref(),
            "waiting_kinds" => {
                let kinds = self.waiting.as_ref().map(|waiting| waiting.kinds.join("|"));
                return kinds.map(OsString::from);
            }
            own => return fill(self.words.get(own)?, &|name| self.value(name, filling)),
        };
        Some(text.to_owned())
    }
}

/// `json` as TOML on one line. A JSON string is one in TOML too.
fn toml_of(json: &Value) -> String {
    match json {
        Value::Array(all) => {
            let all: Vec<String> = all.iter().map(toml_of).collect();
            format!("[{}]", all.join(", "))
        }
        Value::Object(all) => {
            let one = |(name, value): (&String, &Value)| {
                format!("{} = {}", Value::from(name.as_str()), toml_of(value))
            };
            let all: Vec<String> = all.iter().map(one).collect();
            format!("{{{}}}", all.join(", "))
        }
        plain => plain.to_string(),
    }
}

fn merge(into: &mut Value, more: Value) {
    match (into, more) {
        (Value::Object(into), Value::Object(more)) => {
            for (name, value) in more {
                merge(into.entry(name).or_insert(Value::Null), value);
            }
        }
        (into, more) => *into = more,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const LEAST: &str = "name = \"X\"\nprogram = \"x\"\narguments = [[\"{line}\"]]\n[can]\n";

    #[test]
    fn a_file_that_names_what_rally_doesn_t_have_is_refused() {
        assert!(AgentFile::parse("x", LEAST).is_ok());
        for (more, why) in [
            ("sing = true", "sing"),
            ("[song]", "song"),
            ("[[file]]\nslot = \"a\"\nname = \"a\"\njson = '{'", "JSON"),
            (
                "[[file]]\nslot = \"a\"\nname = \"a\"\njson = '[\"{token}\"]'",
                "{token}",
            ),
            ("[words]\nhome = \"x\"", "home"),
            ("[words]\na = \"{b}\"\nb = \"{a}\"", "{b}"),
            (
                "[commands]\nalone = \"{comand}\"\nwith_more = \"\"",
                "{comand}",
            ),
        ] {
            let got = AgentFile::parse("x", &format!("{LEAST}{more}\n")).unwrap_err();
            assert!(got.contains(why), "{more}: {got}");
        }
        let half = format!("not_ready = \"not yet\"\n{LEAST}");
        let got = AgentFile::parse("x", &half).unwrap_err();
        assert!(got.contains("go together"), "{got}");
        let bad = LEAST.replace("{line}", "{file:mcp}");
        assert!(
            AgentFile::parse("x", &bad)
                .unwrap_err()
                .contains("{file:mcp}")
        );
    }

    #[test]
    fn a_slot_is_filled_once_and_other_braces_are_left() {
        let value = |name: &str| (name == "a").then(|| "{a} b".into());
        for (text, wanted) in [
            ("x{a}y{a}", Some("x{a} by{a} b")),
            ("{} {A} { a} {{a}} {", Some("{} {A} { a} {{a} b} {")),
            ("{b}", None),
        ] {
            assert_eq!(fill(text, &value), wanted.map(OsString::from), "{text}");
        }
    }

    #[test]
    fn a_saved_conversation_is_found_by_part_of_its_name() {
        let dir = tempfile::tempdir().unwrap();
        let day = dir.path().join("sessions/2026/12/31");
        std::fs::create_dir_all(&day).unwrap();
        std::fs::write(day.join("rollout-10-an-id.jsonl"), "").unwrap();
        let saved = Conversations {
            folder: dir.path().display().to_string(),
            folder_variable: None,
            names_its_own: false,
            saved: "sessions/*/*/*/rollout-*-{id}.jsonl".into(),
        };
        assert_eq!(
            saved.find("an-id"),
            Some(day.join("rollout-10-an-id.jsonl"))
        );
        assert_eq!(saved.find("n-id.jsonl"), None);
        assert_eq!(saved.find("other"), None);
        assert!(like("a-b-c", "*-*") && like("", "*") && !like("ab", "a*c"));
    }

    #[test]
    fn a_setting_is_the_same_in_toml() {
        let json = json!({"a b": [{"c": "it's \"\\ \n\u{1}é", "d": 1, "e": true}], "f": {}});
        let line = format!("k={}", toml_of(&json));
        assert!(!line.contains('\n'));
        let back: Value = toml::from_str(&line).unwrap();
        assert_eq!(back, json!({ "k": json }));
    }

    #[test]
    fn what_s_added_leaves_the_rest() {
        let mut into = json!({"a": {"b": 1, "c": [1]}, "d": 1});
        merge(&mut into, json!({"a": {"c": [2], "e": 3}}));
        assert_eq!(into, json!({"a": {"b": 1, "c": [2], "e": 3}, "d": 1}));
    }
}
