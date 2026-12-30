//! `uninstall.sh --delete-data`: when setup never finished, the key goes, and nobody else's files do (RAL-305). It names
//! files that Git ignores before they go, and says only what it did (RAL-314).
//! scripts/release/test-package.sh tries the rest of it, on a real download.
#![cfg(target_os = "linux")]

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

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

fn uninstall(home: &Path, data: Option<&Path>, args: &[&str]) -> Output {
    let mut run = Command::new("sh");
    run.arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/release/uninstall.sh"))
        .args(args)
        .env("HOME", home)
        .env_remove("RALLY_HOME")
        .env_remove("RALLY_AGENT")
        .env_remove("ZDOTDIR")
        .env_remove("XDG_CONFIG_HOME");
    if let Some(data) = data {
        run.env("RALLY_HOME", data);
    }
    run.output().unwrap()
}

fn said(done: &Output) -> String {
    String::from_utf8_lossy(&[&done.stdout[..], &done.stderr[..]].concat()).into_owned()
}

/// It stops with its programs still there, and gives why.
fn refused(home: &Path, data: Option<&Path>, args: &[&str]) -> String {
    let done = uninstall(home, data, args);
    let said = said(&done);
    assert!(!done.status.success(), "{said}");
    assert!(home.join(".local/share/rally/app").exists(), "{said}");
    said
}

/// Runs it, and gives what it said.
fn delete(home: &Path, data: &Path) -> String {
    let done = uninstall(home, Some(data), &["--delete-data"]);
    let said = said(&done);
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

fn git(dir: &Path, args: &[&str]) {
    let done = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=n", "-c", "user.email=n@localhost"])
        .args(args)
        .output()
        .unwrap();
    assert!(done.status.success(), "{done:?}");
}

/// Data as a finished setup leaves it, with nothing running.
fn set_up(data: &Path) {
    std::fs::create_dir_all(data).unwrap();
    std::fs::write(data.join("settings.json"), "{}").unwrap();
}

#[test]
fn files_git_ignores_are_named_before_they_go() {
    let home = installed();
    let data = home.path().join(".rally");
    set_up(&data);
    let project = home.path().join("app");
    std::fs::create_dir_all(&project).unwrap();
    git(&project, &["init", "-q"]);
    std::fs::write(project.join(".gitignore"), ".env\ntarget/\n").unwrap();
    git(&project, &["add", "."]);
    git(&project, &["commit", "-q", "-m", "first"]);
    // Someone's own setting, which would otherwise hide what isn't committed.
    git(&project, &["config", "status.showUntrackedFiles", "no"]);
    let copy = data.join("worktrees/app-1/team-1");
    let path = copy.to_str().unwrap();
    git(&project, &["worktree", "add", "-q", "--detach", path]);
    for file in [".env", "target/a", "target/deep/b"] {
        write(copy.join(file), 0o600);
    }

    let why = refused(home.path(), Some(&data), &["--delete-data"]);
    assert!(why.contains(path) && why.contains("    .env\n"), "{why}");
    assert!(
        why.contains("    target/\n") && !why.contains("target/a"),
        "{why}"
    );
    assert!(why.contains("--with-ignored-files"), "{why}");
    assert!(copy.join(".env").exists());

    // Going on is for ignored files alone.
    let go_on = ["--delete-data", "--with-ignored-files"];
    std::fs::write(copy.join("work.txt"), "theirs").unwrap();
    let why = refused(home.path(), Some(&data), &go_on);
    assert!(why.contains("isn't on any branch"), "{why}");
    std::fs::remove_file(copy.join("work.txt")).unwrap();

    let done = uninstall(home.path(), Some(&data), &go_on);
    assert!(done.status.success() && !data.exists(), "{}", said(&done));
}

#[test]
fn a_fish_file_that_isnt_ours_stays() {
    let ours = "set -gx PATH x # Added by Rally's installer\n";
    for (before, after) in [
        ("theirs\n".to_owned(), Some("theirs\n")),
        (ours.to_owned(), None),
        (format!("{ours}theirs\n"), Some("theirs\n")),
    ] {
        let home = installed();
        let file = home.path().join(".config/fish/conf.d/rally.fish");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, &before).unwrap();
        let done = uninstall(home.path(), None, &[]);
        assert!(done.status.success(), "{}", said(&done));
        assert_eq!(std::fs::read_to_string(&file).ok().as_deref(), after);
    }
}

#[test]
fn a_rally_running_with_another_folder_is_never_left_behind() {
    let home = installed();
    let data = home.path().join("elsewhere");
    set_up(&data);
    std::fs::create_dir_all(data.join("parts")).unwrap();
    // A stand-in for a background part: a program of Rally's own that runs until it's stopped.
    let part = home.path().join(".local/share/rally/app/bin/sleep");
    // Copied by another program: a file this one wrote can't be run while a test beside it is starting something.
    let copied = Command::new("cp").arg("/bin/sleep").arg(&part).status();
    assert!(copied.unwrap().success());
    let mut running = Command::new(&part)
        .arg("600")
        .env("RALLY_HOME", &data)
        .spawn()
        .unwrap();
    // Until it has started, it's still this test's program.
    let exe = format!("/proc/{}/exe", running.id());
    while std::fs::read_link(&exe).unwrap() != part.canonicalize().unwrap() {
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let whys = [
        refused(home.path(), None, &[]),
        refused(home.path(), None, &["--delete-data"]),
    ];
    running.kill().unwrap();
    running.wait().unwrap();
    for why in &whys {
        let how = format!("RALLY_HOME='{}' sh ", data.display());
        assert!(why.contains(&how), "{why}");
    }
    assert!(
        whys[1].contains("uninstall.sh' --delete-data"),
        "{}",
        whys[1]
    );

    // Stopped, it can't be found, so it says where the data could be.
    let done = uninstall(home.path(), None, &["--delete-data"]);
    let said = said(&done);
    assert!(done.status.success() && data.exists(), "{said}");
    assert!(
        said.contains("If you set RALLY_HOME") && !said.contains("Deleted"),
        "{said}"
    );
}

#[test]
fn linked_data_is_deleted_itself_and_what_it_links_to_is_named() {
    use std::os::unix::fs::symlink;
    let home = installed();
    let (link, real, other) = (
        home.path().join(".rally"),
        home.path().join("disk/rally"),
        home.path().join("other-disk"),
    );
    set_up(&real);
    write(other.join("ledger"), 0o600);
    symlink(&real, &link).unwrap();
    symlink(&other, real.join("backups")).unwrap();
    let said = delete(home.path(), &link);
    assert!(!real.exists() && link.symlink_metadata().is_err(), "{said}");
    assert!(
        said.contains(&format!("Deleted {}", real.display())),
        "{said}"
    );
    assert!(other.join("ledger").exists());
    let (_, kept) = said.split_once("Not deleted").expect(&said);
    assert!(kept.contains(other.to_str().unwrap()), "{said}");
}

#[test]
fn a_whole_home_folder_is_never_deleted() {
    let home = installed();
    set_up(home.path());
    let why = refused(home.path(), Some(home.path()), &["--delete-data"]);
    assert!(why.contains("your whole home folder"), "{why}");
}
