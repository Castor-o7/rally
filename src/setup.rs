//! The first-run questions (RAL-275): the agent's key, where the Lamplighter runs, how many teams,
//! and whether agents may run the everyday `rally` commands without asking. Enter takes each
//! default. It writes the settings file, and the key's own file (RAL-291), and starts nothing.

use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use rustix::termios::{LocalModes, OptionalActions, SpecialCodeIndex, tcgetattr, tcsetattr};

use crate::agent::Agent;
use crate::home::Home;
use crate::key::{self, Key};
use crate::settings::{Lamplighter, MAX_TEAMS, Settings};

/// How long a tool may take to answer before Rally goes on without its answer.
const TOOL_WAIT: Duration = Duration::from_secs(15);

/// How the agent would be paid for before this setup, as far as Rally can tell.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct WayIn {
    /// Whether the person is signed in to it. `None`: it couldn't be told.
    signed_in: Option<bool>,
    /// Whether Rally keeps a key for it.
    kept: bool,
    /// Whether the key it uses before any other is set in the person's shell.
    in_shell: bool,
}

impl WayIn {
    fn now(home: &Home) -> Self {
        let agent = Agent::default();
        Self {
            signed_in: signed_in(&run_tool),
            kept: key::kept(home, agent.program()),
            in_shell: std::env::var_os(agent.key_variable()).is_some_and(|key| !key.is_empty()),
        }
    }

    /// Whether the agent surely can't work: `None` is given the benefit of the doubt.
    fn shut(self) -> bool {
        self.signed_in == Some(false) && !self.kept && !self.in_shell
    }
}

/// What the person answered.
struct Answers {
    settings: Settings,
    key: Option<Key>,
    /// Whether they answered every question.
    finished: bool,
}

/// Asks the person, starting from `current`, and keeps their answers. `None`: Rally isn't to start
/// now, and they've been told why.
pub fn run(home: &Home, current: Option<Settings>) -> Result<Option<Settings>, String> {
    let mut out = std::io::stdout();
    check_tools(&run_tool)?;
    let first = current.is_none();
    let current = current.or_else(|| unfinished(home));
    let mut way_in = WayIn::now(home);
    let answers = ask(
        current,
        way_in,
        &mut std::io::stdin().lock(),
        &mut out,
        &Hidden::begin,
    )?;
    if !answers.finished {
        if first {
            keep_unfinished(home, &answers.settings)?;
            say(
                &mut out,
                "\n\nSetup was stopped, and Rally hasn't started. Your answers so far are kept: type \
                 `rally` to carry on.\n",
            )?;
        } else {
            say(&mut out, "\n\nSetup was stopped. Nothing was changed.\n")?;
        }
        if answers.key.is_some() {
            say(&mut out, "The key wasn't kept.\n")?;
        }
        return Ok(None);
    }
    if let Some(key) = &answers.key {
        key::save(home, Agent::default().program(), key)?;
        way_in.kept = true;
    }
    answers.settings.save(home)?;
    let _ = std::fs::remove_file(unfinished_file(home));
    say(
        &mut out,
        "Saved. To change these later, type `rally setup`. ",
    )?;
    say(
        &mut out,
        if way_in.kept {
            "To replace or remove the API key, type `rally key`.\n"
        } else {
            "To add an API key, type `rally key`.\n"
        },
    )?;
    if way_in.shut() {
        say(&mut out, &no_way_in())?;
        return Ok(None);
    }
    Ok(Some(answers.settings))
}

/// `rally setup --yes`: the defaults, asking nothing, so it never grants a permission.
pub fn defaults(home: &Home) -> Result<Settings, String> {
    let settings = Settings::default();
    settings.save(home)?;
    Ok(settings)
}

/// Refuses to start Rally when the agent isn't signed in and has no key: each session would only
/// ask for a sign-in.
pub fn check_way_in(home: &Home) -> Result<(), String> {
    if WayIn::now(home).shut() {
        return Err(no_way_in());
    }
    Ok(())
}

fn no_way_in() -> String {
    let agent = Agent::default();
    format!(
        "{} still needs a way in, so Rally hasn't started. Type `{}` to sign in, or `rally key` to \
         add a key. Then type `rally`.\n",
        agent.name(),
        agent.program()
    )
}

