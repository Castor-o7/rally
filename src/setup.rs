//! The first-run questions (RAL-275): the agent (RAL-290), its key, where the Lamplighter runs, how many teams,
//! and whether agents may run the everyday `rally` commands without asking. Enter takes each
//! default. It writes the settings file, and the key's own file (RAL-291), and starts nothing.

use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use rustix::termios::{LocalModes, OptionalActions, SpecialCodeIndex, tcgetattr, tcsetattr};

use crate::agent::{self, Agent, Own, WithoutSignIn};
use crate::home::Home;
use crate::key::{self, Key};
use crate::settings::{MAX_TEAMS, OWN_COMMAND, Place, Role, Settings};
use crate::terminal;

/// How long a tool may take to answer before Rally goes on without its answer.
const TOOL_WAIT: Duration = Duration::from_secs(15);

/// How the agent would be paid for before this setup, as far as Rally can tell.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct WayIn {
    /// Whether the person is signed in to it. `None`: it couldn't be told.
    signed_in: Option<bool>,
    /// Whether it can do without, asked only when it's signed out.
    without: WithoutSignIn,
    /// Whether Rally keeps a key for it.
    kept: bool,
    /// Whether the key it uses before any other is set in the person's shell.
    in_shell: bool,
}

impl WayIn {
    fn now(home: &Home, agent: &Agent) -> Self {
        let signed_in = signed_in(agent, &run_tool);
        Self {
            signed_in,
            without: match signed_in {
                Some(false) => without_sign_in(agent, &run_tool),
                _ => WithoutSignIn::default(),
            },
            kept: agent.takes_key() && key::kept(home, agent.key_name()),
            in_shell: agent
                .key_variable()
                .and_then(std::env::var_os)
                .is_some_and(|key| !key.is_empty()),
        }
    }

    /// Whether the agent surely can't work: `None` is given the benefit of the doubt.
    fn shut(&self) -> bool {
        let without = matches!(self.without, WithoutSignIn::Yes | WithoutSignIn::CantTell);
        self.signed_in == Some(false) && !without && !self.kept && !self.in_shell
    }
}

/// The agent these settings choose. One Rally can't run yet is asked about again.
fn chosen(settings: &Settings) -> Agent {
    settings.agent().unwrap_or_default()
}

/// The agent `command` starts. Its key is asked for next.
fn own(command: &[String]) -> Agent {
    Agent::Own(Own {
        command: command.to_owned(),
        key_variable: None,
        key_name: OWN_COMMAND.to_owned(),
    })
}

/// The list of what Rally can't do with `agent`.
fn cant(agent: &Agent) -> String {
    let gaps = agent.gaps().into_iter();
    let gaps: String = gaps.map(|gap| format!("\x20 - {gap}\n")).collect();
    format!("Rally can't:\n{gaps}\n")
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
    let first = current.is_none();
    let current = current.or_else(|| unfinished(home)).unwrap_or_default();
    check_git(&run_tool)?;
    let answers = ask(
        current,
        &Here {
            runs: &|agent| runs(agent, &run_tool),
            way_in: &|agent| WayIn::now(home, agent),
            git: project_git(&run_tool),
        },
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
    let agent = chosen(&answers.settings);
    if let Some(key) = &answers.key {
        key::save(home, agent.key_name(), key)?;
    } else if matches!(agent, Agent::Own(_)) && answers.settings.agent_key_variable.is_none() {
        // They said it needs none.
        key::remove(home, agent.key_name())?;
    }
    let way_in = WayIn::now(home, &agent);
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
        } else if matches!(agent, Agent::Own(_)) || !agent.takes_key() {
            // It needs none, and `rally setup` is where that's changed.
            "\n"
        } else {
            "To add an API key, type `rally key`.\n"
        },
    )?;
    if way_in.shut() {
        say(&mut out, &no_way_in(&agent, &way_in))?;
        return Ok(None);
    }
    Ok(Some(answers.settings))
}

/// `rally setup --yes`: the defaults, asking nothing, so it never grants a permission. The agents the person chose aren't
/// ours to change back (RAL-359).
pub fn defaults(home: &Home) -> Result<Settings, String> {
    // Settings that can't be read are what this replaces.
    let before = Settings::load(home).ok().flatten().unwrap_or_default();
    let settings = Settings {
        teams_in: Some(Place::Background),
        agent: before.agent,
        agent_command: before.agent_command,
        agent_key_variable: before.agent_key_variable,
        agents: before.agents,
        ..Settings::default()
    };
    settings.save(home)?;
    Ok(settings)
}

/// Refuses to start Rally when the agent isn't signed in and has no key, unless what it's set up to use needs neither:
/// each session would only ask for a sign-in, or fail at its first word.
pub fn check_way_in(home: &Home) -> Result<(), String> {
    let settings = Settings::load(home)?.unwrap_or_default();
    // One that can't be run yet says so as it's started.
    for agent in settings.agents_used().unwrap_or_default() {
        let way_in = WayIn::now(home, &agent);
        if way_in.shut() {
            return Err(no_way_in(&agent, &way_in));
        }
    }
    Ok(())
}

fn no_way_in(agent: &Agent, way_in: &WayIn) -> String {
    if let WithoutSignIn::Lacks(what) = &way_in.without {
        let name = agent.name();
        return format!(
            "{name} can't reach its model yet, so Rally hasn't started. {name} says: {what} Then type `rally`.\n"
        );
    }
    if !agent.takes_key() {
        return format!(
            "{} still needs a way in, so Rally hasn't started. Type `{}` to sign in. Then type `rally`.\n",
            agent.name(),
            agent.program()
        );
    }
    format!(
        "{} still needs a way in, so Rally hasn't started. Type `{}` to sign in, or `rally key` to \
         add a key. Then type `rally`.\n",
        agent.name(),
        agent.program()
    )
}

/// Asks which agent's key is meant, when the roles don't all use one.
fn whose_key(
    mut agents: Vec<(Agent, Vec<Role>)>,
    input: &mut dyn BufRead,
    out: &mut dyn Write,
) -> Result<Option<Agent>, String> {
    let mut menu = "Rally uses more than one agent that takes a key. Whose key?\n".to_owned();
    for (at, (agent, roles)) in agents.iter().enumerate() {
        let roles: Vec<&str> = roles.iter().map(|role| role.said()).collect();
        menu += &format!(
            "  {}  {}, for {}\n",
            at + 1,
            agent.name(),
            roles.join(" and ")
        );
    }
    say(out, &menu)?;
    loop {
        say(out, "Type a number > ")?;
        let mut line = String::new();
        let got = input.read_line(&mut line).map_err(cant_read)?;
        match line.trim() {
            "q" | "quit" => return Ok(None),
            _ if got == 0 => return Ok(None),
            typed => match typed.parse::<usize>() {
                Ok(at) if (1..=agents.len()).contains(&at) => {
                    return Ok(Some(agents.remove(at - 1).0));
                }
                _ => say(
                    out,
                    &format!("Please type a number from 1 to {}.\n", agents.len()),
                )?,
            },
        }
    }
}

