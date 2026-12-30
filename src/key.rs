//! The API key of the person's agent (RAL-291): one file in Rally's home that only its owner can
//! read. It's in no setting, variable, log or record, and no part of Rally is given it: the agent
//! itself runs [`READ_COMMAND`] when it needs it.
//!
//! This isn't a wall between the agent and the key. An agent runs as the person, so it can read what
//! they can; the rules here only stop it doing so by the way.

use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::PathBuf;

use crate::home::{HOME_ENV, Home};

/// The hidden command that prints the key, for Claude Code's `apiKeyHelper`.
pub const READ_COMMAND: &str = "read-key";

/// The longest key taken. The ones we know of are under 200 characters.
const MAX_CHARS: usize = 4096;

/// A key. It has no `Debug` or `Display`, so it can't reach a log or an error by accident.
#[derive(Clone, PartialEq, Eq)]
pub struct Key(String);

impl Key {
    /// What was typed or pasted. The error never repeats it.
    pub fn new(typed: &str) -> Result<Self, &'static str> {
        let typed = typed.trim();
        if typed.is_empty() {
            return Err("that was empty");
        }
        if typed.len() > MAX_CHARS {
            return Err("that's too long to be a key");
        }
        if !typed.chars().all(|c| c.is_ascii_graphic()) {
            return Err("a key is one word, with no spaces or special characters in it");
        }
        Ok(Self(typed.to_owned()))
    }

    /// The key itself, for the agent and nothing else.
    pub fn reveal(&self) -> &str {
        &self.0
    }
}

fn folder(home: &Home) -> PathBuf {
    home.root().join("keys")
}

fn file(home: &Home, agent: &str) -> Result<PathBuf, String> {
    let plain = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-';
    if agent.is_empty() || !agent.chars().all(plain) {
        // Not repeated: a key may have been typed in its place.
        return Err("that isn't the name of an agent: use a-z, 0-9 and -".to_owned());
    }
    Ok(folder(home).join(agent))
}

/// Keeps `key` for `agent`, in place of any there.
pub fn save(home: &Home, agent: &str, key: &Key) -> Result<(), String> {
    let path = file(home, agent)?;
    let cant = |why: std::io::Error| format!("can't keep the key in {}: {why}", path.display());
    let dir = folder(home);
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)
        .and_then(|()| std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)))
        .map_err(cant)?;
    // Whole or not at all, and never readable by others, even for a moment.
    let new = dir.join(format!(".{agent}.new"));
    match std::fs::remove_file(&new) {
        Err(why) if why.kind() != std::io::ErrorKind::NotFound => return Err(cant(why)),
        _ => {}
    }
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&new)
        .and_then(|mut out| {
            out.write_all(key.reveal().as_bytes())?;
            out.sync_all()
        })
        .and_then(|()| std::fs::rename(&new, &path))
        .map_err(cant)
}

/// The key kept for `agent`. One that others could read is refused, so that the person hears of it.
pub fn read(home: &Home, agent: &str) -> Result<Option<Key>, String> {
    let path = file(home, agent)?;
    let cant = |why: std::io::Error| format!("can't read the key in {}: {why}", path.display());
    let mode = match std::fs::symlink_metadata(&path) {
        Ok(found) if !found.is_file() => {
            return Err(format!("{} isn't a plain file", path.display()));
        }
        Ok(found) => found.mode(),
        Err(why) if why.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(why) => return Err(cant(why)),
    };
    if mode & 0o077 != 0 {
        return Err(format!(
            "other accounts on this computer may be able to read {}. Replace that key where you got it, then type \
             `rally key` to add the new one",
            path.display()
        ));
    }
    let text = std::fs::read_to_string(&path).map_err(cant)?;
    Key::new(&text)
        .map(Some)
        .map_err(|why| format!("the key in {} can't be used: {why}", path.display()))
}

/// Whether there's a file for `agent`'s key, good or not.
pub fn kept(home: &Home, agent: &str) -> bool {
    file(home, agent).is_ok_and(|path| path.symlink_metadata().is_ok())
}

/// Removes `agent`'s key. Whether there was one.
pub fn remove(home: &Home, agent: &str) -> Result<bool, String> {
    let path = file(home, agent)?;
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(true),
        Err(why) if why.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(why) => Err(format!("can't remove {}: {why}", path.display())),
    }
}