/// `rally key`: adds, replaces or removes the key.
pub fn change_key(home: &Home) -> Result<(), String> {
    let agent = Agent::default();
    let (name, program) = (agent.name(), agent.program());
    let kept = key::kept(home, program);
    let mut out = std::io::stdout();
    say(
        &mut out,
        &if kept {
            format!(
                "Rally has an API key for {name}, and its sessions are billed to it.\n\
                 Paste a new key to replace it, or type remove. Nothing shows as you type.\n"
            )
        } else {
            format!(
                "Rally has no API key for {name}.\n\
                 To add one, paste it here. Rally's sessions are then billed to that key. {KEPT_IN}\n"
            )
        },
    )?;
    let mut input = std::io::stdin().lock();
    let changed = loop {
        say(&mut out, "Enter = leave it as it is > ")?;
        let typed = hidden_line(&mut input, &mut out, &Hidden::begin)?;
        match typed.as_deref().map(str::trim) {
            None | Some("" | "q") => return say(&mut out, "Nothing was changed.\n"),
            Some("remove") if kept => {
                key::remove(home, program)?;
                break "The key is removed.";
            }
            Some(typed) => match Key::new(typed) {
                Ok(key) => {
                    key::save(home, program, &key)?;
                    break TAKEN;
                }
                Err(why) => say(&mut out, &format!("That can't be used: {why}.\n"))?,
            },
        }
    };
    say(
        &mut out,
        &format!(
            "{changed}\nIf Rally is running, type `rally stop` and then `rally`, so that every session \
             has the change.\n"
        ),
    )
}

/// The answers of a setup that was stopped, which are the defaults of the next. They aren't
/// settings: Rally doesn't start from them.
fn unfinished_file(home: &Home) -> PathBuf {
    home.root().join("setup-unfinished")
}

fn unfinished(home: &Home) -> Option<Settings> {
    serde_json::from_slice(&std::fs::read(unfinished_file(home)).ok()?).ok()
}