/// `rally key`: adds, replaces or removes the key.
pub fn change_key(home: &Home) -> Result<(), String> {
    let settings = Settings::load(home)?.unwrap_or_default();
    let mut out = std::io::stdout();
    let mut input = std::io::stdin().lock();
    let mut with_a_key = settings.with_a_key()?;
    let agent = match with_a_key.len() {
        0 => chosen(&settings),
        1 => with_a_key.remove(0).0,
        _ => match whose_key(with_a_key, &mut input, &mut out)? {
            Some(agent) => agent,
            None => return say(&mut out, "Nothing was changed.\n"),
        },
    };
    if matches!(&agent, Agent::Own(own) if own.key_variable.is_none()) {
        return Err(
            "Rally doesn't know which variable your agent reads its key from. Type `rally setup`, \
             which asks for both"
                .to_owned(),
        );
    }
    let (name, kept_as) = (agent.name(), agent.key_name());
    if !agent.takes_key() {
        return Err(format!(
            "Rally can't give {name} an API key. It uses the account or provider it's set up with"
        ));
    }
    let kept = key::kept(home, kept_as);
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
                 To add one, paste it here. Rally's sessions are then billed to that key.\n{KEPT_IN}\n"
            )
        },
    )?;
    let changed = loop {
        let typed = hidden_line(
            "Enter = leave it as it is > ",
            &mut input,
            &mut out,
            &Hidden::begin,
        )?;
        match typed.as_deref().map(str::trim) {
            None | Some("" | "q") => return say(&mut out, "Nothing was changed.\n"),
            Some("remove") if kept => {
                key::remove(home, kept_as)?;
                break "The key is removed.";
            }
            Some(typed) => match Key::new(typed) {
                Ok(key) => {
                    key::save(home, kept_as, &key)?;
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
        .and_then(|()| crate::access::write_keeping(&path, &text))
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

/// Whether the agent is here to be started.
fn runs(agent: &Agent, run: RunTool) -> bool {
    match agent {
        Agent::Known(_) => matches!(
            run(agent.program(), &["--version"]),
            Ok(Ran::Finished { ok: true, .. })
        ),
        // Not every program knows `--version`, so an unknown one isn't run to find out.
        Agent::Own(_) => terminal::find(agent.program()).is_some(),
    }
}

/// Refuses, saying what to do, when git is missing.
fn check_git(run: RunTool) -> Result<(), String> {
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

fn project_git(run: RunTool) -> Option<PathBuf> {
    match run("git", &["rev-parse", "--git-common-dir"]) {
        Ok(Ran::Finished { ok: true, printed }) => {
            Some(std::env::current_dir().ok()?.join(printed.trim()))
        }
        _ => None,
    }
}

/// Whether the person is signed in to the agent. `None`: it couldn't be told.
fn signed_in(agent: &Agent, run: RunTool) -> Option<bool> {
    let check: Vec<&str> = agent.sign_in_check()?.iter().map(String::as_str).collect();
    match run(agent.program(), &check) {
        Ok(Ran::Finished { ok, printed }) => agent.signed_in(ok, &printed),
        _ => None,
    }
}

/// Whether an agent that's signed out can work as it is.
fn without_sign_in(agent: &Agent, run: RunTool) -> WithoutSignIn {
    let Some(check) = agent.not_needed_check() else {
        return WithoutSignIn::No;
    };
    let check: Vec<&str> = check.iter().map(String::as_str).collect();
    match run(agent.program(), &check) {
        // How it ended isn't looked at: Codex's report ends badly for anything it finds amiss.
        Ok(Ran::Finished { printed, .. }) => agent.without_sign_in(&printed),
        _ => WithoutSignIn::CantTell,
    }
}

/// Whether `agent`, started in `project`, would open with `folder` besides. One that can't say goes without: that beats
/// a session that closes.
pub fn takes_folder(agent: &Agent, project: &Path, folder: &Path) -> bool {
    let Some(check) = agent.folder_check(folder) else {
        return true;
    };
    let mut command = Command::new(agent.program());
    command.args(check).current_dir(project);
    match run_command(&mut command) {
        Ok(Ran::Finished { ok, printed }) => ok && agent.takes_folder(&printed),
        _ => false,
    }
}

fn run_tool(name: &str, args: &[&str]) -> Result<Ran, std::io::Error> {
    run_command(Command::new(name).args(args))
}

fn run_command(command: &mut Command) -> Result<Ran, std::io::Error> {
    let mut child = command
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
    "It's kept in a file only your account can read, and nothing shows as you type.";
const TAKEN: &str = "Key taken. It hasn't been tried yet.";

/// What the questions need to know about this computer.
struct Here<'a> {
    runs: &'a dyn Fn(&Agent) -> bool,
    way_in: &'a dyn Fn(&Agent) -> WayIn,
    /// Git's folder of the project it's typed in, if it's typed in one.
    git: Option<PathBuf>,
}

/// The person at the terminal, and how far through the questions they are.
struct Asking<'a> {
    input: &'a mut dyn BufRead,
    out: &'a mut dyn Write,
    hide: &'a dyn Fn() -> Result<Hidden, String>,
    asked: usize,
    of: usize,
}

const QUESTIONS: usize = 5;
const YES_OR_NO: &str = "Please type yes or no.";

fn yes_or_no(typed: &str) -> Option<bool> {
    match typed {
        "yes" | "y" => Some(true),
        "no" | "n" => Some(false),
        _ => None,
    }
}

/// A number of teams, where they run, or both in either order. What isn't said stays as it is `now`.
fn teams(typed: &str, now: (u8, Place)) -> Option<(u8, Place)> {
    let (mut number, mut place) = (None, None);
    for word in typed.split_whitespace() {
        if let Ok(teams) = word.parse() {
            if number.replace(teams).is_some() || !(1..=MAX_TEAMS).contains(&teams) {
                return None;
            }
        } else if place.replace(Place::typed(word)?).is_some() {
            return None;
        }
    }
    (number.is_some() || place.is_some()).then(|| (number.unwrap_or(now.0), place.unwrap_or(now.1)))
}

/// The questions, in order. Stopping at one keeps the answers to those before it.
fn ask(
    current: Settings,
    here: &Here,
    input: &mut dyn BufRead,
    out: &mut dyn Write,
    hide: &dyn Fn() -> Result<Hidden, String>,
) -> Result<Answers, String> {
    say(
        out,
        "Setting up Rally: five short questions.\n\
         Press Enter to take the answer shown, or type q to stop.\n\n",
    )?;
    let mut answers = Answers {
        settings: current,
        key: None,
        finished: false,
    };
    let mut asking = Asking {
        input,
        out,
        hide,
        asked: 0,
        of: QUESTIONS,
    };
    answers.finished = asking.all(&mut answers, here)?.is_some();
    Ok(answers)
}

impl Asking<'_> {
    /// `None`: they stopped.
    fn all(&mut self, answers: &mut Answers, here: &Here) -> Result<Option<()>, String> {
        let settings = &mut answers.settings;
        let Some(agent) = self.agent(settings, here)? else {
            return Ok(None);
        };
        let limited = settings.agents_used()?.into_iter().find(Agent::has_limits);
        if agent.takes_rules() && limited.is_some() {
            self.of += 1; // Only a role with an agent of its own brings both of the last ones.
        }
        let name = agent.name();
        let way_in = (here.way_in)(&agent);
        let (keyed, signed_in) = (way_in.in_shell || way_in.kept, way_in.signed_in);
        let taken = match agent {
            Agent::Known(_) if !agent.takes_key() => {
                self.say_question(&format!(
                    "Rally can't give {name} an API key. Its sessions use {},\n\
                     so there's nothing to choose here.\n",
                    agent.plan()
                ))?;
                Some(None)
            }
            Agent::Known(_) => self.key(&agent, way_in)?,
            Agent::Own(_) => self.others_key(settings, way_in)?,
        };
        let Some(key) = taken else {
            return Ok(None);
        };
        // The teams' agent, which isn't always the one these questions are about (RAL-360).
        let theirs = settings.agent_of("team-1")?;
        let apart = settings.agents.contains_key(&Role::Teams);
        let (name, keyed, signed_in, new_key) = match apart {
            true => {
                let way_in = (here.way_in)(&theirs);
                let keyed = way_in.in_shell || way_in.kept;
                (theirs.name(), keyed, way_in.signed_in, false)
            }
            false => (name, keyed, signed_in, key.is_some()),
        };
        let each = if apart && matches!(theirs, Agent::Own(_)) {
            format!("session of {name}, and uses whatever account or key it uses")
        } else if !apart && matches!(agent, Agent::Own(_)) {
            "session of your agent, and uses whatever account or key it uses".to_owned()
        } else if keyed || new_key {
            format!("{name} session, and all of them are billed to your API key")
        } else if signed_in == Some(true) || !theirs.takes_key() {
            format!("{name} session, and all of them use {}", theirs.plan())
        } else {
            format!("{name} session, and all of them use the same account")
        };
        answers.key = key;

        let Some(lamplighter) = self.answer(
            "The Watchman is the session you talk to. It splits the work, gives it to the teams and\n\
             checks what they finish.\n\n\
             The Lamplighter is the session that keeps Rally and your computer running well, so\n\
             the teams don't run out of memory or disk space.\n\
             Should it have its own window, or run in the background?",
            settings.lamplighter.word(),
            "Please type window or background.",
            Place::typed,
        )?
        else {
            return Ok(None);
        };
        settings.lamplighter = lamplighter;

        let now = (
            settings.teams,
            settings.teams_in.unwrap_or(Place::Background),
        );
        // The place that isn't shown, so that both are seen.
        let example = match now.1 {
            Place::Window => "3 background",
            Place::Background => "3 window",
        };
        let Some((teams, place)) = self.answer(
            &format!(
                "How many teams should work at once, and where?\n\
                 Each team is its own {each}.\n\
                 Each can have its own window, or they can all run in the background. The Watchman tells\n\
                 you how they're doing, and `rally attach team-1` shows one.\n\
                 Or type a number, a place or both, for example: {example}"
            ),
            &format!("{} {}", now.0, now.1.word()),
            &format!(
                "Please type a number from 1 to {MAX_TEAMS}, window or background, or both, such as: {example}"
            ),
            |typed| teams(typed, now),
        )?
        else {
            return Ok(None);
        };
        settings.teams = teams;
        settings.teams_in = Some(place);

        let ruled = match agent.takes_rules() {
            true => self.rules(settings, name)?,
            false => Some(()),
        };
        if ruled.is_none() {
            return Ok(None);
        }
        if let Some(limited) = limited {
            return self.limits(settings, &limited, here);
        }
        if !agent.takes_rules() {
            self.say_question(
                "Agents record their work with `rally` commands. Whether yours asks you before each one is\n\
                 up to its own settings, so there's nothing to choose here.\n",
            )?;
        }
        Ok(Some(()))
    }

    /// Whether they may run the everyday `rally` commands without asking.
    fn rules(&mut self, settings: &mut Settings, name: &str) -> Result<Option<()>, String> {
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
            YES_OR_NO,
            yes_or_no,
        )?
        else {
            return Ok(None);
        };
        settings.allow_rally_commands = allow;
        Ok(Some(()))
    }

    /// Whether Rally may give the sessions of `agent` the network and git's folders, which it keeps them from. Josh
    /// chose on 2026-12-31 that Enter is yes here, with the effects said (RAL-368).
    fn limits(
        &mut self,
        settings: &mut Settings,
        agent: &Agent,
        here: &Here,
    ) -> Result<Option<()>, String> {
        let name = agent.name();
        let shown = match settings.allow_network_and_git {
            Some(false) => "no",
            _ => "yes",
        };
        let Some(allow) = self.answer(
            &format!(
                "{name} keeps its sessions off the network and stops them from committing. Rally's agents need both.\n\
                 - Network: they record their work with `rally` commands, which use it. {name} can't open it for\n\
                 \x20 `rally` alone, so they could reach the whole internet, not only this computer.\n\
                 - Git: they commit their work. They could then change every branch of the project, `main` included.\n\
                 \x20 An agent that set out to could also make a program run outside {name}'s limits, the next time\n\
                 \x20 you use git in that agent's copy of the project.\n\
                 Even then, {name} asks you each time the Watchman starts teams or merges into your project's folder.\n\n\
                 May Rally give both to the {name} sessions it starts? Your own {name} settings aren't changed."
            ),
            shown,
            YES_OR_NO,
            yes_or_no,
        )?
        else {
            return Ok(None);
        };
        settings.allow_network_and_git = Some(allow);
        if allow && agent.asks_to_trust() {
            // Until then its sandbox is read-only, and it refuses the folders: see `launch::ensure`.
            say(
                self.out,
                &format!(
                    "The first time in a new folder, {name} asks whether you trust it. After you say yes, type\n\
                     `rally stop` and then `rally`, once: only then can the Watchman use git there. A session whose\n\
                     access changes starts a new conversation.\n\n"
                ),
            )?;
        }
        if !allow {
            let git = here.git.clone();
            let git = git.unwrap_or_else(|| "/path/to/your/project/.git".into());
            let mut folders = crate::launch::shared_git_folders(&git);
            let teams = (1..=settings.teams).map(|number| format!("team-{number}"));
            folders.extend(
                teams
                    .chain([crate::launch::WATCHMAN.to_owned()])
                    .map(|who| git.join("worktrees").join(who)),
            );
            let (file, lines) = agent.to_allow(&folders).unwrap_or_default();
            let lines = lines.replace('\n', "\n    ");
            say(
                self.out,
                &format!(
                    "{name}'s limits stay as they are. Until you change them, its sessions can't run `rally` or commit.\n\
                     To allow both yourself, for all your {name} sessions, put this in {file}:\n\n    {lines}\n\n"
                ),
            )?;
        }
        Ok(Some(()))
    }

    /// Which agent, and for another one its command. Kept in `settings` once it can be started.
    fn agent(&mut self, settings: &mut Settings, here: &Here) -> Result<Option<Agent>, String> {
        let known: Vec<Agent> = Agent::all().collect();
        let last = known.len() + 1;
        let mut menu = String::from("Which agent do you use?\n");
        for (at, agent) in known.iter().enumerate() {
            let mark = agent
                .not_ready()
                .map(|(mark, _)| format!(" ({mark})"))
                .unwrap_or_default();
            menu += &format!("\x20 {}  {}{mark}\n", at + 1, agent.name());
        }
        self.say_question(&format!(
            "{menu}\x20 {last}  Another one, started by a command you give"
        ))?;
        let apart: Vec<&str> = settings.agents.keys().map(|role| role.word()).collect();
        if !apart.is_empty() {
            say(
                self.out,
                &format!(
                    "This is for every role but {}, whose own agent is in settings.json and stays as it is.\n",
                    apart.join(" and ")
                ),
            )?;
        }
        let now = known
            .iter()
            .position(|agent| agent.key_name() == settings.agent);
        let shown = now.map_or(last, |at| at + 1).to_string();
        let choice = loop {
            say(self.out, &format!("Enter = {shown} > "))?;
            let Some(typed) = self.line()? else {
                return Ok(None);
            };
            let typed = if typed.is_empty() { &shown } else { &typed };
            match typed.parse() {
                Ok(at) if at == last => break OWN_COMMAND.to_owned(),
                Ok(at) if (1..last).contains(&at) => break known[at - 1].key_name().to_owned(),
                _ => say(
                    self.out,
                    &format!("Please type a number from 1 to {last}.\n"),
                )?,
            }
        };
        say(self.out, "\n")?;
        if let Some(agent) = Agent::known(&choice) {
            if !(here.runs)(&agent) {
                return Err(format!(
                    "`{}` doesn't run here. Install {} from {}, then type `rally` to carry on.",
                    agent.program(),
                    agent.name(),
                    agent.install_from().unwrap_or_default()
                ));
            }
            if let Some((_, why)) = agent.not_ready() {
                say(self.out, &format!("{}\n", why.trim()))?;
            }
            if !agent.gaps().is_empty() {
                say(self.out, &cant(&agent))?;
            }
            if let Some(first) = agent.first_time() {
                say(self.out, &format!("{}\n\n", first.trim()))?;
            }
            settings.agent = choice;
            return Ok(Some(agent));
        }

        say(
            self.out,
            "What command starts it? Put {start} where it takes its first message, and Rally fills it in.\n\
             For example: my-agent --prompt {start}\n",
        )?;
        let now = agent::as_typed(&settings.agent_command);
        let command = loop {
            say(
                self.out,
                &if now.is_empty() {
                    "> ".to_owned()
                } else {
                    format!("Enter = {now} > ")
                },
            )?;
            let Some(typed) = self.line()? else {
                return Ok(None);
            };
            match agent::words(if typed.is_empty() { &now } else { &typed }) {
                Err(why) => say(self.out, &format!("That can't be used: {why}.\n"))?,
                Ok(words) if words.first().is_none_or(String::is_empty) => {
                    say(self.out, "Please type the command you'd start it with.\n")?;
                }
                Ok(words) if (here.runs)(&own(&words)) => break words,
                Ok(words) => say(
                    self.out,
                    &format!(
                        "`{}` doesn't run here. Check the spelling, or install it first.\n",
                        words[0]
                    ),
                )?,
            }
        };
        say(
            self.out,
            "\nWith this agent, Rally can:\n\
             \x20 - open a session for the Watchman, the Lamplighter and each team\n\
             \x20 - record their work and show it on the dashboard\n",
        )?;
        say(self.out, &cant(&own(&command)))?;
        if !command
            .iter()
            .skip(1)
            .any(|word| word.contains(agent::START))
        {
            say(
                self.out,
                "Your command has no {start}. Rally can't give it its first message, so each session will\n\
                 wait for you. `rally status` shows the line to paste into each one.\n\n",
            )?;
        }
        settings.agent = choice;
        settings.agent_command = command.clone();
        Ok(Some(own(&command)))
    }

    /// One hidden prompt, with no question in the open before it: a key would be pasted there.
    /// `Some(None)`: they skipped it.
    fn key(&mut self, agent: &Agent, way_in: WayIn) -> Result<Option<Option<Key>>, String> {
        let (name, plan) = (agent.name(), agent.plan());
        let mut enter = "no key";
        let question = if way_in.in_shell {
            format!(
                "Your terminal already has an API key set, in {}. {name} uses that one\n\
                 first, so Rally's sessions are billed to it, even if you give another here.\n\
                 To stop that, unset it and type `rally` again.",
                agent.key_variable().unwrap_or_default()
            )
        } else if way_in.kept {
            enter = "keep it";
            format!(
                "Rally already has an API key for {name}, and its sessions are billed to it.\n\
                 To use another, paste it here.\n{KEPT_IN}"
            )
        } else {
            match way_in.signed_in {
                Some(true) => format!(
                    "You're signed in to {name}, so you don't need an API key.\n\
                     To use a key instead, paste it here. Rally's sessions would then be billed to that key,\n\
                     not {plan}.\n{KEPT_IN}"
                ),
                Some(false) => format!(
                    "{name} isn't signed in. Paste an API key here, or press Enter to skip and sign in\n\
                     later. Use is billed to that key.\n{KEPT_IN}"
                ),
                None => format!(
                    "Rally couldn't tell whether {name} is signed in. If it is, you don't need an API key.\n\
                     If not, paste one here. Use is billed to that key.\n{KEPT_IN}"
                ),
            }
        };
        self.say_question(&question)?;
        self.hidden_key(enter)
    }

    /// For another agent: which variable it reads, asked in the open, and then the key, hidden.
    fn others_key(
        &mut self,
        settings: &mut Settings,
        way_in: WayIn,
    ) -> Result<Option<Option<Key>>, String> {
        self.say_question(
            "Does your agent need an API key from Rally?\n\
             If so, type the name of the variable it reads, not the key itself. Its documentation gives\n\
             the name.",
        )?;
        let variable = loop {
            let now = settings.agent_key_variable.clone();
            let shown = now.as_deref().unwrap_or("no, it doesn't");
            say(self.out, &format!("Enter = {shown} > "))?;
            let mut line = String::new();
            let got = self.input.read_line(&mut line).map_err(cant_read)?;
            match line.trim() {
                _ if got == 0 => return Ok(None),
                "q" | "quit" => return Ok(None),
                "" => break now,
                "no" => break None,
                // Capitals only, as these names are: a key would hardly pass.
                name if name.starts_with(|c: char| c.is_ascii_uppercase() || c == '_')
                    && name
                        .chars()
                        .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_') =>
                {
                    break Some(name.to_owned());
                }
                _ => say(
                    self.out,
                    "That isn't a variable's name. If it was your key, it has shown on this screen.\n",
                )?,
            }
        };
        settings.agent_key_variable = variable;
        let Some(variable) = &settings.agent_key_variable else {
            say(self.out, "\n")?;
            return Ok(Some(None));
        };
        say(
            self.out,
            &format!(
                "\nPaste the key for {variable}.\n{KEPT_IN}\nCommands your agent runs can see this key too.\n"
            ),
        )?;
        self.hidden_key(if way_in.kept {
            "keep the one it has"
        } else {
            "no key"
        })
    }

    fn hidden_key(&mut self, enter: &str) -> Result<Option<Option<Key>>, String> {
        loop {
            let typed = hidden_line(
                &format!("Enter = {enter} > "),
                self.input,
                self.out,
                self.hide,
            )?;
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

    /// What they typed, trimmed. `None`: they stopped.
    fn line(&mut self) -> Result<Option<String>, String> {
        let mut line = String::new();
        let got = self.input.read_line(&mut line).map_err(cant_read)?;
        let typed = line.trim();
        Ok((got != 0 && !matches!(typed, "q" | "quit")).then(|| typed.to_owned()))
    }

    fn say_question(&mut self, question: &str) -> Result<(), String> {
        self.asked += 1;
        say(
            self.out,
            &format!("{} of {}. {question}\n", self.asked, self.of),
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
    prompt: &str,
    input: &mut dyn BufRead,
    out: &mut dyn Write,
    hide: &dyn Fn() -> Result<Hidden, String>,
) -> Result<Option<String>, String> {
    let mut line = Vec::new();
    {
        // Hidden before it's asked for: a key pasted the moment the prompt is there would show.
        let _hidden = hide()?;
        say(out, prompt)?;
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
        without: WithoutSignIn::No,
        kept: false,
        in_shell: false,
    };
    const MADE_UP: &str = "sk-made-up-0123456789";

    fn asked_with(current: Option<Settings>, way_in: WayIn, typed: &str) -> (Answers, String) {
        let mut out = Vec::new();
        let got = ask(
            current.unwrap_or_default(),
            &Here {
                runs: &|agent| agent.program() != "missing",
                way_in: &|_| way_in.clone(),
                git: Some("/p/app/.git".into()),
            },
            &mut typed.as_bytes(),
            &mut out,
            &|| Ok(Hidden(None)),
        );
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
        let (got, out) = asked_with(None, SIGNED_IN, "\n\n\n\n\n");
        assert!(got.finished && got.key.is_none());
        let teams_in = Some(Place::Background);
        assert_eq!(
            got.settings,
            Settings {
                teams_in,
                ..Settings::default()
            }
        );
        assert!(!got.settings.allow_rally_commands);
        assert_eq!(out.matches("Enter = ").count(), QUESTIONS, "{out}");
        assert!(out.contains("5 of 5. ") && out.contains("five short questions"));
        assert!(out.contains("all of them use your Claude plan"), "{out}");
    }

    #[test]
    fn answers_are_kept_and_an_unusable_one_is_asked_again() {
        let (got, out) = asked(None, "\n\nattic\nBackground\n0\n13\nsix\n 6 \nmaybe\nY\n");
        assert_eq!(
            (got.lamplighter, got.teams, got.allow_rally_commands),
            (Place::Background, 6, true)
        );
        assert_eq!(out.matches("Please type a number from 1 to 12").count(), 3);
        assert_eq!(out.matches("Please type").count(), 5, "{out}");
    }

    /// RAL-330: how many teams and where they run is one question, and either half may be left out.
    #[test]
    fn where_the_teams_run_is_answered_with_how_many() {
        use Place::{Background, Window};
        for (typed, wanted) in [
            ("", (4, Background)),
            ("6", (6, Background)),
            ("window", (4, Window)),
            ("3 background", (3, Background)),
            ("b 2", (2, Background)),
            ("2 windows", (2, Window)),
        ] {
            let (got, _) = asked(None, &format!("\n\n\n{typed}\n\n"));
            assert_eq!(
                (got.teams, got.teams_in),
                (wanted.0, Some(wanted.1)),
                "{typed}"
            );
        }
        for wrong in ["0 window", "3 4", "window background", "3 attic", "13 b"] {
            let (_, out) = asked(None, &format!("\n\n\n{wrong}\n\n\n"));
            assert!(out.contains("both, such as: 3 window"), "{wrong}: {out}");
            assert!(out.contains("or both, for example: 3 window\n"), "{out}");
        }
        // Someone who set Rally up with 0.1.0 has said nothing yet.
        let old: Settings = serde_json::from_str(r#"{"version": 1, "teams": 4}"#).unwrap();
        assert_eq!(old.teams_in, None);
    }

    #[test]
    fn asked_again_enter_keeps_every_current_answer_and_field() {
        let mut current = Settings {
            lamplighter: Place::Background,
            teams: 2,
            teams_in: Some(Place::Background),
            terminal: "kitty".to_owned(),
            allow_rally_commands: true,
            ..Settings::default()
        };
        current.other.insert("later".to_owned(), 1.into());
        let (got, out) = asked(Some(current.clone()), "\n\n\n\n\n");
        assert_eq!(got, current);
        for shown in ["background", "2 background", "yes"] {
            assert!(out.contains(&format!("Enter = {shown} >")), "{out}");
        }
        // And the permission can be taken back.
        let (got, _) = asked(Some(current), "\n\n\n\nno\n");
        assert!(!got.allow_rally_commands);
    }

    #[test]
    fn stopping_at_any_question_keeps_the_answers_before_it() {
        for typed in [
            "q\n",
            "",
            "\n",
            "\n\u{3}",
            "\nq\n",
            "\n\nq\n",
            "\n\n\nquit\n",
            "\n\n\n\n",
            "3\n",
            "3\nq\n",
        ] {
            let (got, _) = asked_with(None, SIGNED_IN, typed);
            assert!(!got.finished, "{typed:?}");
        }
        let (got, _) = asked_with(None, SIGNED_IN, "\n\nbackground\n3\n");
        let settings = got.settings;
        assert_eq!(
            (settings.lamplighter, settings.teams),
            (Place::Background, 3)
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
        let (got, out) = asked_with(None, SIGNED_IN, &format!("\na key\n {MADE_UP} \n\n\n\n"));
        assert!(got.finished);
        assert_eq!(got.key.unwrap().reveal(), MADE_UP);
        assert!(!out.contains(MADE_UP) && !out.contains("a key\n"), "{out}");
        assert!(out.contains("That can't be used") && out.contains(TAKEN));
        assert!(out.contains("billed to your API key"), "{out}");
    }

    #[test]
    fn typing_is_hidden_before_the_key_is_asked_for() {
        use std::cell::Cell;
        /// Notes whether typing was hidden when each prompt was shown.
        struct Shown<'a>(&'a Cell<bool>, Vec<(String, bool)>);
        impl Write for Shown<'_> {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.1
                    .push((String::from_utf8_lossy(bytes).into(), self.0.get()));
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let hidden = Cell::new(false);
        let mut out = Shown(&hidden, Vec::new());
        let hide = || {
            hidden.set(true);
            Ok(Hidden(None))
        };
        hidden_line("paste it > ", &mut &b"sk\n"[..], &mut out, &hide).unwrap();
        assert_eq!(out.1[0], ("paste it > ".to_owned(), true));
    }

    #[test]
    fn the_key_question_says_how_things_stand() {
        let shut = WayIn {
            signed_in: Some(false),
            ..WayIn::default()
        };
        let kept = WayIn {
            kept: true,
            ..shut.clone()
        };
        let in_shell = WayIn {
            in_shell: true,
            ..shut.clone()
        };
        assert!(shut.shut());
        for (way_in, says, enter) in [
            (SIGNED_IN, "you don't need an API key", "no key"),
            (shut.clone(), "isn't signed in", "no key"),
            (WayIn::default(), "couldn't tell", "no key"),
            (kept, "already has an API key for", "keep it"),
            (in_shell, "in ANTHROPIC_API_KEY", "no key"),
        ] {
            let (_, out) = asked_with(None, way_in.clone(), "\n\n");
            assert!(out.contains(says), "{out}");
            assert!(out.contains(&format!("Enter = {enter} >")), "{out}");
            assert!(way_in == shut || !way_in.shut(), "{way_in:?}");
        }
    }

    #[test]
    fn another_agent_says_which_variable_its_key_goes_in() {
        let other = Settings {
            agent: OWN_COMMAND.to_owned(),
            agent_command: vec!["my-agent".to_owned()],
            teams_in: Some(Place::Background),
            ..Settings::default()
        };
        let asked = |current: &Settings, typed: &str| {
            asked_with(Some(current.clone()), WayIn::default(), typed)
        };
        let (got, out) = asked(&other, &format!("\n\n{MADE_UP}\nMY_KEY\n{MADE_UP}\n\n\n"));
        assert!(got.finished && out.contains("it has shown on this screen"));
        assert!(!out.contains(MADE_UP), "{out}");
        assert_eq!(got.key.unwrap().reveal(), MADE_UP);
        let chose = got.settings;
        assert_eq!(chose.agent_key_variable.as_deref(), Some("MY_KEY"));
        // Asked again, Enter keeps it and `no` ends it.
        let (got, _) = asked(&chose, "\n\n\n\n\n\n");
        assert!(got.finished && got.settings == chose);
        let (got, _) = asked(&chose, "\n\nno\n\n\n");
        assert!(got.finished && got.settings == other);
    }

    #[test]
    fn the_agent_is_claude_code_or_a_command_that_runs() {
        let typed = "x\n4\n3\n\nmissing -x\nmy-agent 'a b\nMy-Agent -m \"a b\"\n\n\n\n";
        let (got, out) = asked_with(None, WayIn::default(), typed);
        assert!(got.finished && got.key.is_none(), "{out}");
        assert_eq!(got.settings.agent, OWN_COMMAND);
        assert_eq!(got.settings.agent_command, ["My-Agent", "-m", "a b"]);
        for says in [
            "Codex (doesn't work yet)",
            "Please type the command",
            "`missing` doesn't run here. Check the spelling",
            "a quote in it is never closed",
            "Rally can't:",
            "`rally status` shows the line to paste",
            "nothing to choose here",
        ] {
            assert_eq!(out.matches(says).count(), 1, "{says}: {out}");
        }
        assert_eq!(
            out.matches("Please type a number from 1 to 3.").count(),
            2,
            "{out}"
        );
        // Asked again, Enter keeps it, and 1 goes back to Claude Code with the command remembered.
        let (again, out) = asked_with(Some(got.settings.clone()), WayIn::default(), "\n\n\n\n\n");
        assert!(again.finished && again.settings == got.settings, "{out}");
        assert!(out.contains("Enter = My-Agent -m \"a b\" > "), "{out}");
        let (back, _) = asked_with(Some(got.settings), SIGNED_IN, "1\n\n\n\n\n");
        assert_eq!(back.settings.agent(), Ok(Agent::default()));

        let with_start = "3\nmy-agent {start}\n\n\n\n";
        let (_, out) = asked_with(None, WayIn::default(), with_start);
        assert!(!out.contains("has no {start}"), "{out}");
    }

    /// RAL-348: it can be chosen, and what isn't known or doesn't work is said before it is used.
    #[test]
    fn codex_is_offered_as_not_working_yet() {
        // It has no key to ask for, and its limits in place of rules for commands.
        let (got, out) = asked_with(None, SIGNED_IN, "2\n\n\n\n");
        assert!(got.finished && got.key.is_none(), "{out}");
        assert_eq!(got.settings.agent, "codex");
        assert!(!got.settings.allow_rally_commands);
        for says in [
            "Codex starts, but it can't finish a story yet: its sandbox blocks `rally` commands",
            "Rally can't:\n  - wake it.",
            "type /hooks to do it later",
            "2 of 5. Rally can't give Codex an API key.",
            "Its sessions use the account or provider Codex is set up with,",
            "Codex session, and all of them use the account or provider Codex is set up with",
            "5 of 5. Codex keeps its sessions off the network",
            "not only this computer.",
            "An agent that set out to could also make a program run outside Codex's limits,",
            "Even then, Codex asks you each time the Watchman starts teams or merges into your project's folder.",
            "May Rally give both to the Codex sessions it starts?",
        ] {
            assert_eq!(out.matches(says).count(), 1, "{says}: {out}");
        }
        let (again, _) = asked_with(Some(got.settings.clone()), SIGNED_IN, "\n\n\n\n");
        assert_eq!(again.settings, got.settings, "Enter keeps it");
        let codex = Agent::known("codex").unwrap();
        assert!(!no_way_in(&codex, &WayIn::default()).contains("rally key"));
        for (exit, there) in [("0", true), ("1", false)] {
            let run = |_: &str, _: &[&str]| {
                Ok(Ran::Finished {
                    ok: exit == "0",
                    printed: String::new(),
                })
            };
            assert_eq!(signed_in(&codex, &run), Some(there));
        }
    }

    /// RAL-368: Enter is yes, stopping there answers nothing, and a no stays one and says how to do it by hand.
    #[test]
    fn codex_s_limits_are_asked_about() {
        let allowed = |settings: &Settings| settings.allow_network_and_git;
        let ask = |now: Option<Settings>, typed: &str| asked_with(now, SIGNED_IN, typed);
        let (yes, out) = ask(None, "2\n\n\n\n");
        assert_eq!(allowed(&yes.settings), Some(true));
        assert!(!out.contains("limits stay as they are"), "{out}");
        let once = "The first time in a new folder, Codex asks whether you trust it. After you say yes, type\n\
             `rally stop` and then `rally`, once: only then can the Watchman use git there. A session whose\n\
             access changes starts a new conversation.\n";
        assert!(out.contains(once), "{out}");
        for typed in ["2\n\n\nq\n", "2\n\n\n"] {
            let (stopped, _) = ask(None, typed);
            assert!(!stopped.finished);
            assert_eq!(allowed(&stopped.settings), None);
        }
        let (no, out) = ask(None, "2\n\n2\nperhaps\nno\n");
        assert_eq!(allowed(&no.settings), Some(false));
        let shown = "its sessions can't run `rally` or commit.\n\
             To allow both yourself, for all your Codex sessions, put this in ~/.codex/config.toml:\n\n    \
             [sandbox_workspace_write]\n    network_access = true\n    writable_roots = [\n      \
             \"/p/app/.git/objects\",\n      \"/p/app/.git/refs\",\n      \"/p/app/.git/logs\",\n      \
             \"/p/app/.git/worktrees/team-1\",\n      \"/p/app/.git/worktrees/team-2\",\n      \
             \"/p/app/.git/worktrees/watchman\",\n    ]\n";
        assert!(out.contains(shown), "{out}");
        assert!(!out.contains(once), "{out}");
        let (still, out) = ask(Some(no.settings), "\n\n\n\n");
        assert_eq!(allowed(&still.settings), Some(false), "Enter keeps a no");
        assert!(out.contains("Enter = no > "), "{out}");

        // Claude Code has none, unless a role has an agent of its own that does.
        let (claude, out) = ask(None, "\n\n\n\n\n");
        assert_eq!(allowed(&claude.settings), None);
        assert!(!out.contains("keeps its sessions off"), "{out}");
        let text = r#"{"agent": "claude", "agents": {"teams": {"agent": "codex"}}}"#;
        let (both, out) = ask(Some(serde_json::from_str(text).unwrap()), "\n\n\n\n\n\n");
        assert_eq!(allowed(&both.settings), Some(true));
        assert!(
            out.contains("5 of 6. Agents record") && out.contains("6 of 6. Codex keeps"),
            "{out}"
        );
    }

    /// RAL-363: what the real Codex 0.180.0 printed, signed out, cut to what's read.
    #[test]
    fn a_signed_out_codex_says_whether_it_needs_to_be() {
        let codex = Agent::known("codex").unwrap();
        let report = |status: &str, needs: Option<&str>, missing: Option<&str>| {
            let mut details = serde_json::json!({"auth storage mode": "File"});
            if let Some(needs) = needs {
                details["model provider requires OpenAI auth"] = needs.into();
            }
            let auth =
                serde_json::json!({"status": status, "details": details, "remediation": missing});
            serde_json::json!({"schemaVersion": 1, "checks": {"auth.credentials": auth}})
                .to_string()
        };
        let sign_in = "Run codex login or provide an API key through a supported auth env var.";
        let set = "Set MINE_KEY for the active model provider.";
        let lacks = WithoutSignIn::Lacks(set.to_owned());
        for (what, printed, says, shut) in [
            (
                "nothing set up",
                report("fail", None, Some(sign_in)),
                WithoutSignIn::No,
                true,
            ),
            // Codex then shows its sign-in screen, whatever this status says.
            (
                "only OPENAI_API_KEY",
                report("ok", None, None),
                WithoutSignIn::No,
                true,
            ),
            (
                "Ollama",
                report("ok", Some("false"), None),
                WithoutSignIn::Yes,
                false,
            ),
            (
                "a provider without its key",
                report("fail", Some("false"), Some(set)),
                lacks,
                true,
            ),
            (
                "no reason",
                report("fail", Some("false"), None),
                WithoutSignIn::CantTell,
                false,
            ),
            (
                "another report",
                "{\"checks\": []}".to_owned(),
                WithoutSignIn::CantTell,
                false,
            ),
            ("no report", String::new(), WithoutSignIn::CantTell, false),
        ] {
            // It ends badly for anything amiss, so that says nothing.
            let run = |name: &str, args: &[&str]| {
                assert_eq!((name, args), ("codex", &["doctor", "--json"][..]));
                let printed = printed.clone();
                Ok(Ran::Finished { ok: false, printed })
            };
            let way_in = WayIn {
                signed_in: Some(false),
                without: without_sign_in(&codex, &run),
                ..WayIn::default()
            };
            assert_eq!((&way_in.without, way_in.shut()), (&says, shut), "{what}");
            if let WithoutSignIn::Lacks(_) = says {
                assert_eq!(
                    no_way_in(&codex, &way_in),
                    "Codex can't reach its model yet, so Rally hasn't started. Codex says: Set MINE_KEY for the active \
                     model provider. Then type `rally`.\n"
                );
            }
        }
        let silent = |_: &str, _: &[&str]| Ok(Ran::NoAnswer);
        assert_eq!(without_sign_in(&codex, &silent), WithoutSignIn::CantTell);
        let never = |_: &str, _: &[&str]| panic!("Claude Code's file has no such check");
        assert_eq!(
            without_sign_in(&Agent::default(), &never),
            WithoutSignIn::No
        );
    }

    #[test]
    fn a_role_s_own_agent_is_said_and_kept() {
        let text = r#"{"agents": {"teams": {"agent": "other", "command": ["x"]}}}"#;
        let current: Settings = serde_json::from_str(text).unwrap();
        let (got, out) = asked(Some(current.clone()), "\n\n\n\n\n");
        assert_eq!(got.agents, current.agents);
        assert!(out.contains("every role but teams,"), "{out}");
        assert!(
            out.contains("Each team is its own session of x, and uses whatever"),
            "{out}"
        );
        assert!(!out.contains("your Claude plan.\nEach can"), "{out}");
        // The other way round, the teams alone are on the Claude plan.
        let text = r#"{"agent": "codex", "agents": {"teams": {"agent": "claude"}}}"#;
        let (_, out) = asked(Some(serde_json::from_str(text).unwrap()), "\n\n\n\n\n");
        assert!(
            out.contains("Claude Code session, and all of them use your Claude plan"),
            "{out}"
        );
        assert!(!asked(None, "\n\n\n\n\n").1.contains("every role but"));
    }

    #[test]
    fn a_missing_claude_code_ends_setup_with_where_to_get_it() {
        let got = ask(
            Settings::default(),
            &Here {
                runs: &|_| false,
                way_in: &|_| SIGNED_IN,
                git: None,
            },
            &mut "\n".as_bytes(),
            &mut Vec::new(),
            &|| Ok(Hidden(None)),
        );
        let why = got.err().unwrap();
        assert!(why.contains("Install Claude Code from https://"), "{why}");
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
        let claude = |run: RunTool| runs(&Agent::default(), run);
        assert!(tools((true, true), None, claude) && !tools((false, true), None, claude));
        assert_eq!(tools((true, true), None, check_git), Ok(()));
        let why = tools((true, false), None, check_git).unwrap_err();
        assert!(why.contains("needs git"), "{why}");
        for (printed, is) in [
            (Some(r#"{"loggedIn": true}"#), Some(true)),
            (Some(r#"{"loggedIn": false}"#), Some(false)),
            // An older Claude Code, or one that hangs.
            (Some("error: unknown command"), None),
            (Some("{}"), None),
            (None, None),
        ] {
            assert_eq!(
                tools((true, true), printed, |run| signed_in(
                    &Agent::default(),
                    run
                )),
                is,
                "{printed:?}"
            );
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
        let wanted = Settings {
            teams_in: Some(Place::Background),
            ..Settings::default()
        };
        assert_eq!(defaults(&home).unwrap(), wanted);
        assert_eq!(Settings::load(&home).unwrap(), Some(wanted));
    }

    /// RAL-359: nor is an agent the person chose changed back to ours.
    #[test]
    fn yes_keeps_the_agents_that_were_chosen() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home::at(dir.path().join("r"));
        let text = r#"{"agent": "other", "agent_command": ["mine", "-x"], "agent_key_variable": "MINE", "teams": 7,
            "agents": {"teams": {"agent": "other", "command": ["theirs"], "key_variable": "THEIRS"}}}"#;
        let given: Settings = serde_json::from_str(text).unwrap();
        given.save(&home).unwrap();
        let wanted = Settings {
            teams: Settings::default().teams,
            teams_in: Some(Place::Background),
            ..given
        };
        assert_eq!(defaults(&home).unwrap(), wanted);
        assert_eq!(Settings::load(&home).unwrap(), Some(wanted));
        // Settings that can't be read are what it's there to replace.
        std::fs::write(home.settings_file(), "{").unwrap();
        assert!(defaults(&home).is_ok());
    }

    #[test]
    fn a_key_is_for_the_agent_that_was_picked() {
        let settings: Settings = serde_json::from_str(
            r#"{"agent": "codex", "agents": {"watchman": {"agent": "claude"},
                "teams": {"agent": "other", "command": ["theirs"], "key_variable": "THEIRS"}}}"#,
        )
        .unwrap();
        let ask = |typed: &str| {
            let mut out = Vec::new();
            let agents = settings.with_a_key().unwrap();
            let agent = whose_key(agents, &mut typed.as_bytes(), &mut out).unwrap();
            let agent = agent.map(|agent| agent.key_name().to_owned());
            (agent, String::from_utf8(out).unwrap())
        };
        let (agent, out) = ask("\n3\n2\n");
        assert_eq!(agent.as_deref(), Some("other-teams"));
        assert!(
            out.contains("  1  Claude Code, for the Watchman\n  2  theirs, for the teams\n"),
            "{out}"
        );
        assert_eq!(
            out.matches("Please type a number from 1 to 2.").count(),
            2,
            "{out}"
        );
        assert_eq!(ask("1\n").0.as_deref(), Some("claude"));
        assert_eq!((ask("q\n").0, ask("").0), (None, None));
        let one = Settings::default().with_a_key().unwrap();
        assert_eq!(
            (one.len(), one[0].1.len()),
            (1, 3),
            "one agent for all is asked nothing"
        );
    }
}
