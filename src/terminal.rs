//! Opening a window of the person's own terminal app (RAL-273). Nothing is typed into it: the app
//! is given one command to run, `rally attach <who>`.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// A terminal app, by the name settings use: its program, and what goes before the command.
struct App {
    name: &'static str,
    program: &'static str,
    before: &'static [&'static str],
}

const LINUX: &[App] = &[
    // Konsole shows the title tmux sends it, which says whose window it is, only when asked to.
    app(
        "konsole",
        "konsole",
        &["--separate", "-p", "LocalTabTitleFormat=%w", "-e"],
    ),
    app("gnome-terminal", "gnome-terminal", &["--"]),
    app("ptyxis", "ptyxis", &["--new-window", "--"]),
    app("kitty", "kitty", &[]),
    app("ghostty", "ghostty", &["-e"]),
    app("wezterm", "wezterm", &["start", "--"]),
    app("alacritty", "alacritty", &["-e"]),
    app("foot", "foot", &[]),
    app("xfce4-terminal", "xfce4-terminal", &["-x"]),
    app("xterm", "xterm", &["-e"]),
];

const fn app(name: &'static str, program: &'static str, before: &'static [&'static str]) -> App {
    App {
        name,
        program,
        before,
    }
}

/// What the choice of app depends on, read once so that it can be tested.
pub struct Desktop {
    pub macos: bool,
    /// There's a screen here to open a window on.
    pub screen: bool,
    /// `XDG_CURRENT_DESKTOP`.
    pub kind: String,
    /// `TERMINAL`, which some people set to their favourite.
    pub favourite: String,
}

impl Desktop {
    pub fn here() -> Self {
        let set = |name: &str| std::env::var(name).unwrap_or_default();
        let macos = cfg!(target_os = "macos");
        // Someone at the far end of SSH can't see a window opened here.
        let remote = !set("SSH_CONNECTION").is_empty();
        let screen = macos || !set("DISPLAY").is_empty() || !set("WAYLAND_DISPLAY").is_empty();
        Self {
            macos,
            screen: screen && !remote,
            kind: set("XDG_CURRENT_DESKTOP"),
            favourite: set("TERMINAL"),
        }
    }
}

/// The app to use for the setting `wanted`, or `None` to open no windows. `has` says whether a
/// program is installed.
pub fn choose(
    wanted: &str,
    desktop: &Desktop,
    has: impl Fn(&str) -> bool,
) -> Result<Option<&'static str>, String> {
    if wanted == "none" || !desktop.screen {
        return Ok(None);
    }
    if desktop.macos {
        return match wanted {
            "auto" | "terminal" => Ok(Some("terminal")),
            "iterm" => Ok(Some("iterm")),
            other => Err(format!(
                "on macOS, Rally opens `terminal` or `iterm`, not {other:?}"
            )),
        };
    }
    if wanted != "auto" {
        let app = LINUX
            .iter()
            .find(|app| app.name == wanted)
            .ok_or_else(|| format!("Rally doesn't know the terminal app {wanted:?}"))?;
        return if has(app.program) {
            Ok(Some(app.name))
        } else {
            Err(format!("the terminal app {wanted} isn't installed"))
        };
    }
    let favourite = desktop.favourite.rsplit('/').next().unwrap_or_default();
    let kind = desktop.kind.to_lowercase();
    let first = [
        favourite,
        if kind.contains("kde") { "konsole" } else { "" },
        if kind.contains("gnome") { "ptyxis" } else { "" },
        if kind.contains("gnome") {
            "gnome-terminal"
        } else {
            ""
        },
        if kind.contains("xfce") {
            "xfce4-terminal"
        } else {
            ""
        },
    ];
    Ok(first
        .iter()
        .filter_map(|name| LINUX.iter().find(|app| app.name == *name))
        .chain(LINUX)
        .find(|app| has(app.program))
        .map(|app| app.name))
}

/// Opens a window of `app` running `command`. `scratch` is a private folder for the small script
/// that macOS needs.
pub fn open(app: &str, title: &str, command: &[String], scratch: &Path) -> Result<(), String> {
    let mut run = if let Some(app) = LINUX.iter().find(|known| known.name == app) {
        let mut run = Command::new(app.program);
        run.args(app.before).args(command);
        run
    } else {
        let script = scratch.join(format!("{title}.command"));
        write_script(&script, command)?;
        let mut run = Command::new("open");
        run.args(["-a", if app == "iterm" { "iTerm" } else { "Terminal" }])
            .arg(&script);
        run
    };
    run.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // Its own process group, so closing the terminal `rally` was typed in doesn't close it.
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut run, 0);
    run.spawn()
        .map(drop)
        .map_err(|why| format!("couldn't open a {app} window: {why}"))
}

/// `Terminal` runs a file, not a command line.
fn write_script(path: &Path, command: &[String]) -> Result<(), String> {
    let line: Vec<String> = command.iter().map(|word| quote(word)).collect();
    let bad = |why: std::io::Error| format!("can't write {}: {why}", path.display());
    std::fs::write(path, format!("#!/bin/sh\nexec {}\n", line.join(" "))).map_err(bad)?;
    #[cfg(unix)]
    std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o700))
        .map_err(bad)?;
    Ok(())
}

/// One word for `sh`, whatever is in it.
fn quote(word: &str) -> String {
    format!("'{}'", word.replace('\'', r"'\''"))
}

/// A program on the `PATH`.
pub fn find(program: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(program))
        .find(|path| is_program(path))
}

pub fn is_program(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|meta| {
        #[cfg(unix)]
        let runs = std::os::unix::fs::PermissionsExt::mode(&meta.permissions()) & 0o111 != 0;
        #[cfg(not(unix))]
        let runs = true;
        meta.is_file() && runs
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn linux(kind: &str, favourite: &str) -> Desktop {
        Desktop {
            macos: false,
            screen: true,
            kind: kind.into(),
            favourite: favourite.into(),
        }
    }

    #[test]
    fn the_app_follows_the_setting_then_the_person_s_own_then_the_desktop() {
        let all = |_: &str| true;
        assert_eq!(choose("kitty", &linux("KDE", ""), all), Ok(Some("kitty")));
        let own = linux("KDE", "/usr/bin/alacritty");
        assert_eq!(choose("auto", &own, all), Ok(Some("alacritty")));
        assert_eq!(choose("auto", &linux("KDE", ""), all), Ok(Some("konsole")));
        let gnome = linux("ubuntu:GNOME", "");
        let has = |program: &str| ["gnome-terminal", "xterm"].contains(&program);
        assert_eq!(choose("auto", &gnome, has), Ok(Some("gnome-terminal")));
        assert_eq!(choose("auto", &linux("", ""), |_| false), Ok(None));
        assert!(choose("kitty", &gnome, has).is_err());
        assert!(choose("notepad", &gnome, all).is_err());
    }

    #[test]
    fn no_window_opens_without_a_screen_or_when_told_not_to() {
        let mut desktop = linux("KDE", "");
        assert_eq!(choose("none", &desktop, |_| true), Ok(None));
        desktop.screen = false;
        assert_eq!(choose("kitty", &desktop, |_| true), Ok(None));
    }

    #[test]
    fn a_script_s_words_stay_whole() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.command");
        let words = ["printf", "%s|", "it's $HOME", "`id`"].map(str::to_owned);
        write_script(&path, &words).unwrap();
        let out = Command::new(&path).output().unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), "it's $HOME|`id`|");
    }
}