fn keep_unfinished(home: &Home, settings: &Settings) -> Result<(), String> {
    let path = unfinished_file(home);
    let text = serde_json::to_vec_pretty(settings).map_err(|why| why.to_string())?;
    std::fs::create_dir_all(home.root())
        .and_then(|()| std::fs::write(&path, text))
        .map_err(|why| format!("can't write {}: {why}", path.display()))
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

/// Refuses, saying what to do, when the agent or git is missing.
fn check_tools(run: RunTool) -> Result<(), String> {
    let agent = Agent::default();
    let (name, program) = (agent.name(), agent.program());
    if !matches!(
        run(program, &["--version"]),
        Ok(Ran::Finished { ok: true, .. })
    ) {
        return Err(format!(
            "`{program}` doesn't run here. Install {name} from {}, then type `rally` to carry on.",
            agent.install_from()
        ));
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
    Ok(())
}

/// Whether the person is signed in to the agent. `None`: it couldn't be told.
fn signed_in(run: RunTool) -> Option<bool> {
    let agent = Agent::default();
    match run(agent.program(), agent.sign_in_check()) {
        Ok(Ran::Finished { printed, .. }) => agent.signed_in(&printed),
        _ => None,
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

const KEPT_IN: &str =
    "It's kept in a file\nonly your account can read, and nothing shows as you type.";
const TAKEN: &str = "Key taken. It hasn't been tried yet.";

/// The person at the terminal, and how far through the questions they are.
struct Asking<'a> {
    input: &'a mut dyn BufRead,
    out: &'a mut dyn Write,
    hide: &'a dyn Fn() -> Result<Hidden, String>,
    asked: usize,
}

const QUESTIONS: usize = 4;

/// The questions, in order. Stopping at one keeps the answers to those before it.
fn ask(
    current: Option<Settings>,
    way_in: WayIn,
    input: &mut dyn BufRead,
    out: &mut dyn Write,
    hide: &dyn Fn() -> Result<Hidden, String>,
) -> Result<Answers, String> {
    say(
        out,
        &format!(
            "Setting up Rally: {QUESTIONS} short questions.\n\
             Press Enter to take the answer shown, or type q to stop.\n\n"
        ),
    )?;
    let mut answers = Answers {
        settings: current.unwrap_or_default(),
        key: None,
        finished: false,
    };
    let mut asking = Asking {
        input,
        out,
        hide,
        asked: 0,
    };
    answers.finished = asking.all(&mut answers, way_in)?.is_some();
    Ok(answers)
}

impl Asking<'_> {
    /// `None`: they stopped.
    fn all(&mut self, answers: &mut Answers, way_in: WayIn) -> Result<Option<()>, String> {
        let agent = Agent::default();
        let name = agent.name();
        let Some(key) = self.key(way_in)? else {
            return Ok(None);
        };
        let paid = if way_in.in_shell || way_in.kept || key.is_some() {
            "are billed to your API key".to_owned()
        } else if way_in.signed_in == Some(true) {
            format!("use {}", agent.plan())
        } else {
            "use the same account".to_owned()
        };
        answers.key = key;

        let settings = &mut answers.settings;
        let shown = match settings.lamplighter {
            Lamplighter::Window => "window",
            Lamplighter::Background => "background",
        };
        let Some(lamplighter) = self.answer(
            "The Lamplighter is the session that keeps Rally itself running.\n\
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

        let Some(teams) = self.answer(
            &format!(
                "How many teams should work at once?\n\
                 Each team is its own {name} session, and all of them {paid}."
            ),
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
        let Some(allow) = self.answer(
            &format!(
                "Agents record their work with `rally` commands, and {name} asks you before each one.\n\
                 May they run the everyday ones without asking? Everything else still asks, such as stopping\n\
                 Rally, changing its setup or answering for you."
            ),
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
        Ok(Some(()))
    }

    /// One hidden prompt, with no question in the open before it: a key would be pasted there.
    /// `Some(None)`: they skipped it.
    fn key(&mut self, way_in: WayIn) -> Result<Option<Option<Key>>, String> {
        let agent = Agent::default();
        let (name, plan) = (agent.name(), agent.plan());
        let mut enter = "no key";
        let question = if way_in.in_shell {
            format!(
                "Your terminal already has an API key set, in {}. {name} uses that one\n\
                 first, so Rally's sessions are billed to it, even if you give another here.\n\
                 To stop that, unset it and type `rally` again.",
                agent.key_variable()
            )
        } else if way_in.kept {
            enter = "keep it";
            format!(
                "Rally already has an API key for {name}, and its sessions are billed to it.\n\
                 To use another, paste it here. {KEPT_IN}"
            )
        } else {
            match way_in.signed_in {
                Some(true) => format!(
                    "You're signed in to {name}, so you don't need an API key.\n\
                     To use a key instead, paste it here. Rally's sessions would then be billed to that key,\n\
                     not {plan}. {KEPT_IN}"
                ),
                Some(false) => format!(
                    "{name} isn't signed in. Paste an API key here, or press Enter to skip and sign in\n\
                     later. Use is billed to that key. {KEPT_IN}"
                ),
                None => format!(
                    "Rally couldn't tell whether {name} is signed in. If it is, you don't need an API key.\n\
                     If not, paste one here. Use is billed to that key. {KEPT_IN}"
                ),
            }
        };
        self.say_question(&question)?;
        loop {
            say(self.out, &format!("Enter = {enter} > "))?;
            let typed = hidden_line(self.input, self.out, self.hide)?;
            let key = match typed.as_deref().map(str::trim) {
                None | Some("q" | "quit") => return Ok(None),
                Some("") => None,
                Some(typed) => match Key::new(typed) {
                    Ok(key) => Some(key),
                    Err(why) => {
                        say(self.out, &format!("That can't be used: {why}.\n"))?;
                        continue;
                    }
                },
            };
            if key.is_some() {
                say(self.out, &format!("{TAKEN}\n"))?;
            }
            say(self.out, "\n")?;
            return Ok(Some(key));
        }
    }

    fn say_question(&mut self, question: &str) -> Result<(), String> {
        self.asked += 1;
        say(
            self.out,
            &format!("{} of {QUESTIONS}. {question}\n", self.asked),
        )
    }

    /// Asks until the answer can be used. An empty line is `default`; q or the end of the input is
    /// `None`.
    fn answer<T>(
        &mut self,
        question: &str,
        default: &str,
        hint: &str,
        read: impl Fn(&str) -> Option<T>,
    ) -> Result<Option<T>, String> {
        self.say_question(question)?;
        loop {
            say(self.out, &format!("Enter = {default} > "))?;
            let mut line = String::new();
            let got = self.input.read_line(&mut line).map_err(cant_read)?;
            let typed = line.trim().to_lowercase();
            if got == 0 || typed == "q" || typed == "quit" {
                return Ok(None);
            }
            let typed = if typed.is_empty() { default } else { &typed };
            if let Some(value) = read(typed) {
                say(self.out, "\n")?;
                return Ok(Some(value));
            }
            say(self.out, &format!("{hint}\n"))?;
        }
    }
}

const CTRL_C: u8 = 3;

/// While it lives, the terminal doesn't show what's typed.
struct Hidden(Option<rustix::termios::Termios>);

impl Hidden {
    fn begin() -> Result<Self, String> {
        let cant = |why| format!("can't hide what you type, so Rally won't ask for a key: {why}");
        let before = tcgetattr(std::io::stdin()).map_err(cant)?;
        let mut now = before.clone();
        // Ctrl+C would end Rally with the terminal still hiding, so here it ends the line instead.
        now.local_modes
            .remove(LocalModes::ECHO | LocalModes::ECHONL | LocalModes::ISIG);
        now.special_codes[SpecialCodeIndex::VEOL] = CTRL_C;
        tcsetattr(std::io::stdin(), OptionalActions::Drain, &now).map_err(cant)?;
        Ok(Self(Some(before)))
    }
}

impl Drop for Hidden {
    fn drop(&mut self) {
        if let Some(before) = &self.0 {
            let _ = tcsetattr(std::io::stdin(), OptionalActions::Drain, before);
        }
    }
}

/// A line that isn't shown. `None`: the input ended, or they pressed Ctrl+C.
fn hidden_line(
    input: &mut dyn BufRead,
    out: &mut dyn Write,
    hide: &dyn Fn() -> Result<Hidden, String>,
) -> Result<Option<String>, String> {
    let mut line = Vec::new();
    {
        let _hidden = hide()?;
        loop {
            let got = input.fill_buf().map_err(cant_read)?;
            let end = got.iter().position(|b| [b'\n', CTRL_C].contains(b));
            let taken = end.map_or(got.len(), |end| end + 1);
            line.extend_from_slice(&got[..taken]);
            input.consume(taken);
            if end.is_some() || taken == 0 {
                break;
            }
        }
    }
    // Their Enter wasn't shown either.
    say(out, "\n")?;
    if line.is_empty() || line.last() == Some(&CTRL_C) {
        return Ok(None);
    }
    Ok(Some(String::from_utf8_lossy(&line).into_owned()))
}

fn cant_read(why: std::io::Error) -> String {
    format!("can't read your answer: {why}")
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

    const SIGNED_IN: WayIn = WayIn {
        signed_in: Some(true),
        kept: false,
        in_shell: false,
    };
    const MADE_UP: &str = "sk-made-up-0123456789";

    fn asked_with(current: Option<Settings>, way_in: WayIn, typed: &str) -> (Answers, String) {
        let mut out = Vec::new();
        let got = ask(current, way_in, &mut typed.as_bytes(), &mut out, &|| {
            Ok(Hidden(None))
        });
        (got.unwrap(), String::from_utf8(out).unwrap())
    }

    /// The settings of someone who answered everything, signed in.
    fn asked(current: Option<Settings>, typed: &str) -> (Settings, String) {
        let (got, out) = asked_with(current, SIGNED_IN, typed);
        assert!(got.finished, "{out}");
        (got.settings, out)
    }

    #[test]
    fn enter_each_time_is_the_defaults_and_grants_nothing() {
        let (got, out) = asked_with(None, SIGNED_IN, "\n\n\n\n");
        assert!(got.finished && got.key.is_none());
        assert_eq!(got.settings, Settings::default());
        assert!(!got.settings.allow_rally_commands);
        assert_eq!(out.matches("Enter = ").count(), QUESTIONS, "{out}");
        assert!(out.contains("4 of 4. ") && out.contains("4 short questions"));
        assert!(out.contains("all of them use your Claude plan"), "{out}");
    }

    #[test]
    fn answers_are_kept_and_an_unusable_one_is_asked_again() {
        let (got, out) = asked(None, "\nattic\nBackground\n0\n13\nsix\n 6 \nmaybe\nY\n");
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
        let (got, out) = asked(Some(current.clone()), "\n\n\n\n");
        assert_eq!(got, current);
        for shown in ["background", "2", "yes"] {
            assert!(out.contains(&format!("Enter = {shown} >")), "{out}");
        }
        // And the permission can be taken back.
        let (got, _) = asked(Some(current), "\n\n\nno\n");
        assert!(!got.allow_rally_commands);
    }

    #[test]
    fn stopping_at_any_question_keeps_the_answers_before_it() {
        for typed in ["q\n", "", "\u{3}", "\nq\n", "\n", "\n\nquit\n", "\n\n\n"] {
            let (got, _) = asked_with(None, SIGNED_IN, typed);
            assert!(!got.finished, "{typed:?}");
        }
        let (got, _) = asked_with(None, SIGNED_IN, "\nbackground\n3\n");
        let settings = got.settings;
        assert_eq!(
            (settings.lamplighter, settings.teams),
            (Lamplighter::Background, 3)
        );
        // They're the next setup's defaults, and nothing Rally would start from.
        let dir = tempfile::tempdir().unwrap();
        let home = Home::at(dir.path().join("r"));
        keep_unfinished(&home, &settings).unwrap();
        assert_eq!(unfinished(&home), Some(settings));
        assert_eq!(Settings::load(&home), Ok(None));
    }

    #[test]
    fn a_key_is_taken_or_skipped_and_never_said_back() {
        let (got, out) = asked_with(None, SIGNED_IN, &format!("a key\n {MADE_UP} \n\n\n\n"));
        assert!(got.finished);
        assert_eq!(got.key.unwrap().reveal(), MADE_UP);
        assert!(!out.contains(MADE_UP) && !out.contains("a key\n"), "{out}");
        assert!(out.contains("That can't be used") && out.contains(TAKEN));
        assert!(out.contains("billed to your API key"), "{out}");
    }

    #[test]
    fn the_key_question_says_how_things_stand() {
        let shut = WayIn {
            signed_in: Some(false),
            ..WayIn::default()
        };
        let kept = WayIn { kept: true, ..shut };
        let in_shell = WayIn {
            in_shell: true,
            ..shut
        };
        assert!(shut.shut());
        for (way_in, says, enter) in [
            (SIGNED_IN, "you don't need an API key", "no key"),
            (shut, "isn't signed in", "no key"),
            (WayIn::default(), "couldn't tell", "no key"),
            (kept, "already has an API key for", "keep it"),
            (in_shell, "in ANTHROPIC_API_KEY", "no key"),
        ] {
            let (_, out) = asked_with(None, way_in, "\n");
            assert!(out.contains(says), "{out}");
            assert!(out.contains(&format!("Enter = {enter} >")), "{out}");
            assert!(way_in == shut || !way_in.shut(), "{way_in:?}");
        }
    }

    /// Runs `check` where each tool is there or not, and the sign-in check prints `auth`.
    fn tools<T>(there: (bool, bool), auth: Option<&str>, check: impl Fn(RunTool) -> T) -> T {
        check(&|name, args| {
            if !(if name == "claude" { there.0 } else { there.1 }) {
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
    fn a_missing_tool_says_what_to_do_and_a_sign_in_is_read() {
        assert_eq!(tools((true, true), None, check_tools), Ok(()));
        let why = tools((false, true), None, check_tools).unwrap_err();
        assert!(why.contains("Install Claude Code from"), "{why}");
        let why = tools((true, false), None, check_tools).unwrap_err();
        assert!(why.contains("needs git"), "{why}");
        for (printed, is) in [
            (Some(r#"{"loggedIn": true}"#), Some(true)),
            (Some(r#"{"loggedIn": false}"#), Some(false)),
            // An older Claude Code, or one that hangs.
            (Some("error: unknown command"), None),
            (Some("{}"), None),
            (None, None),
        ] {
            assert_eq!(tools((true, true), printed, signed_in), is, "{printed:?}");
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
}