/// Becomes `command`, with the key kept for `agent` in `variable`. It returns only why it couldn't.
/// The commands an agent started this way runs have the variable too.
pub fn become_with_key(
    home: &Home,
    agent: &str,
    variable: &str,
    command: &[std::ffi::OsString],
) -> String {
    let (Some(program), key) = (command.first(), read(home, agent)) else {
        return "there's no command to start".to_owned();
    };
    let mut run = std::process::Command::new(program);
    run.args(&command[1..]);
    match key {
        Ok(Some(key)) => run.env(variable, key.reveal()),
        // Without one, it finds its own way in or says that it can't.
        Ok(None) => &mut run,
        Err(why) => return why,
    };
    let why = std::os::unix::process::CommandExt::exec(&mut run);
    format!("couldn't start {}: {why}", program.display())
}

/// The command line an agent's own settings name, which prints the key kept for `agent`. It holds
/// where the key is, never the key.
pub fn helper(home: &Home, rally: &std::path::Path, agent: &str) -> String {
    let quoted = |text: String| format!("'{}'", text.replace('\'', r"'\''"));
    format!(
        "{HOME_ENV}={} {} {READ_COMMAND} {agent}",
        quoted(home.root().display().to_string()),
        quoted(rally.display().to_string()),
    )
}

/// Claude Code's rules against an agent printing the key by the way.
pub fn denied_rules(home: &Home) -> Vec<String> {
    // Two slashes make a path from the root of the disk.
    let files = format!("Read(/{}/**)", folder(home).display());
    vec![format!("Bash(*rally* {READ_COMMAND}*)"), files]
}

#[cfg(test)]
mod tests {
    use super::*;

    const MADE_UP: &str = "sk-made-up-0123456789";

    fn home() -> (tempfile::TempDir, Home) {
        let dir = tempfile::tempdir().unwrap();
        let home = Home::at(dir.path().join("r"));
        (dir, home)
    }

    #[test]
    fn a_key_is_kept_for_its_owner_only_and_can_be_replaced_and_removed() {
        let (_dir, home) = home();
        assert!(read(&home, "claude").unwrap().is_none() && !kept(&home, "claude"));
        save(&home, "claude", &Key::new("old").unwrap()).unwrap();
        save(
            &home,
            "claude",
            &Key::new(&format!(" {MADE_UP}\n")).unwrap(),
        )
        .unwrap();
        let got = read(&home, "claude").unwrap().unwrap();
        assert_eq!(got.reveal(), MADE_UP);
        let mode = |path: PathBuf| std::fs::metadata(path).unwrap().mode() & 0o777;
        assert_eq!(mode(folder(&home)), 0o700);
        assert_eq!(mode(folder(&home).join("claude")), 0o600);
        assert_eq!(
            std::fs::read_dir(folder(&home)).unwrap().count(),
            1,
            "nothing left beside it"
        );
        assert!(read(&home, "other").unwrap().is_none());
        assert_eq!(remove(&home, "claude"), Ok(true));
        assert_eq!(remove(&home, "claude"), Ok(false));
        assert!(!kept(&home, "claude"));
    }

    #[test]
    fn one_others_can_read_or_that_is_a_link_is_refused() {
        let (_dir, home) = home();
        save(&home, "claude", &Key::new(MADE_UP).unwrap()).unwrap();
        let path = folder(&home).join("claude");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let why = read(&home, "claude").err().unwrap();
        assert!(why.contains("rally key") && !why.contains(MADE_UP), "{why}");
        std::os::unix::fs::symlink(&path, folder(&home).join("other")).unwrap();
        assert!(read(&home, "other").is_err());
    }

    #[test]
    fn an_error_never_repeats_what_was_typed() {
        for typed in [
            "",
            " \n",
            "sk made up",
            "sk-\u{7}x",
            &"k".repeat(MAX_CHARS + 1),
        ] {
            let why = Key::new(typed).err().unwrap();
            assert!(
                typed.trim().is_empty() || !why.contains(typed.trim()),
                "{why}"
            );
        }
        let (_dir, home) = home();
        for name in ["sk-ant-API03_x", "../claude", ""] {
            let why = read(&home, name).err().unwrap();
            assert!(name.is_empty() || !why.contains(name), "{why}");
        }
    }

    #[test]
    fn the_helper_line_survives_the_shell_and_holds_no_key() {
        let home = Home::at("/tmp/it's a home");
        let line = helper(&home, std::path::Path::new("/bin/echo"), "claude");
        let out = std::process::Command::new("sh")
            .args(["-c", &line])
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), "read-key claude\n");
    }
}
