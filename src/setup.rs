//! The first-run questions (RAL-275): where the Lamplighter runs, how many teams, and whether agents
//! may run `rally` commands without asking. Enter takes each default. It writes the settings file and
//! starts nothing.

use std::io::{BufRead, Write};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::home::Home;
use crate::settings::{Lamplighter, MAX_TEAMS, Settings};

/// How long a tool may take to answer before Rally goes on without its answer.
const TOOL_WAIT: Duration = Duration::from_secs(15);

/// Asks the person, starting from `current`, and saves their answers. `None`: they quit.
pub fn run(home: &Home, current: Option<Settings>) -> Result<Option<Settings>, String> {
    let mut out = std::io::stdout();
    if let Some(note) = check_tools(&run_tool)? {
        writeln!(out, "{note}\n").map_err(cant_write)?;
    }
    let answers = ask(current, &mut std::io::stdin().lock(), &mut out)?;
    let Some(settings) = answers else {
        writeln!(out, "\nNothing was changed.").map_err(cant_write)?;
        return Ok(None);
    };
    settings.save(home)?;
    writeln!(out, "Saved. To change these later, type `rally setup`.").map_err(cant_write)?;
    Ok(Some(settings))
}

/// `rally setup --yes`: the defaults, asking nothing, so it never grants a permission.
pub fn defaults(home: &Home) -> Result<Settings, String> {
    let settings = Settings::default();
    settings.save(home)?;
    Ok(settings)
}

