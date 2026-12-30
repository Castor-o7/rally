//! `uninstall.sh --delete-data` when setup never finished (RAL-305): the key goes, and nobody else's files do.
//! scripts/release/test-package.sh tries the rest of it, on a real download.
#![cfg(target_os = "linux")]

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use rally::home::Home;
use rally::key::{self, Key};

/// A home with Rally's programs in it, as the installer leaves them.
fn installed() -> tempfile::TempDir {
    let home = tempfile::tempdir().unwrap();
    let bin = home.path().join(".local/share/rally/app/bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_rally"), bin.join("rally")).unwrap();
    home
}

fn rally(home: &Path, data: &Path, args: &[&str]) {
    let done = Command::new(env!("CARGO_BIN_EXE_rally"))
        .args(args)
        .env("HOME", home)
        .env("RALLY_HOME", data)
        .env_remove("RALLY_AGENT")
        .output()
        .unwrap();
    assert!(done.status.success(), "{done:?}");
}

/// Runs it, and gives what it said.
fn delete(home: &Path, data: &Path) -> String {
    let done = Command::new("sh")
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/release/uninstall.sh"))
        .arg("--delete-data")
        .env("HOME", home)
        .env("RALLY_HOME", data)
        .env_remove("RALLY_AGENT")
        .env_remove("ZDOTDIR")
        .env_remove("XDG_CONFIG_HOME")
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&[done.stdout, done.stderr].concat()).into_owned();
    assert!(done.status.success(), "{said}");
    assert!(!home.join(".local/share/rally").exists(), "{said}");
    said
}

fn write(path: PathBuf, mode: u32) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, "theirs").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
}

#[test]
fn a_key_kept_before_setup_finished_leaves_nothing_behind() {
    for agent in ["claude", "other"] {
        let home = installed();
        let data = home.path().join(".rally");
        key::save(&Home::at(&data), agent, &Key::new("sk-made-up").unwrap()).unwrap();
        std::fs::write(data.join("setup-unfinished"), "{}").unwrap();
        // Makes `sessions/`, with nothing running.
        rally(home.path(), &data, &["stop"]);
        assert!(data.join("sessions/tmux.conf").exists());
        let said = delete(home.path(), &data);
        assert!(!data.exists(), "{said}");
        assert!(said.contains("Deleted"), "{said}");
    }
}

#[test]
fn someone_elses_folder_keeps_every_file_of_theirs() {
    let home = installed();
    let data = home.path().join("work");
    let theirs = [
        ("keys/id_ed25519", 0o600),
        // Rally's name for a key, but others can read it, so Rally didn't write it.
        ("keys/other", 0o644),
        ("sessions/tmux.conf", 0o600),
        ("sessions/lock", 0o600),
        ("notes.txt", 0o644),
    ];
    for (name, mode) in theirs {
        write(data.join(name), mode);
    }
    key::save(&Home::at(&data), "claude", &Key::new("sk-made-up").unwrap()).unwrap();
    let said = delete(home.path(), &data);
    assert!(!data.join("keys/claude").exists(), "{said}");
    for (name, _) in theirs {
        let kept = std::fs::read_to_string(data.join(name));
        assert_eq!(kept.ok().as_deref(), Some("theirs"), "{name}: {said}");
    }
    assert!(
        said.contains("notes.txt") && !said.contains("Deleted"),
        "{said}"
    );
    assert!(
        said.contains("keys/other could be an API key") && !said.contains("keys/claude"),
        "{said}"
    );
}