/// The `rally` commands every agent uses in ordinary work. `inbox` isn't here because `inbox done`
/// ticks an item off as the person, and `unblock` isn't because `--direct` records their answer.
const EVERYDAY: &[&str] = &[
    "amend",
    "assign",
    "block",
    "brief",
    "check",
    "claim",
    "head",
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

/// The Claude Code permission rules for the agent called `who`: none unless the person said yes, and
/// then a fixed list. Any other `rally` command still asks, one added later included.
pub fn allowed_rules(settings: &Settings, who: &str) -> Vec<String> {
    if !settings.allow_rally_commands {
        return Vec::new();
    }
    let own: &[&str] = match who {
        crate::launch::WATCHMAN => &["begin", "close-rally"],
        crate::launch::LAMPLIGHTER => &["restart"],
        _ => &[],
    };
    EVERYDAY
        .iter()
        .chain(own)
        .map(|command| format!("Bash(rally {command}:*)"))
        // With nothing after it, `rally inbox` only reads.
        .chain(["Bash(rally inbox)".to_owned()])
        .collect()
}

/// What a tool that could be started did.
enum Ran {
    Finished {
        ok: bool,
        printed: String,
    },
    /// It was there, but gave no answer.
    NoAnswer,
}
type RunTool<'a> = &'a dyn Fn(&str, &[&str]) -> Result<Ran, std::io::Error>;

/// Refuses, saying what to do, when Claude Code or git is missing or Claude Code is signed out. When
/// the sign-in can't be read, it says so and lets the person carry on.
fn check_tools(run: RunTool) -> Result<Option<String>, String> {
    if !matches!(
        run("claude", &["--version"]),
        Ok(Ran::Finished { ok: true, .. })
    ) {
        return Err(
            "Rally needs Claude Code, and `claude` doesn't run here. Install it from \
                    https://claude.com/claude-code, then type `rally` again."
                .to_owned(),
        );
    }
    // On a Mac without Apple's command line tools, `git` is there but fails.
    if !matches!(
        run("git", &["--version"]),
        Ok(Ran::Finished { ok: true, .. })
    ) {
        let how = if cfg!(target_os = "macos") {
            "Type `xcode-select --install` to get it"
        } else {
            "Install the package called `git`"
        };
        return Err(format!(
            "Rally needs git, and `git` doesn't run here. {how}, then type `rally` again."
        ));
    }
    let signed_in = match run("claude", &["auth", "status", "--json"]) {
        Ok(Ran::Finished { printed, .. }) => serde_json::from_str::<serde_json::Value>(&printed)
            .ok()
            .and_then(|status| status["loggedIn"].as_bool()),
        _ => None,
    };
    match signed_in {
        Some(true) => Ok(None),
        Some(false) => Err("Claude Code isn't signed in. Type `claude` and sign in, then type \
                            `rally` again."
            .to_owned()),
        None => Ok(Some(
            "Rally couldn't tell whether Claude Code is signed in. If its sessions ask you to sign \
             in, do that first."
                .to_owned(),
        )),
    }
}

fn run_tool(name: &str, args: &[&str]) -> Result<Ran, std::io::Error> {
    let mut child = Command::new(name)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let started = Instant::now();
    while child.try_wait()?.is_none() {
        if started.elapsed() > TOOL_WAIT {
            child.kill()?;
            child.wait()?;
            return Ok(Ran::NoAnswer);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let out = child.wait_with_output()?;
    Ok(Ran::Finished {
        ok: out.status.success(),
        printed: String::from_utf8_lossy(&out.stdout).into_owned(),
    })
}

/// The three questions. `None` when the person typed q or closed the input.
fn ask(
    current: Option<Settings>,
    input: &mut dyn BufRead,
    out: &mut dyn Write,
) -> Result<Option<Settings>, String> {
    let mut settings = current.unwrap_or_default();
    say(
        out,
        "Setting up Rally. Press Enter to take the answer in [brackets], or type q to stop.\n\n",
    )?;

    let shown = match settings.lamplighter {
        Lamplighter::Window => "window",
        Lamplighter::Background => "background",
    };
    let Some(lamplighter) = answer(
        input,
        out,
        "The Lamplighter is a Claude session that keeps Rally itself running.\n\
         Should it have its own window, or run in the background?",
        shown,
        "Please type window or background.",
        |typed| match typed {
            "window" | "w" => Some(Lamplighter::Window),
            "background" | "b" => Some(Lamplighter::Background),
            _ => None,
        },
    )?
    else {
        return Ok(None);
    };
    settings.lamplighter = lamplighter;

    let Some(teams) = answer(
        input,
        out,
        "How many teams should work at once?\n\
         Each team is its own Claude session, and uses your Claude plan.",
        &settings.teams.to_string(),
        &format!("Please type a number from 1 to {MAX_TEAMS}."),
        |typed| typed.parse().ok().filter(|n| (1..=MAX_TEAMS).contains(n)),
    )?
    else {
        return Ok(None);
    };
    settings.teams = teams;

    let shown = if settings.allow_rally_commands {
        "yes"
    } else {
        "no"
    };
    let Some(allow) = answer(
        input,
        out,
        "Agents record their work with `rally` commands, and Claude Code asks you before each one.\n\
         May they run the everyday ones without asking? Those read and record work, open the\n\
         teams' sessions, and restart a part of Rally that stopped.\n\
         Anything else still asks, such as stopping Rally, changing its setup or answering for you.",
        shown,
        "Please type yes or no.",
        |typed| match typed {
            "yes" | "y" => Some(true),
            "no" | "n" => Some(false),
            _ => None,
        },
    )?
    else {
        return Ok(None);
    };
    settings.allow_rally_commands = allow;
    Ok(Some(settings))
}

/// Asks until the answer can be used. An empty line is `default`; q or the end of the input is `None`.
fn answer<T>(
    input: &mut dyn BufRead,
    out: &mut dyn Write,
    question: &str,
    default: &str,
    hint: &str,
    read: impl Fn(&str) -> Option<T>,
) -> Result<Option<T>, String> {
    say(out, &format!("{question}\n"))?;
    loop {
        say(out, &format!("[{default}] > "))?;
        let mut line = String::new();
        let got = input
            .read_line(&mut line)
            .map_err(|why| format!("can't read your answer: {why}"))?;
        let typed = line.trim().to_lowercase();
        if got == 0 || typed == "q" || typed == "quit" {
            return Ok(None);
        }
        let typed = if typed.is_empty() { default } else { &typed };
        if let Some(value) = read(typed) {
            say(out, "\n")?;
            return Ok(Some(value));
        }
        say(out, &format!("{hint}\n"))?;
    }
}

fn say(out: &mut dyn Write, text: &str) -> Result<(), String> {
    out.write_all(text.as_bytes())
        .and_then(|()| out.flush())
        .map_err(cant_write)
}

fn cant_write(why: std::io::Error) -> String {
    format!("can't write to this terminal: {why}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asked(current: Option<Settings>, typed: &str) -> (Option<Settings>, String) {
        let mut out = Vec::new();
        let got = ask(current, &mut typed.as_bytes(), &mut out).unwrap();
        (got, String::from_utf8(out).unwrap())
    }

    #[test]
    fn enter_three_times_is_the_defaults_and_grants_nothing() {
        let (got, out) = asked(None, "\n\n\n");
        assert_eq!(got, Some(Settings::default()));
        assert!(!got.unwrap().allow_rally_commands);
        assert_eq!(out.matches("] > ").count(), 3, "{out}");
        assert!(out.contains("uses your Claude plan"), "{out}");
    }

    #[test]
    fn answers_are_kept_and_an_unusable_one_is_asked_again() {
        let (got, out) = asked(None, "attic\nBackground\n0\n13\nsix\n 6 \nmaybe\nY\n");
        let got = got.unwrap();
        assert_eq!(
            (got.lamplighter, got.teams, got.allow_rally_commands),
            (Lamplighter::Background, 6, true)
        );
        assert_eq!(out.matches("Please type a number from 1 to 12.").count(), 3);
        assert_eq!(out.matches("Please type").count(), 5, "{out}");
    }

    #[test]
    fn asked_again_enter_keeps_every_current_answer_and_field() {
        let mut current = Settings {
            lamplighter: Lamplighter::Background,
            teams: 2,
            terminal: "kitty".to_owned(),
            allow_rally_commands: true,
            ..Settings::default()
        };
        current.other.insert("later".to_owned(), 1.into());
        let (got, out) = asked(Some(current.clone()), "\n\n\n");
        assert_eq!(got, Some(current.clone()));
        assert!(out.contains("[background]") && out.contains("[2]") && out.contains("[yes]"));
        // And the permission can be taken back.
        let (got, _) = asked(Some(current), "\n\nno\n");
        assert!(!got.unwrap().allow_rally_commands);
    }

    #[test]
    fn q_or_a_closed_input_quits_at_any_question() {
        for typed in ["q\n", "", "\nq\n", "\n", "\n\nquit\n", "\n\n"] {
            assert_eq!(asked(None, typed).0, None, "{typed:?}");
        }
    }

    /// What `check_tools` says when each tool is there and `claude auth status` prints `auth`.
    fn tools(claude: bool, git: bool, auth: Option<&str>) -> Result<Option<String>, String> {
        check_tools(&|name, args| {
            let there = if name == "claude" { claude } else { git };
            if !there {
                return Err(std::io::ErrorKind::NotFound.into());
            }
            Ok(match (args[0], auth) {
                ("auth", None) => Ran::NoAnswer,
                // Claude Code exits 1 when it's signed out, and prints the same JSON.
                ("auth", Some(text)) => Ran::Finished {
                    ok: text.contains("true"),
                    printed: text.to_owned(),
                },
                _ => Ran::Finished {
                    ok: true,
                    printed: String::new(),
                },
            })
        })
    }

    #[test]
    fn a_missing_tool_or_sign_in_says_what_to_do() {
        let signed_in = Some(r#"{"loggedIn": true}"#);
        assert_eq!(tools(true, true, signed_in), Ok(None));
        let why = tools(false, true, signed_in).unwrap_err();
        assert!(why.contains("Install it from"), "{why}");
        let why = tools(true, false, signed_in).unwrap_err();
        assert!(why.contains("needs git"), "{why}");
        let why = tools(true, true, Some(r#"{"loggedIn": false}"#)).unwrap_err();
        assert!(why.contains("isn't signed in"), "{why}");
        // An older Claude Code, or one that hangs, doesn't stop anyone.
        for unread in [Some("error: unknown command"), Some("{}"), None] {
            let note = tools(true, true, unread).unwrap();
            assert!(note.unwrap().contains("couldn't tell"), "{unread:?}");
        }
    }

    #[test]
    fn yes_takes_the_defaults_even_over_a_permission_given_before() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home::at(dir.path().join("r"));
        let given = Settings {
            allow_rally_commands: true,
            ..Settings::default()
        };
        given.save(&home).unwrap();
        assert_eq!(defaults(&home).unwrap(), Settings::default());
        assert_eq!(Settings::load(&home).unwrap(), Some(Settings::default()));
    }

    /// Whether a rule in `rules` lets `command` run, as Claude Code reads the two forms used here.
    fn allowed(rules: &[String], command: &str) -> bool {
        rules.iter().any(|rule| {
            let rule = rule
                .strip_prefix("Bash(")
                .unwrap()
                .strip_suffix(')')
                .unwrap();
            match rule.strip_suffix(":*") {
                Some(start) => command
                    .strip_prefix(start)
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with(' ')),
                None => command == rule,
            }
        })
    }

    #[test]
    fn a_yes_covers_the_everyday_commands_and_nothing_else() {
        let yes = Settings {
            allow_rally_commands: true,
            ..Settings::default()
        };
        let [watchman, lamplighter, team] =
            ["watchman", "lamplighter", "team-1"].map(|who| allowed_rules(&yes, who));
        for rules in [&watchman, &lamplighter, &team] {
            for command in [
                "rally claim APP-1 --team team-1",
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
        assert!(allowed_rules(&Settings::default(), "watchman").is_empty());
    }
}
