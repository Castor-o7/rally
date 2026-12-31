//! Rally's own background parts (RAL-274): a private Postgres, the service, the viewer and Marshal, all under
//! one folder in the person's home, with nothing for them to set up.
//!
//! - **Private.** Postgres listens on no port, only on a socket in a folder that's 0700. The others listen on
//!   free loopback ports, chosen once and kept, so two Rallies on one machine never meet.
//! - **One of each.** [`start`] holds a lock, finds what's running and starts only what isn't. A process counts as
//!   ours only if its number *and* its start time are the ones written down, since numbers are reused.
//! - **Nothing leaks in.** The parts are started without the caller's `RALLY_`, `MARSHAL_`, `MYKO_` and `PG`
//!   variables, so a shell set up for another Rally can't point these at its database or its Marshal.
//! - **They outlive the terminal**, and need neither root nor systemd.

use std::collections::BTreeMap;
use std::net::{Ipv4Addr, TcpListener};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::access::{Pairing, StateDir, write_private};
use crate::agent::{Agent, Files, Marshal};
use crate::home::{HOME_ENV, Home};
use crate::launch::WATCHMAN;
use crate::own_marshal::{self, CONFIG_ENV, OwnMarshal};
use crate::settings::Settings;
use crate::{backup, client, view};

/// The names `rally restart` takes, in the order they start.
pub const NAMES: [&str; 7] = [
    "database", "messages", "service", "viewer", "digest", "checks", "backups",
];
/// Rally works without these for a while, so one that fails doesn't stop a start. [`health`] says so.
const HELPERS: [&str; 3] = ["digest", "checks", "backups"];

/// How long a part may take to answer. The first start of the service makes its tables.
const ANSWER: Duration = Duration::from_secs(60);
const HELPER_ANSWER: Duration = Duration::from_secs(10);
/// Writes stop when the disk has less than this. The service's own default, 5 GiB, suits a shared host.
const MIN_FREE_BYTES: u64 = 512 * 1024 * 1024;
/// macOS allows 104 bytes for a socket's path, its ending zero included; Linux 108.
const SOCKET_PATH_LIMIT: usize = 103;
/// The viewer's credential, and the one for the person's own commands. No agent can take either.
const VIEWER: &str = "viewer";
pub const PERSON: &str = "you";
/// The digest looks every 10 seconds, and waits longer after a failure.
const DIGEST_LATE: Duration = Duration::from_secs(120);
const CHECKED_FOR: Duration = Duration::from_secs(60);
/// How many days' backups are kept.
const BACKUPS: usize = 7;
const DAY_MS: i64 = 24 * 60 * 60 * 1000;
/// For a program that looks for a token by itself: Rally's own reads ours from its file. The variable comes before
/// everything else, so with this a token of the person's own Marshal is never sent to ours.
const NOT_A_TOKEN: &str = "none";
/// A Marshal that 0.1.0 started takes messages from anyone on this computer. The agents that were opened with it
/// can't use one that asks for a token, so it's left as it is until they're closed with it.
pub const OPEN_MARSHAL: &str = "Rally's messages were started by an older Rally, and other accounts on this \
                                computer can use them. Your agents go on as before, and nothing is lost. To close \
                                that off: `rally stop`, then `rally`";
const SOCKET_NAME: &str = ".s.PGSQL.5432";
/// Marshal's own default, and not a line for each connection: Rally's parts make several a minute. A web page
/// reaching for Marshal is a warning, and still said.
const MARSHAL_LOG: &str = "info,myko_server::ws_timing=warn,myko_server::ws_handler=warn,\
                           myko_server::mem_probe=warn,myko::server::report_cache_stats=warn,\
                           myko::search::search_stats=warn,daemon::conn_log=warn";
/// A log longer than this is moved to `<part>.log.1` (RAL-323), so each part keeps at most about twice this.
const LOG_BYTES: u64 = 5 * 1024 * 1024;

/// The programs the parts run.
#[derive(Clone, Debug, Default)]
pub struct Programs {
    pub rally: PathBuf,
    /// The folder holding `postgres`, `initdb` and `pg_ctl`.
    pub postgres: PathBuf,
    pub marshal_daemon: PathBuf,
    pub marshal_shim: PathBuf,
}

impl Programs {
    /// The ones that came with this `rally`, in `lib/rally` beside its `bin`, else, for a build from source, the
    /// ones on `PATH`. `RALLY_POSTGRES_BIN` and `RALLY_MARSHAL_BIN` name other folders.
    pub fn find() -> Result<Self, String> {
        let rally = std::env::current_exe()
            .and_then(|exe| exe.canonicalize())
            .map_err(|e| format!("can't tell where the rally program is: {e}"))?;
        let shipped = rally
            .parent()
            .and_then(Path::parent)
            .map(|dir| dir.join("lib/rally"));
        let find = |setting: &str, shipped_in: &str, program: &str, what: &str| {
            if let Some(dir) = std::env::var_os(setting).filter(|dir| !dir.is_empty()) {
                let dir = PathBuf::from(dir);
                return if dir.join(program).is_file() {
                    Ok(dir)
                } else {
                    Err(format!(
                        "{setting} is {}, and there's no {program} there",
                        dir.display()
                    ))
                };
            }
            let own = shipped.iter().map(|dir| dir.join(shipped_in));
            let path = std::env::var_os("PATH").unwrap_or_default();
            own.chain(std::env::split_paths(&path))
                .find(|dir| dir.join(program).is_file())
                .ok_or_else(|| {
                    format!(
                        "{what} is missing: Rally's download brings it, so install that again. If you built Rally \
                         yourself, put {program} on your PATH"
                    )
                })
        };
        let marshal = find("RALLY_MARSHAL_BIN", "marshal", "marshal-daemon", "Marshal")?;
        let shim = find(
            "RALLY_MARSHAL_BIN",
            "marshal",
            "marshal-shim",
            "Marshal's marshal-shim",
        )?;
        Ok(Self {
            rally,
            postgres: find("RALLY_POSTGRES_BIN", "postgres/bin", "initdb", "Postgres")?,
            marshal_daemon: marshal.join("marshal-daemon"),
            marshal_shim: shim.join("marshal-shim"),
        })
    }
}

/// How one part is doing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PartHealth {
    pub name: String,
    pub ok: bool,
    /// A sentence for a person.
    pub detail: String,
    /// For the dashboard, when it hasn't simply stopped: what's wrong and what to do, with no path in it.
    pub shown: Option<[&'static str; 2]>,
    /// For the dashboard, when it runs and what it sends does nothing, since the agent can't take it (RAL-345).
    pub unsent: Option<[&'static str; 2]>,
}

/// What [`start`] left running.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Parts {
    /// The viewer's address, such as `http://127.0.0.1:41873/`.
    pub viewer: Option<String>,
    /// The pairing that writes. The viewer's own is beside it.
    pub pairing: PathBuf,
    /// The parts this call started. The rest were already running.
    pub started: Vec<&'static str>,
    /// What the person should read, a sentence each.
    pub notes: Vec<String>,
}

/// What one agent needs to reach this Rally and this Marshal.
#[derive(Clone, Debug, Default)]
pub struct Wiring {
    pub env: Vec<(String, String)>,
    /// Variables the session must be started without. `RALLY_DB`, left from a hand-made setup, would send every
    /// command past the service.
    pub unset: Vec<String>,
    pub files: Files,
}

/// A process we started: its number, when it started, and which program it runs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Process {
    pid: u32,
    started: String,
    program: String,
}

/// `backups.json`: how the last look went.
#[derive(Serialize, Deserialize)]
struct LastBackup {
    failed: Option<String>,
}

/// `parts.json`: what's written down between runs.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct Written {
    version: u32,
    /// The Postgres major version that made the data.
    postgres_major: Option<u32>,
    socket_dir: Option<PathBuf>,
    /// When the digest was last started, so that a look from before a stop isn't taken for its health.
    digest_started_ms: Option<i64>,
    /// The loopback port of each listener, kept so that running agents still find it after a restart.
    ports: BTreeMap<String, u16>,
    processes: BTreeMap<String, Process>,
    /// Whether the messages part was started to ask for a token. 0.1.0 wrote nothing here.
    messages_ask: bool,
    /// What the person should read about this start. Never written.
    #[serde(skip)]
    notes: Vec<String>,
}

/// Refuses root, whose database Postgres won't run.
pub fn not_as_root() -> Result<(), String> {
    if rustix::process::geteuid().is_root() {
        return Err(
            "Rally can't run as root, because its database refuses to. Run it as your own user, without sudo".into(),
        );
    }
    Ok(())
}

/// Starts what isn't running, and returns once every part answers. Safe to repeat.
pub fn start(home: &Home) -> Result<Parts, String> {
    Set::new(home, &Programs::find()?).start()
}

/// The pairing for the person's own commands. There once [`start`] has run.
pub fn person_pairing(home: &Home) -> PathBuf {
    Set::new(home, &Programs::default()).pairing()
}

/// The Rally that `rally` started whose pairings `config` is among. `None`: a pairing made by hand, which has
/// parts of its own.
pub fn home_of(config: &Path) -> Option<Home> {
    let config = std::path::absolute(config).ok()?;
    let pairings = config.parent()?;
    let parts = pairings.parent()?;
    let home = Home::at(parts.parent()?);
    if pairings != Set::new(&home, &Programs::default()).pairings() {
        return None;
    }
    let started = parts.join("parts.json").exists();
    (started || Home::from_env().is_ok_and(|named| named == home)).then_some(home)
}

/// How each part is, quickly, starting nothing.
pub fn health(home: &Home) -> Vec<PartHealth> {
    Set::new(home, &Programs::default()).health()
}

/// Refuses while a Marshal that 0.1.0 started, which asks for no token, still runs.
pub fn no_open_marshal(home: &Home) -> Result<(), String> {
    let programs = Programs::default();
    let set = Set::new(home, &programs);
    set.not_an_open_marshal(&set.read()?)
}

/// Stops only what [`start`] started. Every record stays.
pub fn stop(home: &Home) -> Result<(), String> {
    Set::new(home, &Programs::default()).stop()
}

/// Puts the ledger back as it was in a backup, or, without one, gives the backups there are.
pub fn restore(home: &Home, from: Option<&str>) -> Result<String, String> {
    if !home.root().is_dir() {
        return Err(format!(
            "Rally hasn't been used here yet: there's no {}",
            home.root().display()
        ));
    }
    match from {
        Some(from) => Set::new(home, &Programs::find()?).restore(from),
        None => Ok(Set::new(home, &Programs::default()).backups_said()),
    }
}

/// Ends one part of [`NAMES`] and starts it again, with whatever needs it.
pub fn restart(home: &Home, part: Option<&str>) -> Result<(), String> {
    let part = part.ok_or_else(|| {
        format!(
            "say which part, such as `rally restart viewer`: they are {}",
            NAMES.join(", ")
        )
    })?;
    let programs = Programs::find()?;
    let set = Set::new(home, &programs);
    // It would start them all, with no agent to use them (RAL-313).
    if NAMES.contains(&part) && !set.up()? {
        return Err("Rally isn't running. Type `rally` to start it.".to_owned());
    }
    set.restart(part)
}

/// Whether any of Rally's background parts runs, besides the viewer.
pub fn up(home: &Home) -> Result<bool, String> {
    Set::new(home, &Programs::default()).up()
}

/// The `backups` part: backs the ledger up whenever the newest backup is a day old, and keeps the logs small. Runs
/// until it's stopped.
pub fn keep_backups(home: &Home) -> Result<(), String> {
    let programs = Programs::default();
    let set = Set::new(home, &programs);
    let mut before = None;
    let mut logs_before = Ok(());
    loop {
        let logs = keep_logs_small(&set.logs, LOG_BYTES);
        if logs != logs_before
            && let Err(why) = &logs
        {
            println!("{} {why}", now_ms());
        }
        logs_before = logs;
        // Asked every minute, not slept through, so a laptop that was closed catches up when it's opened.
        let due = set
            .newest_backup()
            .is_none_or(|(_, at)| now_ms() - at >= DAY_MS);
        let failed = if due { set.back_up().err() } else { None };
        if failed != before {
            println!("{} {}", now_ms(), failed.as_deref().unwrap_or("backed up"));
        }
        write_whole(
            &set.dir.join("backups.json"),
            &LastBackup {
                failed: failed.clone(),
            },
        )?;
        before = failed;
        std::thread::sleep(Duration::from_secs(60));
    }
}

/// For the agent called `who`: `watchman`, `lamplighter` or `team-1`.
pub fn wiring(home: &Home, who: &str) -> Result<Wiring, String> {
    let settings = Settings::load(home)?.unwrap_or_default();
    Set::new(home, &Programs::find()?).wiring(
        &settings.agent_of(who)?,
        who,
        settings.allow_rally_commands,
    )
}

/// The parts of one Rally: its folder, and the programs to run.
pub struct Set<'a> {
    root: PathBuf,
    dir: PathBuf,
    logs: PathBuf,
    programs: &'a Programs,
}

impl<'a> Set<'a> {
    /// The parts of the Rally at `home`. Makes nothing.
    pub fn new(home: &Home, programs: &'a Programs) -> Self {
        let root = home.root();
        Self {
            root: root.to_owned(),
            dir: root.join("parts"),
            logs: root.join("logs"),
            programs,
        }
    }

    fn may_start(&self) -> Result<(), String> {
        not_as_root()?;
        for dir in [
            &self.dir,
            &self.logs,
            &self.pairings(),
            &self.dir.join("agents"),
        ] {
            private_dir(dir)?;
        }
        Ok(())
    }

    /// Starts what isn't running and returns once everything answers. Safe to repeat, and from two terminals at
    /// once.
    pub fn start(&self) -> Result<Parts, String> {
        self.may_start()?;
        let _lock = self.lock()?;
        let mut written = self.read()?;
        let started = self.bring_up(&mut written, &NAMES)?;
        self.check_ledger()?;
        Ok(Parts {
            viewer: Some(format!("http://{}/", address(&written, "viewer")?)),
            pairing: self.pairing(),
            started,
            notes: written.notes,
        })
    }

    fn marshal(&self) -> OwnMarshal {
        OwnMarshal::of(&Home::at(&self.root))
    }

    /// Refuses while a Marshal that 0.1.0 started still runs.
    fn not_an_open_marshal(&self, written: &Written) -> Result<(), String> {
        if !written.messages_ask && written.processes.get("messages").is_some_and(alive) {
            return Err(OPEN_MARSHAL.to_owned());
        }
        Ok(())
    }

    /// Refuses while a Marshal runs that the open sessions can use and this Rally can't: one that 0.1.0 started,
    /// or one whose token has changed or can't be read. Starting another would leave those sessions unheard.
    fn no_marshal_to_lose(&self, written: &Written) -> Result<(), String> {
        self.not_an_open_marshal(written)?;
        if !written.processes.get("messages").is_some_and(alive) {
            return Ok(());
        }
        match self.marshal().takes_hooks(&address(written, "hooks")?) {
            Err(why) if own_marshal::shown(&why).is_some() => Err(why),
            _ => Ok(()),
        }
    }

    /// Starts those of `names` that aren't running, and gives them.
    fn bring_up(
        &self,
        written: &mut Written,
        names: &[&'static str],
    ) -> Result<Vec<&'static str>, String> {
        self.no_marshal_to_lose(written)?;
        let mut started = Vec::new();
        for &name in names {
            if self.running(written, name)? {
                continue;
            }
            if name == "messages" && self.marshal().has_token() {
                self.marshal().token()?;
            }
            self.end(written, name)?;
            let ports = written.ports.clone();
            match name {
                "database" => self.start_database(written)?,
                "messages" => self.on_a_free_port(written, name, Self::start_messages)?,
                "service" => self.on_a_free_port(written, name, Self::start_service)?,
                "viewer" => self.on_a_free_port(written, name, Self::start_viewer)?,
                "digest" => self.start_digest(written)?,
                "checks" => self.start_checks(written)?,
                _ => self.start_backups(written)?,
            }
            started.push(name);
            // Another program had taken its port. The parts after it were told the old one, and are started again.
            if written.ports != ports {
                let after = NAMES.iter().skip_while(|part| **part != name).skip(1);
                for part in after {
                    self.end(written, part)?;
                }
            }
        }
        Ok(started)
    }

    /// Starts a part that listens. Its port was free when it was chosen, but another program can take it before the
    /// part does (RAL-325). Then the part is started again, and [`Set::choose_port`] says on which port.
    fn on_a_free_port(
        &self,
        written: &mut Written,
        name: &str,
        start: fn(&Self, &mut Written) -> Result<(), String>,
    ) -> Result<(), String> {
        for _ in 0..2 {
            match start(self, written) {
                Err(why) if port_taken(&why) => self.end(written, name)?,
                done => return done,
            }
        }
        start(self, written)
    }

    /// Keeps a listener's port while it's free, and else takes another, unless agents are running that were told
    /// the one it has.
    fn choose_port(&self, written: &mut Written, listener: &str) -> Result<(), String> {
        let kept = written.ports.get(listener).copied();
        choose_port(written, listener)?;
        // The service's address is in each agent's pairing, which is written again when it moves.
        if let Some(port) = kept
            && written.ports.get(listener) != Some(&port)
            && ["messages", "hooks"].contains(&listener)
            && crate::launch::agents_run(&Home::at(&self.root))
        {
            written.ports.insert(listener.to_owned(), port);
            return Err(format!(
                "another program has taken port {port}, which your running agents use for their messages. Close that \
                 program and type `rally`. Or type `rally stop` and then `rally`: the agents start again with \
                 another port, and carry on where they were"
            ));
        }
        Ok(())
    }

    /// Ends the parts, the database last. Only processes [`Set::start`] started. All data stays.
    pub fn stop(&self) -> Result<(), String> {
        if !self.dir.is_dir() {
            return Ok(());
        }
        let _lock = self.lock()?;
        let mut written = self.read()?;
        // Its own process first, so that two never write there at once.
        self.end(&mut written, "backups")?;
        let backed_up = if written.processes.get("service").is_some_and(alive) {
            self.back_up().map(|_| ())
        } else {
            Ok(())
        };
        for name in NAMES.iter().rev() {
            self.end(&mut written, name)?;
        }
        self.end_strays()?;
        backed_up.map_err(|why| {
            format!(
                "Rally is stopped, and its records are kept, but they couldn't be backed up: {why}"
            )
        })
    }

    /// Ends one part and starts it again, with whatever needs it.
    pub fn restart(&self, part: &str) -> Result<(), String> {
        if !NAMES.contains(&part) {
            return Err(format!(
                "there's no part called {part}: they are {}",
                NAMES.join(", ")
            ));
        }
        {
            private_dir(&self.dir)?;
            let _lock = self.lock()?;
            let mut written = self.read()?;
            self.no_marshal_to_lose(&written)?;
            // Marshal and the service keep connections to the database, so they start again with it.
            let ended: &[&str] = if part == "database" {
                &["digest", "service", "messages", "database"]
            } else {
                &[part]
            };
            for name in ended {
                self.end(&mut written, name)?;
            }
        }
        for note in self.start()?.notes {
            eprintln!("{note}");
        }
        Ok(())
    }

    /// Whether Rally is up, going by the parts besides the viewer.
    pub fn up(&self) -> Result<bool, String> {
        let written = self.read()?;
        Ok(written
            .processes
            .iter()
            .any(|(name, process)| name != "viewer" && alive(process)))
    }

    /// For `rally view` (RAL-306): Rally's own viewer, with these settings, started again as a part if it has to be.
    /// Gives the settings it runs with, and what was done.
    pub fn dashboard(
        &self,
        given: &view::Settings,
        again: bool,
    ) -> Result<(view::Settings, Vec<String>), String> {
        let _lock = self.lock()?;
        let mut written = self.read()?;
        let (kept_in, run_in) = (
            self.pairings().join(view::SETTINGS_FILE),
            self.pairings().join(view::RUN_FILE),
        );
        let saved: view::Settings = view::read_json(&kept_in)?.unwrap_or_default();
        let settings = saved.merged(given);
        let answers = written.processes.get("viewer").is_some_and(alive)
            && self.ask(&written, "viewer").is_ok();
        let why = if again {
            Some("you asked to restart it".to_owned())
        } else if !answers {
            Some("it wasn't running".to_owned())
        } else {
            let build = view::build_id(crate::COMMIT, &self.programs.rally)?;
            view::read_json(&run_in)?.and_then(|run| view::why_restart(&run, &build, &settings))
        };
        let Some(why) = why else {
            return Ok((settings, Vec::new()));
        };
        if let Err(why) = self.not_an_open_marshal(&written) {
            // The one that runs still works. A new one couldn't reach that Marshal.
            return if answers && !again {
                Ok((saved, vec![why]))
            } else {
                Err(why)
            };
        }
        self.end(&mut written, "viewer")?;
        if settings == saved {
            self.on_a_free_port(&mut written, "viewer", Self::start_viewer)?;
        } else {
            // Tried first, and remembered only if the viewer starts with them.
            if let Err(why) = self.run_viewer(&mut written, &settings) {
                self.end(&mut written, "viewer")?;
                self.on_a_free_port(&mut written, "viewer", Self::start_viewer)?;
                return Err(format!(
                    "the dashboard can't start with that, so it goes on without it: {why}"
                ));
            }
            write_whole(&kept_in, &settings)?;
        }
        let settings = view::read_json(&kept_in)?.unwrap_or_default();
        let mut notes = vec![format!("started the viewer again: {why}")];
        notes.append(&mut written.notes);
        Ok((settings, notes))
    }

    /// Ends viewers of this Rally that no start wrote down: `rally view` in 0.1.0 could leave one. Gives how many.
    pub fn end_strays(&self) -> Result<usize, String> {
        let ours = self.read()?.processes.get("viewer").map(|p| p.pid);
        let pairings = self.pairings();
        let mut ended = 0;
        for pid in view::find(|args| view::reads_from(args, &pairings)) {
            let Some(started) = started_at(pid).filter(|_| Some(pid) != ours) else {
                continue;
            };
            let stray = Process {
                pid,
                started,
                program: String::new(),
            };
            send(&stray, rustix::process::Signal::TERM);
            if !gone_within(&stray, Duration::from_secs(10)) {
                send(&stray, rustix::process::Signal::KILL);
            }
            if !gone_within(&stray, Duration::from_secs(2)) {
                return Err(format!("a viewer (process {pid}) didn't stop"));
            }
            ended += 1;
        }
        Ok(ended)
    }

    /// Whether each part answers. Starts and changes nothing.
    pub fn health(&self) -> Vec<PartHealth> {
        let written = self.read();
        NAMES
            .iter()
            .map(|name| {
                let answer = written.as_ref().map_err(Clone::clone).and_then(|written| {
                    if !written.processes.get(*name).is_some_and(alive) {
                        return Err("not running".to_owned());
                    }
                    let answer = self.ask(written, name)?;
                    if *name == "service" && !self.ledger_checked_lately()? {
                        return Ok(format!(
                            "{answer}; asked too often to check its records again just now"
                        ));
                    }
                    Ok(answer)
                });
                let home = Home::at(&self.root);
                // Only of one that runs: the launcher's own records are looked for in a folder it makes.
                let unsent = match *name {
                    _ if answer.is_err() => None,
                    "digest" => crate::launch::unsent(&home, WATCHMAN).map(|why| {
                        let detail = format!(
                            "the Watchman's {why}. Ask the Watchman yourself to look at what's new"
                        );
                        (detail, UNSENT)
                    }),
                    "checks" => crate::checks::unsent(&home),
                    _ => None,
                };
                let (answer, unsent) = match unsent {
                    Some((detail, shown)) => (Ok(detail), Some(shown)),
                    None => (answer, None),
                };
                PartHealth {
                    name: (*name).to_owned(),
                    ok: answer.is_ok(),
                    unsent,
                    shown: answer
                        .as_ref()
                        .err()
                        .and_then(|why| own_marshal::shown(why)),
                    detail: answer.unwrap_or_else(|why| why),
                }
            })
            .collect()
    }

    /// Writes the files for one agent, and gives what its session must be started with.
    pub fn wiring(
        &self,
        agent: &Agent,
        who: &str,
        allow_rally_commands: bool,
    ) -> Result<Wiring, String> {
        let plain = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-';
        if who.is_empty() || !who.chars().all(plain) {
            return Err(format!(
                "{who:?} can't be an agent's name: use a-z, 0-9 and -"
            ));
        }
        if [crate::store::RALLY_ITSELF, VIEWER, PERSON].contains(&who) {
            return Err(format!(
                "{who} is a name Rally uses itself, so no agent can have it"
            ));
        }
        let written = self.read()?;
        self.not_an_open_marshal(&written)?;
        let service = address(&written, "service")?;
        // Without it the agent would hear nothing.
        self.marshal().token()?;
        // A pairing each: the service limits how fast one may write, so agents sharing one would hold each other
        // up.
        let pairing = self.agent_pairing(who);
        let state = StateDir::open(&self.dir.join("ledger")).map_err(|e| e.to_string())?;
        {
            let _lock = self.lock()?;
            pair(&state, who, Pairs::Writer, &service, &pairing)?;
        }
        let daemon = messages_at(&written)?;
        let hooks_at = format!("https://{}", address(&written, "hooks")?);
        let shim = self.programs.marshal_shim.display().to_string();

        let dir = self.dir.join("agents");
        private_dir(&dir)?;
        let marshal = Marshal {
            shim: &shim,
            hooks: &hooks_at,
        };
        let files = agent.write_files(
            &Home::at(&self.root),
            &self.programs.rally,
            &dir,
            who,
            &marshal,
            allow_rally_commands,
        )?;

        let bin = self.programs.rally.parent().unwrap_or(Path::new("/"));
        let path = std::env::var_os("PATH").unwrap_or_default();
        let path = std::env::join_paths(
            std::iter::once(bin.to_owned()).chain(std::env::split_paths(&path)),
        )
        .map_err(|e| format!("can't add {} to PATH: {e}", bin.display()))?;
        let env = [
            (HOME_ENV, self.root.display().to_string()),
            ("RALLY_CONFIG", pairing.display().to_string()),
            ("RALLY_NAME", who.to_owned()),
            ("RALLY_TEAM", who.to_owned()),
            ("RALLY_MARSHAL_ADDRESS", daemon.clone()),
            (CONFIG_ENV, self.marshal().config().display().to_string()),
            // Hooks the person already has read these too, so in this session they don't reach their own Marshal.
            // The token itself never goes here: these are on tmux's command line.
            ("MARSHAL_BASE_URL", hooks_at),
            ("MARSHAL_DAEMON_ADDRESS", daemon),
            ("MARSHAL_TOKEN", NOT_A_TOKEN.to_owned()),
            ("PATH", path.to_string_lossy().into_owned()),
        ];
        let mut unset = vec!["RALLY_DB".to_owned(), "RALLY_HEAD_FILE".to_owned()];
        unset.extend(
            std::env::vars_os()
                .filter_map(|(name, _)| name.into_string().ok())
                .filter(|name| inherited_from_another(name)),
        );
        unset.retain(|name| env.iter().all(|(set, _)| set != name));
        unset.sort();
        unset.dedup();
        Ok(Wiring {
            unset,
            env: env.map(|(name, value)| (name.to_owned(), value)).into(),
            files,
        })
    }

    fn pairings(&self) -> PathBuf {
        self.dir.join("pairing")
    }

    fn pairing(&self) -> PathBuf {
        self.pairings().join("client.json")
    }

    /// Beside the person's own, so that `rally view` finds the one viewer whoever types it.
    fn agent_pairing(&self, who: &str) -> PathBuf {
        self.pairings().join(format!("agent-{who}.json"))
    }

    /// The agents paired so far, and their pairings.
    fn agents(&self) -> Vec<(String, PathBuf)> {
        let Ok(entries) = std::fs::read_dir(self.pairings()) else {
            return Vec::new();
        };
        entries
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name().into_string().ok()?;
                let who = name.strip_prefix("agent-")?.strip_suffix(".json")?;
                Some((who.to_owned(), entry.path()))
            })
            .collect()
    }

    fn data(&self) -> PathBuf {
        self.dir.join("postgres")
    }

    fn log(&self, name: &str) -> PathBuf {
        self.logs.join(format!("{name}.log"))
    }

    fn lock(&self) -> Result<std::fs::File, String> {
        let path = self.dir.join("lock");
        let said = |e| format!("can't lock {}: {e}", path.display());
        let file = std::fs::File::create(&path).map_err(said)?;
        file.lock().map_err(said)?;
        Ok(file)
    }

    fn read(&self) -> Result<Written, String> {
        Ok(view::read_json(&self.dir.join("parts.json"))?.unwrap_or_default())
    }

    fn write(&self, written: &mut Written) -> Result<(), String> {
        written.version = 1;
        write_whole(&self.dir.join("parts.json"), written)
    }

    /// Which program a part runs, so that a newer Rally replaces an older one's parts. Where it is, its size and
    /// its time, since this is asked at every start and hashing a program is slow.
    fn program(&self, name: &str) -> Result<String, String> {
        let file = match name {
            "database" => self.programs.postgres.join("postgres"),
            "messages" => self.programs.marshal_daemon.clone(),
            _ => self.programs.rally.clone(),
        };
        let meta =
            std::fs::metadata(&file).map_err(|e| format!("can't read {}: {e}", file.display()))?;
        Ok(format!(
            "{} {} {}.{}",
            file.display(),
            meta.len(),
            meta.mtime(),
            meta.mtime_nsec()
        ))
    }

    /// Whether a part is ours, runs the program we'd start, and answers.
    fn running(&self, written: &Written, name: &str) -> Result<bool, String> {
        let program = self.program(name)?;
        Ok(written
            .processes
            .get(name)
            .is_some_and(|process| process.program == program && alive(process))
            && (HELPERS.contains(&name) || self.ask(written, name).is_ok()))
    }

    /// Asks a part something only it could answer.
    fn ask(&self, written: &Written, name: &str) -> Result<String, String> {
        match name {
            "database" => {
                self.database(written, "postgres")?;
                Ok("answers on its private socket".into())
            }
            "messages" => {
                self.not_an_open_marshal(written)?;
                let marshal = self.marshal();
                marshal.takes_hooks(&address(written, "hooks")?)?;
                marshal.takes_messages(&address(written, "messages")?)?;
                Ok(format!("answers at {}", address(written, "messages")?))
            }
            "service" => {
                let pairing = read_pairing(&self.pairing())?;
                let reply =
                    client::request_for(&pairing, "GET", "/v1/whoami", Duration::from_secs(5))
                        .map_err(|e| {
                            format!("the service doesn't answer at {}: {e}", pairing.address)
                        })?;
                if reply.status == 200 {
                    Ok(format!("answers at {}", pairing.address))
                } else {
                    Err(format!(
                        "the service at {} answered {}",
                        pairing.address, reply.status
                    ))
                }
            }
            "backups" => {
                let last: LastBackup = view::read_json(&self.dir.join("backups.json"))?
                    .ok_or("hasn't looked at the ledger yet")?;
                let newest = self.newest_backup();
                let age = newest.as_ref().map(|(dir, at)| {
                    let hours = (now_ms() - at).max(0) / 3_600_000;
                    let ago = if hours == 0 {
                        "less than an hour".to_owned()
                    } else {
                        format!("{hours} hours")
                    };
                    format!("the newest was made {ago} ago, in {}", dir.display())
                });
                match (last.failed, age) {
                    (Some(why), age) => Err(format!(
                        "{why}; {}",
                        age.unwrap_or("there's none yet".to_owned())
                    )),
                    (None, Some(age)) => Ok(age),
                    (None, None) => Ok("nothing to back up yet".into()),
                }
            }
            "checks" => crate::checks::health(&Home::at(&self.root), now_ms()),
            "digest" => {
                let kept: Option<serde_json::Value> =
                    view::read_json(&self.pairings().join("digest.json"))?;
                let last = kept
                    .iter()
                    .filter_map(|kept| kept[WATCHMAN]["last_pass_ms"].as_i64())
                    .next();
                digest_health(last, written.digest_started_ms, now_ms())
                    .map_err(|why| format!("{why}; see {}", self.log("digest").display()))
            }
            _ => {
                let at = address(written, "viewer")?;
                if view::answering(&at) {
                    Ok(format!("answers at http://{at}/"))
                } else {
                    Err(format!("nothing answers at {at}"))
                }
            }
        }
    }

    /// [`Set::check_ledger`], unless this process saw it pass within [`CHECKED_FOR`]: the check reads every record,
    /// and the viewer asks for health often. After one that failed it's always asked again, so a restore shows at
    /// once.
    fn ledger_checked_lately(&self) -> Result<bool, String> {
        let lately =
            matches!(checked().get(&self.root), Some((at, Ok(()))) if at.elapsed() < CHECKED_FOR);
        if lately {
            Ok(true)
        } else {
            self.check_ledger()
        }
    }

    /// Has the service check its ledger, and remembers what it found. `false`: it was asked too often to check
    /// again, and this process knows of nothing wrong.
    fn check_ledger(&self) -> Result<bool, String> {
        remember(&self.root, self.ask_ledger())
    }

    fn ask_ledger(&self) -> Asked {
        let pairing = read_pairing(&self.pairing())?;
        let reply = client::request_for(&pairing, "GET", "/v1/check", ANSWER)
            .map_err(|e| format!("the service couldn't check the ledger: {e}"))?;
        found(reply.status, &reply.body)
    }

    /// Ends a part if it's one we started, and forgets its process. Its port is kept.
    fn end(&self, written: &mut Written, name: &str) -> Result<(), String> {
        let Some(process) = written.processes.get(name).cloned() else {
            return Ok(());
        };
        if alive(&process) {
            // INT is Postgres's fast stop: it ends sessions and writes everything out. Never KILL it, which would
            // leave it to repair itself at the next start.
            let signal = if name == "database" {
                rustix::process::Signal::INT
            } else {
                rustix::process::Signal::TERM
            };
            send(&process, signal);
            let limit = Duration::from_secs(if name == "database" { 60 } else { 10 });
            if !gone_within(&process, limit) && name != "database" {
                send(&process, rustix::process::Signal::KILL);
            }
            if !gone_within(&process, Duration::from_secs(2)) {
                return Err(format!(
                    "the {name} (process {}) didn't stop; see {}",
                    process.pid,
                    self.log(name).display()
                ));
            }
        }
        written.processes.remove(name);
        if name == "viewer" {
            let _ = std::fs::remove_file(self.pairings().join(view::RUN_FILE));
        }
        self.write(written)
    }

    /// Starts `command` on its own, with its output added to its log, and writes down its process.
    fn launch(
        &self,
        written: &mut Written,
        name: &str,
        command: &mut Command,
    ) -> Result<(), String> {
        let path = self.log(name);
        let said = |e: std::io::Error| format!("can't write {}: {e}", path.display());
        let out = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(said)?;
        let from = out.metadata().map_err(said)?.len();
        let err = out.try_clone().map_err(said)?;
        let mut child = clean(command)
            .stdin(Stdio::null())
            .stdout(out)
            .stderr(err)
            // A process group of its own, so closing this terminal, or Ctrl-C in it, doesn't end it.
            .process_group(0)
            .spawn()
            .map_err(|e| format!("can't start the {name}: {e}"))?;
        let started = started_at(child.id()).unwrap_or_default();
        written.processes.insert(
            name.to_owned(),
            Process {
                pid: child.id(),
                started,
                program: self.program(name)?,
            },
        );
        self.write(written)?;
        let deadline = Instant::now()
            + if HELPERS.contains(&name) {
                HELPER_ANSWER
            } else {
                ANSWER
            };
        loop {
            if let Ok(Some(status)) = child.try_wait() {
                written.processes.remove(name);
                self.write(written)?;
                if HELPERS.contains(&name) {
                    return Ok(());
                }
                return Err(format!(
                    "the {name} stopped as it started ({status}). {}",
                    tail(&path, from)
                ));
            }
            let why = match self.ask(written, name) {
                // Another program on its port may answer too, while the part is still finding that it can't (RAL-325).
                Ok(_) if says_it_listens(name, &since(&path, from)) => return Ok(()),
                Ok(_) => "it hasn't said that it listens".to_owned(),
                Err(why) => why,
            };
            if Instant::now() > deadline {
                if HELPERS.contains(&name) {
                    return Ok(());
                }
                return Err(format!(
                    "the {name} didn't answer within {} seconds ({why}). {}",
                    ANSWER.as_secs(),
                    tail(&path, from)
                ));
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn start_database(&self, written: &mut Written) -> Result<(), String> {
        let data = self.data();
        let postgres = self.programs.postgres.join("postgres");
        let ours = major_of(&postgres)?;
        match std::fs::read_to_string(data.join("PG_VERSION")) {
            Ok(text) if text.trim() == ours.to_string() => {}
            Ok(text) => {
                return Err(format!(
                    "Rally's data in {} was made by Postgres {}, and this Rally brings Postgres {ours}, which can't \
                     read it. Nothing was changed. Use the Rally you had before",
                    data.display(),
                    text.trim()
                ));
            }
            Err(_) if data.exists() => {
                return Err(format!(
                    "{} is there but isn't a database Rally can read. Nothing was changed",
                    data.display()
                ));
            }
            // Data that was made and is gone isn't a first start.
            Err(_) if written.postgres_major.is_some() => {
                return Err(format!(
                    "Rally's database was in {} and is gone. Nothing was changed. Put it back, or, to start with \
                     nothing, move {} away",
                    data.display(),
                    self.dir.display()
                ));
            }
            Err(_) => self.make_database(&data)?,
        }
        written.postgres_major = Some(ours);
        let sockets = socket_dir(&self.dir)?;
        // Written each time, since the folder may have moved. Kept out of the command line, which can't hold every
        // path.
        write_text(
            &data.join("rally.conf"),
            &format!(
                "listen_addresses = ''\nunix_socket_directories = '{}'\nunix_socket_permissions = 0700\nport = 5432\n\
                 max_connections = 40\nshared_buffers = 32MB\n",
                sockets.display()
            ),
        )?;
        written.socket_dir = Some(sockets);
        self.write(written)?;
        let mut command = Command::new(&postgres);
        command.arg("-D").arg(&data);
        self.launch(written, "database", &mut command)?;
        for name in ["rally", "marshal"] {
            let mut db = self.database(written, "postgres")?;
            let there = db
                .query_opt("SELECT 1 FROM pg_database WHERE datname = $1", &[&name])
                .map_err(|e| format!("can't read the database: {e}"))?;
            if there.is_none() {
                db.batch_execute(&format!("CREATE DATABASE {name}"))
                    .map_err(|e| format!("can't make the {name} database: {e}"))?;
            }
        }
        Ok(())
    }

    /// Makes the database beside where it goes and moves it there whole, so a start cut short leaves nothing that
    /// looks like one.
    fn make_database(&self, data: &Path) -> Result<(), String> {
        let new = self.dir.join("postgres.new");
        if new.exists() {
            std::fs::remove_dir_all(&new)
                .map_err(|e| format!("can't clear {}: {e}", new.display()))?;
        }
        let out = clean(&mut Command::new(self.programs.postgres.join("initdb")))
            .arg("-D")
            .arg(&new)
            // Anyone who can reach the socket may connect: its folder is private to this account.
            .args(["-U", "rally", "-A", "trust", "-E", "UTF8", "--no-locale"])
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("can't run initdb: {e}"))?;
        let _ = std::fs::write(
            self.log("database-setup"),
            [&out.stdout[..], &out.stderr[..]].concat(),
        );
        if !out.status.success() {
            return Err(format!(
                "can't make Rally's database. {}",
                tail(&self.log("database-setup"), 0)
            ));
        }
        let conf = new.join("postgresql.conf");
        std::fs::read_to_string(&conf)
            .and_then(|text| std::fs::write(&conf, format!("{text}\ninclude 'rally.conf'\n")))
            .and_then(|()| std::fs::rename(&new, data))
            .map_err(|e| format!("can't put Rally's database in {}: {e}", data.display()))
    }

    fn database(&self, written: &Written, name: &str) -> Result<postgres::Client, String> {
        let sockets = written
            .socket_dir
            .as_ref()
            .ok_or("the database hasn't been started yet")?;
        postgres::Config::new()
            .host_path(sockets)
            .user("rally")
            .dbname(name)
            .connect_timeout(Duration::from_secs(5))
            .connect(postgres::NoTls)
            .map_err(|e| format!("the database doesn't answer: {e}"))
    }

    fn start_messages(&self, written: &mut Written) -> Result<(), String> {
        let sockets = written
            .socket_dir
            .clone()
            .ok_or("the database hasn't been started yet")?;
        self.choose_port(written, "messages")?;
        self.choose_port(written, "hooks")?;
        // Marshal's own, behind the other two. Its usual one is fixed, so another Marshal here would have it.
        self.choose_port(written, "messages-inner")?;
        let own = self.dir.join("marshal");
        let marshal = self.marshal();
        private_dir(&marshal.file(""))?;
        let at = address(written, "messages")?;
        write_text(
            &marshal.file("daemon-address"),
            &format!("{}\n", messages_at(written)?),
        )?;
        // Marshal makes its certificate as it starts, and writes the fingerprint there.
        link(
            Path::new("../../state/tls/fingerprint"),
            &marshal.file(marshal_tls::PIN_FILE),
        )?;
        written.messages_ask = true;
        let mut command = Command::new(&self.programs.marshal_daemon);
        clean(&mut command)
            // Asks for the token, on a connection no other account can listen in on.
            .arg("--tls")
            .env("MARSHAL_BIND", at)
            .env("MARSHAL_MYKO_BIND", address(written, "messages-inner")?)
            .env("MARSHAL_HOOK_BIND", address(written, "hooks")?)
            .env("MARSHAL_LAUNCH_SERVICE", "off")
            .env("MARSHAL_STATE_DIR", own.join("state"))
            .env("RUST_LOG", MARSHAL_LOG)
            .env("XDG_CONFIG_HOME", marshal.config())
            .env("XDG_STATE_HOME", own.join("state"))
            .env(
                "MYKO_POSTGRES_URL",
                format!("host={} user=rally dbname=marshal", sockets.display()),
            );
        let log = self.log("messages");
        let from = std::fs::metadata(&log).map_or(0, |found| found.len());
        self.launch(written, "messages", &mut command)?;
        // Marshal goes on without its hooks when their port was taken, and whoever took it may answer there. It says
        // so as it starts to listen, so a moment is enough.
        let until = Instant::now() + Duration::from_millis(300);
        while Instant::now() < until {
            let said = since(&log, from);
            if let Some(line) = said.lines().find(|line| line.contains(HOOKS_LOST)) {
                self.end(written, "messages")?;
                return Err(format!(
                    "the messages couldn't listen for the agents' hooks: {}",
                    line.trim()
                ));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        Ok(())
    }

    fn start_service(&self, written: &mut Written) -> Result<(), String> {
        self.choose_port(written, "service")?;
        let at = address(written, "service")?;
        let ledger = self.dir.join("ledger");
        let state = StateDir::open(&ledger).map_err(|e| e.to_string())?;
        pair(&state, PERSON, Pairs::Writer, &at, &self.pairing())?;
        pair(
            &state,
            VIEWER,
            Pairs::Dashboard,
            &at,
            &self.pairings().join(view::VIEWER_PAIRING),
        )?;
        // Agents paired before, if the port had to change.
        for (who, file) in self.agents() {
            pair(&state, &who, Pairs::Writer, &at, &file)?;
        }
        let mut command = Command::new(&self.programs.rally);
        clean(&mut command)
            .arg("--db")
            .arg(ledger_url(written, "rally")?)
            .arg("--head-file")
            .arg(ledger.join("ledger.head"))
            .args(["serve", "--bind", &at, "--state-dir"])
            .arg(&ledger)
            .arg("--min-free-bytes")
            .arg(MIN_FREE_BYTES.to_string())
            // The defaults suit many machines sharing one service. A Watchman writes down a whole plan at once.
            .args(["--write-burst", "200", "--write-per-second", "2"])
            // Off by default only for ledgers an older Rally may still have to read, and a new one has none.
            .args([
                "--request-keys",
                "--submit-diffs",
                "--merge-checks",
                "--rally-rooms",
                "--answers",
            ]);
        self.reach_marshal(written, &mut command)?;
        self.launch(written, "service", &mut command)
    }

    fn start_viewer(&self, written: &mut Written) -> Result<(), String> {
        // Never the port it had, and it isn't a second lock on the same door. While Rally was stopped, any account
        // could answer there and leave a page open in the person's browser. On the same port that page would count as
        // Rally's own, and read everything through the person's own browser, which `own_account` lets in.
        let before = written.ports.remove("viewer");
        let _held = before.map(|port| TcpListener::bind((Ipv4Addr::LOCALHOST, port)));
        self.choose_port(written, "viewer")?;
        let pairings = self.pairings();
        // Theirs to fill in. Without a file, the viewer shows the projects Rally itself was made with.
        let projects = pairings.join("projects.json");
        if !projects.exists() {
            write_text(&projects, "[]\n")?;
        }
        // In the files `rally view` keeps, so that it finds this viewer rather than starting another.
        let saved: view::Settings =
            view::read_json(&pairings.join(view::SETTINGS_FILE))?.unwrap_or_default();
        let settings = view::Settings {
            bind: Some(address(written, "viewer")?),
            home: Some(self.root.clone()),
            ..saved
        };
        write_whole(&pairings.join(view::SETTINGS_FILE), &settings)?;
        let Err(why) = self.run_viewer(written, &settings) else {
            return Ok(());
        };
        // Settings given to `rally view` are remembered, so one the viewer can't start with would stop every start.
        let own = view::Settings {
            bind: settings.bind.clone(),
            home: settings.home.clone(),
            ..Default::default()
        };
        // Nor are the settings why, if its port was taken.
        if own == settings || port_taken(&why) {
            return Err(why);
        }
        self.end(written, "viewer")?;
        // If it fails without them too, they weren't why, and they stay.
        self.run_viewer(written, &own)?;
        let aside = (1..)
            .map(|n| pairings.join(format!("view-settings.set-aside-{n}.json")))
            .find(|path| !path.exists())
            .ok_or("no name is left for the settings set aside")?;
        write_whole(&aside, &settings)?;
        write_whole(&pairings.join(view::SETTINGS_FILE), &own)?;
        let reason = why.lines().last().unwrap_or_default().trim();
        written.notes.push(format!(
            "The dashboard started without the settings `rally view` was given, which are now in {}, because it \
             couldn't start with them: {}.",
            aside.display(),
            reason.trim_start_matches("rally: ").trim_end_matches('.')
        ));
        Ok(())
    }

    fn run_viewer(&self, written: &mut Written, settings: &view::Settings) -> Result<(), String> {
        let pairings = self.pairings();
        let mut command = Command::new(&self.programs.rally);
        clean(&mut command)
            .arg("--config")
            .arg(view::viewer_pairing(&self.pairing()))
            .args(settings.web_args());
        self.reach_marshal(written, &mut command)?;
        self.launch(written, "viewer", &mut command)?;
        let running = view::Running {
            pid: written.processes["viewer"].pid,
            build: view::build_id(crate::COMMIT, &self.programs.rally)?,
            settings: settings.clone(),
        };
        write_whole(&pairings.join(view::RUN_FILE), &running)
    }

    fn backups(&self) -> PathBuf {
        self.root.join("backups")
    }

    /// The backups kept, oldest first: a folder for each day.
    fn kept_backups(&self) -> Vec<PathBuf> {
        let mut days: Vec<PathBuf> = std::fs::read_dir(self.backups())
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name().is_some_and(|name| {
                    let name = name.to_string_lossy();
                    name.len() == 10 && name.chars().all(|c| c.is_ascii_digit() || c == '-')
                })
            })
            .collect();
        days.sort();
        days
    }

    /// The newest backup, and when it was made.
    fn newest_backup(&self) -> Option<(PathBuf, i64)> {
        let newest = self.kept_backups().pop()?;
        let at = backup::saved(&newest).ok()??.at_ms;
        Some((newest, at))
    }

    /// Backs the ledger up into today's folder, in place of an earlier one from today, and keeps the last
    /// [`BACKUPS`] days. It carries on from the newest, so a ledger that no longer holds what was backed up is
    /// refused, and every older backup stays. `false`: there's nothing in the ledger yet.
    fn back_up(&self) -> Result<bool, String> {
        let dir = self.backups();
        private_dir(&dir)?;
        let (new, old) = (dir.join("new"), dir.join("old"));
        let said = |what: &Path, e: std::io::Error| format!("can't write {}: {e}", what.display());
        let clear = |path: &Path| match std::fs::remove_dir_all(path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(said(path, e)),
            _ => Ok(()),
        };
        clear(&new)?;
        // One that no longer checks is left as it is, and this one starts from the first record.
        if let Some((newest, _)) = self.newest_backup()
            && backup::read(&newest).is_ok()
        {
            copy_backup(&newest, &new)?;
        }
        let pairing = read_pairing(&self.pairing())?;
        let now = now_ms();
        let pulled = backup::pull(&new, now, |after| {
            let path = format!("/v1/export?after={after}");
            let reply =
                client::request(&pairing, "GET", &path, None, &[]).map_err(|e| e.to_string())?;
            if reply.status != 200 {
                return Err(format!("the service answered {}", reply.status));
            }
            serde_json::from_str(&reply.body).map_err(|e| format!("the export can't be read: {e}"))
        })
        .map_err(|e| e.to_string())?;
        if pulled.head.seq == 0 {
            clear(&new)?;
            return Ok(false);
        }
        let (year, month, day) = crate::wake::utc_date(now);
        let today = dir.join(format!("{year:04}-{month:02}-{day:02}"));
        if today.exists() {
            clear(&old)?;
            std::fs::rename(&today, &old).map_err(|e| said(&today, e))?;
        }
        std::fs::rename(&new, &today).map_err(|e| said(&today, e))?;
        clear(&old)?;
        let kept = self.kept_backups();
        for extra in &kept[..kept.len().saturating_sub(BACKUPS)] {
            clear(extra)?;
        }
        Ok(true)
    }

    /// Every backup that can be read, oldest first: the days', and what was in use before each restore.
    fn all_backups(&self) -> Vec<(String, backup::Saved)> {
        let mut all: Vec<_> = std::fs::read_dir(self.backups())
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name().into_string().ok()?;
                let ours = !["new", "old", "restoring"].contains(&name.as_str());
                if !ours {
                    return None;
                }
                Some((name, backup::saved(&entry.path()).ok()??))
            })
            .collect();
        all.sort_by_key(|(_, saved)| saved.at_ms);
        all
    }

    /// Puts the ledger back as it was in `from`, a name [`Set::backups_said`] gives or a folder. What was in use is
    /// kept, as a backup when it can still be read and as a database in any case. Nothing changes until the backup is
    /// restored into a new database and checked there. Only the database is needed, since a ledger the service
    /// can't open is a reason to restore.
    pub fn restore(&self, from: &str) -> Result<String, String> {
        let named = self.backups().join(from);
        let plain = !from.is_empty() && !from.contains('/') && !from.starts_with('.');
        let source = if plain && named.is_dir() {
            named
        } else {
            PathBuf::from(from)
        };
        if !source.is_dir() {
            return Err(format!(
                "there's no backup called {from}. {}",
                self.backups_said()
            ));
        }
        let (_, head) = backup::read(&source)
            .map_err(|e| format!("{from} can't be restored: {e}. Nothing was changed"))?;
        if head.seq == 0 {
            return Err(format!("{from} holds no records. Nothing was changed"));
        }
        self.may_start()?;
        let (year, month, day) = crate::wake::utc_date(now_ms());
        let second = now_ms().rem_euclid(DAY_MS) / 1000;
        let stamp = format!(
            "{year:04}-{month:02}-{day:02}-{:02}{:02}{:02}",
            second / 3600,
            second / 60 % 60,
            second % 60
        );
        let was_running;
        let kept;
        {
            let _lock = self.lock()?;
            let mut written = self.read()?;
            was_running = written.processes.get("service").is_some_and(alive);
            self.bring_up(&mut written, &["database"])?;
            let ledger = self.dir.join("ledger");
            StateDir::open(&ledger).map_err(|e| e.to_string())?;
            let (head_file, new_head) = (ledger.join("ledger.head"), ledger.join("restoring.head"));
            let _ = std::fs::remove_file(&new_head);
            let mut db = self.database(&written, "postgres")?;
            let sql = |e: postgres::Error| {
                format!("the database refused: {e}. Your ledger wasn't changed")
            };
            db.batch_execute("DROP DATABASE IF EXISTS restoring")
                .map_err(sql)?;
            db.batch_execute("CREATE DATABASE restoring").map_err(sql)?;
            // By a process of its own, so that no connection to the new database is left when it's renamed.
            let out = clean(&mut Command::new(&self.programs.rally))
                .arg("--db")
                .arg(ledger_url(&written, "restoring")?)
                .arg("--head-file")
                .arg(&new_head)
                .args(["restore", "--from"])
                .arg(&source)
                .stdin(Stdio::null())
                .output()
                .map_err(|e| format!("can't run rally: {e}"))?;
            if !out.status.success() {
                let _ = db.batch_execute("DROP DATABASE IF EXISTS restoring");
                return Err(format!(
                    "{from} can't be restored: {}. Your ledger wasn't changed",
                    String::from_utf8_lossy(&out.stderr)
                        .trim()
                        .trim_start_matches("rally: ")
                ));
            }
            // Before today's folder is written again, which may be the one that's being restored.
            let copy = self.backups().join("restoring");
            let _ = std::fs::remove_dir_all(&copy);
            copy_backup(&source, &copy)?;

            self.end(&mut written, "backups")?;
            self.end(&mut written, "digest")?;
            // The service may not start: a ledger it refuses is a reason to restore.
            let backed_up = self
                .bring_up(&mut written, &["messages", "service"])
                .and_then(|_| self.back_up());
            self.end(&mut written, "service")?;
            let old = format!("before_{}", stamp.replace('-', "_"));
            db.batch_execute(&format!(
                "BEGIN; ALTER DATABASE rally RENAME TO {old}; ALTER DATABASE restoring RENAME TO rally; COMMIT"
            ))
            .map_err(sql)?;
            let moved = |from: &Path, to: &Path| {
                std::fs::rename(from, to)
                    .map_err(|e| format!("can't move {} to {}: {e}", from.display(), to.display()))
            };
            if head_file.exists() {
                moved(&head_file, &ledger.join(format!("{old}.head")))?;
            }
            moved(&new_head, &head_file)?;
            // The next backup carries on from the newest, so that has to be what was restored.
            let before = format!("before-{stamp}");
            let today = self.backups().join(&stamp[..10]);
            if today.exists() {
                moved(&today, &self.backups().join(&before))?;
            }
            moved(&copy, &today)?;
            // It starts again from the restored ledger's end.
            let _ = std::fs::remove_file(self.pairings().join("digest.json"));
            kept = match backed_up {
                Ok(true) => format!(
                    "What you had is kept: `rally restore --from {before}` goes back to it."
                ),
                Ok(false) => "There was nothing in it before.".to_owned(),
                Err(why) => format!(
                    "What you had couldn't be backed up ({why}), so it's kept in the database {old}."
                ),
            };
        }
        self.start()
            .map_err(|why| format!("the ledger is restored, but Rally didn't start: {why}"))?;
        if !was_running {
            self.stop()?;
        }
        Ok(format!(
            "Your ledger is as it was in {from}, at record {}. {kept}",
            head.seq
        ))
    }

    /// The backups there are, for a person.
    pub fn backups_said(&self) -> String {
        let all = self.all_backups();
        if all.is_empty() {
            return format!("There are no backups in {} yet.", self.backups().display());
        }
        let mut out = format!("The backups in {}:\n", self.backups().display());
        for (name, saved) in &all {
            let hours = (now_ms() - saved.at_ms).max(0) / 3_600_000;
            let ago = match hours {
                0 => "less than an hour ago".to_owned(),
                1..48 => format!("{hours} hours ago"),
                _ => format!("{} days ago", hours / 24),
            };
            out += &format!("  {name}  {} records, saved {ago}\n", saved.seq);
        }
        out += "To go back to one: rally restore --from <its name>. What you have now is kept too.";
        out
    }

    fn start_backups(&self, written: &mut Written) -> Result<(), String> {
        let _ = std::fs::remove_file(self.dir.join("backups.json"));
        let mut command = Command::new(&self.programs.rally);
        clean(&mut command)
            .arg("keep-backups")
            .env(HOME_ENV, &self.root);
        self.launch(written, "backups", &mut command)
    }

    /// Tells the Watchman what the teams record, soon after they do. It finds them by the session the launcher
    /// wrote down in `RALLY_HOME`, and says nothing until there is one.
    fn start_digest(&self, written: &mut Written) -> Result<(), String> {
        let mut command = Command::new(&self.programs.rally);
        clean(&mut command)
            .arg("--config")
            .arg(self.pairing())
            .args(["digest", "--every", "10s", "--quiet", "15s", "--max", "1m"])
            .args(["--watchman", WATCHMAN]);
        self.with_marshal(written, &mut command)?;
        written.digest_started_ms = Some(now_ms());
        self.launch(written, "digest", &mut command)
    }

    /// Tells the Watchman and the Lamplighter when a check is due.
    fn start_checks(&self, written: &mut Written) -> Result<(), String> {
        let mut command = Command::new(&self.programs.rally);
        clean(&mut command).arg("keep-checks");
        self.with_marshal(written, &mut command)?;
        crate::checks::starting(&Home::at(&self.root), now_ms())?;
        self.launch(written, "checks", &mut command)
    }

    /// Our own Marshal, for a part that sends messages.
    fn with_marshal(&self, written: &Written, command: &mut Command) -> Result<(), String> {
        command
            .env(HOME_ENV, &self.root)
            .env("RALLY_STATE_DIR", &self.dir);
        self.reach_marshal(written, command)
    }

    /// Points a part at our own Marshal. It reads the token itself.
    fn reach_marshal(&self, written: &Written, command: &mut Command) -> Result<(), String> {
        let marshal = self.marshal();
        command
            .env("RALLY_MARSHAL_ADDRESS", messages_at(written)?)
            .env(CONFIG_ENV, marshal.config())
            .env("MARSHAL_TOKEN", NOT_A_TOKEN)
            .env("XDG_CONFIG_HOME", marshal.config());
        Ok(())
    }
}

/// What the dashboard says when Rally's own messages do nothing with this agent.
pub(crate) const UNSENT: [&str; 2] = [
    "Your agent isn't told what's new",
    "Ask the Watchman to look. rally status says more",
];

/// How a digest that runs is doing, by its last look at the ledger and its last start (RAL-303). It has as long
/// for its first look as between any two.
fn digest_health(last: Option<i64>, started: Option<i64>, now: i64) -> Result<String, String> {
    let late = |since: i64| now - since >= DIGEST_LATE.as_millis() as i64;
    let seconds = |since: i64| (now - since) / 1000;
    match (last, started) {
        (last, Some(started)) if last.is_none_or(|last| last < started) => {
            if late(started) {
                Err(format!(
                    "started {} seconds ago and hasn't looked at the ledger yet",
                    seconds(started)
                ))
            } else {
                Ok("is starting".into())
            }
        }
        (None, _) => Err("hasn't looked at the ledger yet".into()),
        (Some(last), _) if late(last) => Err(format!(
            "last looked at the ledger {} seconds ago",
            seconds(last)
        )),
        _ => Ok("tells the Watchman what changed".into()),
    }
}

pub(crate) fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as i64)
}

/// One of the private database's, as `--db` takes it: the socket's folder is the host, so its slashes are escaped.
fn ledger_url(written: &Written, name: &str) -> Result<String, String> {
    let sockets = written
        .socket_dir
        .as_ref()
        .ok_or("the database hasn't been started yet")?;
    let host = sockets.display().to_string().replace('/', "%2F");
    Ok(format!("postgres://rally@{host}/{name}"))
}

fn copy_backup(from: &Path, to: &Path) -> Result<(), String> {
    private_dir(to)?;
    for name in ["records.jsonl", "head.json"] {
        std::fs::copy(from.join(name), to.join(name)).map_err(|e| {
            format!(
                "can't copy {} to {}: {e}",
                from.join(name).display(),
                to.display()
            )
        })?;
    }
    Ok(())
}

/// What a check of the ledger found, `None` when the service is asked too often to run it, or why it couldn't be asked.
type Asked = Result<Option<Result<(), String>>, String>;

/// Reads the service's answer. Only a check that ran and says so itself means damage: `rally restore` is no answer
/// to a refusal or a fault.
fn found(status: u16, body: &str) -> Asked {
    if status == 429 {
        return Ok(None);
    }
    let check: serde_json::Value = serde_json::from_str(body).unwrap_or_default();
    match (status, check["ok"].as_bool()) {
        (200, Some(true)) => Ok(Some(Ok(()))),
        (200, Some(false)) => {
            let problems: Vec<&str> = check["problems"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|problem| problem.as_str())
                .collect();
            Ok(Some(Err(format!(
                "the ledger is damaged, so nothing can be recorded in it: {}. `rally restore` lists the backups to \
                 go back to",
                if problems.is_empty() {
                    body.trim().to_owned()
                } else {
                    problems.join("; ")
                }
            ))))
        }
        _ => Err(format!(
            "the service couldn't check the ledger: it answered {status}{}",
            check["error"]
                .as_str()
                .map(|why| format!(", {why}"))
                .unwrap_or_default()
        )),
    }
}

/// Keeps what was found. Damage is still there until a check passes, whatever kept a later one from running.
fn remember(root: &Path, asked: Asked) -> Result<bool, String> {
    let mut checked = checked();
    let damage = match checked.get(root) {
        Some((_, Err(damage))) => Some(damage.clone()),
        _ => None,
    };
    match (asked, damage) {
        (Ok(Some(found)), _) => {
            checked.insert(root.to_owned(), (Instant::now(), found.clone()));
            found.map(|()| true)
        }
        (Ok(None), Some(damage)) => Err(damage),
        (Ok(None), None) => Ok(false),
        (Err(why), damage) => {
            if damage.is_none() {
                checked.remove(root);
            }
            Err(why)
        }
    }
}

/// When each Rally's ledger was last checked, and what was wrong with it.
type Checked = BTreeMap<PathBuf, (Instant, Result<(), String>)>;

/// What this process last saw of each.
fn checked() -> MutexGuard<'static, Checked> {
    static CHECKED: Mutex<Checked> = Mutex::new(Checked::new());
    CHECKED.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Whether a variable is one that sets up a Rally, a Marshal or a Postgres.
fn inherited_from_another(name: &str) -> bool {
    ["RALLY_", "MARSHAL_", "MYKO_", "PG"]
        .iter()
        .any(|prefix| name.starts_with(prefix))
}

/// Removes what a shell set up for another Rally, Marshal or Postgres would pass on.
fn clean(command: &mut Command) -> &mut Command {
    // Only what's inherited: a variable set on the command itself stays.
    let set: Vec<_> = command
        .get_envs()
        .map(|(name, _)| name.to_owned())
        .collect();
    for (name, _) in std::env::vars_os() {
        if inherited_from_another(&name.to_string_lossy()) && !set.contains(&name) {
            command.env_remove(name);
        }
    }
    command
}

/// Where our Marshal takes messages, as its clients are told.
fn messages_at(written: &Written) -> Result<String, String> {
    Ok(format!("wss://{}", address(written, "messages")?))
}

/// Makes `path` a link to `to`, in place of what was there.
fn link(to: &Path, path: &Path) -> Result<(), String> {
    let new = path.with_extension("new");
    let _ = std::fs::remove_file(&new);
    std::os::unix::fs::symlink(to, &new)
        .and_then(|()| std::fs::rename(&new, path))
        .map_err(|e| format!("can't make {}: {e}", path.display()))
}

/// The address a listener has, or will have.
fn address(written: &Written, listener: &str) -> Result<String, String> {
    let port = written
        .ports
        .get(listener)
        .ok_or("Rally's parts haven't been started yet: type rally")?;
    Ok(format!("127.0.0.1:{port}"))
}

/// Whether a part's own words since its start say that it has its port. One with no port has nothing to say.
fn says_it_listens(name: &str, said: &str) -> bool {
    match name {
        "messages" => said.contains("marshal-daemon listening on"),
        "service" | "viewer" => said.contains("\"listening\":"),
        _ => true,
    }
}

/// What Marshal logs when it can't listen for hooks.
const HOOKS_LOST: &str = "[hook] listener exited";

/// What was added to a log after its first `from` bytes.
fn since(log: &Path, from: u64) -> String {
    let bytes = std::fs::read(log).unwrap_or_default();
    // Emptied since, by [`keep_small`]: all of it is newer.
    let from = if from > bytes.len() as u64 { 0 } else { from };
    String::from_utf8_lossy(bytes.get(from as usize..).unwrap_or_default()).into_owned()
}

/// Whether a part that couldn't start said that its port was taken: the system's own words for it.
fn port_taken(why: &str) -> bool {
    why.contains("Address already in use")
}

/// Keeps a listener's port while it's free, since running agents know it, and else takes another.
fn choose_port(written: &mut Written, listener: &str) -> Result<(), String> {
    let free = |port: u16| TcpListener::bind((Ipv4Addr::LOCALHOST, port));
    if written
        .ports
        .get(listener)
        .is_some_and(|port| free(*port).is_ok())
    {
        return Ok(());
    }
    // Held until one is found that no other part has been given.
    let mut held = Vec::new();
    loop {
        let socket = free(0).map_err(|e| format!("can't open a port on this computer: {e}"))?;
        let port = socket.local_addr().map_err(|e| e.to_string())?.port();
        held.push(socket);
        if !written.ports.values().any(|other| *other == port) {
            written.ports.insert(listener.to_owned(), port);
            return Ok(());
        }
    }
}

/// What a pairing may do.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Pairs {
    Writer,
    /// Reads, ticks the person's items off and records their answers, and nothing else (RAL-284).
    Dashboard,
}

/// Makes sure `file` is a pairing of `name` with the service at `at`. The token isn't kept by the service, so a
/// lost file means a new one.
fn pair(state: &StateDir, name: &str, what: Pairs, at: &str, file: &Path) -> Result<(), String> {
    let known = state.paired(name).map_err(|e| e.to_string())?;
    // A Rally set up before the person could answer has a dashboard that only reads. It's paired again.
    let same = state.is_viewer(name).map_err(|e| e.to_string())? == (what == Pairs::Dashboard);
    let pairing = match (known.filter(|_| same), read_pairing(file)) {
        (Some(_), Ok(pairing)) if pairing.address == at => return Ok(()),
        (Some(_), Ok(pairing)) => Pairing {
            address: at.to_owned(),
            ..pairing
        },
        _ => {
            if known.is_some() {
                state.revoke(name).map_err(|e| e.to_string())?;
            }
            match what {
                Pairs::Writer => state.add_machine(name, at, false),
                Pairs::Dashboard => state.add_viewer(name, at),
            }
            .map_err(|e| e.to_string())?
        }
    };
    write_whole(file, &pairing)
}

pub(crate) fn read_pairing(file: &Path) -> Result<Pairing, String> {
    view::read_json(file)?.ok_or_else(|| format!("there's no pairing at {}", file.display()))
}

/// The folder for the database's socket: in `parts` when that's short and plain enough, else one for this Rally
/// in `/tmp`, private to this account.
fn socket_dir(parts: &Path) -> Result<PathBuf, String> {
    let plain = |c: char| c.is_ascii_alphanumeric() || "/._-".contains(c);
    let fits = |dir: &Path| {
        let text = dir.join(SOCKET_NAME).display().to_string();
        text.len() <= SOCKET_PATH_LIMIT && text.chars().all(plain)
    };
    let own = parts.join("run");
    if fits(&own) {
        private_dir(&own)?;
        return Ok(own);
    }
    let me = rustix::process::geteuid().as_raw();
    let id = hex::encode(Sha256::digest(parts.as_os_str().as_encoded_bytes()));
    let dir = PathBuf::from(format!("/tmp/rally-{me}-{}", &id[..12]));
    // Anyone can write in /tmp, so one that's already there has to be a real folder of ours that no one else can
    // enter.
    match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            let meta = std::fs::symlink_metadata(&dir)
                .map_err(|e| format!("can't read {}: {e}", dir.display()))?;
            if !meta.is_dir() || meta.uid() != me || meta.permissions().mode() & 0o077 != 0 {
                return Err(format!(
                    "{} is there and isn't Rally's: remove it and try again",
                    dir.display()
                ));
            }
        }
        Err(e) => return Err(format!("can't make {}: {e}", dir.display())),
    }
    Ok(dir)
}

/// `postgres --version` says, for example, `postgres (PostgreSQL) 18.7`.
fn major_of(postgres: &Path) -> Result<u32, String> {
    let out = clean(&mut Command::new(postgres))
        .arg("--version")
        .output()
        .map_err(|e| format!("can't run {}: {e}", postgres.display()))?;
    let text = String::from_utf8_lossy(&out.stdout);
    text.split_whitespace()
        .find_map(|word| {
            word.split(|c: char| !c.is_ascii_digit())
                .next()?
                .parse()
                .ok()
        })
        .ok_or_else(|| format!("can't tell which Postgres {} is", postgres.display()))
}

fn private_dir(dir: &Path) -> Result<(), String> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .map_err(|e| format!("can't make {}: {e}", dir.display()))
}

fn write_text(path: &Path, text: &str) -> Result<(), String> {
    let new = path.with_extension("new");
    write_private(&new, text.as_bytes()).map_err(|e| e.to_string())?;
    std::fs::rename(&new, path).map_err(|e| format!("can't write {}: {e}", path.display()))
}

pub(crate) fn write_whole<T: Serialize>(path: &Path, value: &T) -> Result<(), String> {
    write_text(
        path,
        &serde_json::to_string_pretty(value).map_err(|e| e.to_string())?,
    )
}

/// Moves what's in each log longer than `most` to `<part>.log.1`, in place of what was there.
fn keep_logs_small(logs: &Path, most: u64) -> Result<(), String> {
    let said = |e| format!("can't read {}: {e}", logs.display());
    let mut failed = Ok(());
    for entry in std::fs::read_dir(logs).map_err(said)? {
        let log = entry.map_err(said)?.path();
        if log.extension().is_some_and(|end| end == "log")
            && let Err(e) = keep_small(&log, most)
        {
            failed = Err(format!("can't shorten {}: {e}", log.display()));
        }
    }
    failed
}

/// The part keeps its log open and goes on writing at the end of it, so the file is copied and emptied, never
/// renamed. Only a line written between the last read and the emptying, some microseconds, could be missed.
fn keep_small(log: &Path, most: u64) -> std::io::Result<()> {
    use std::io::{Read, Seek, SeekFrom, Write};
    let mut from = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(log)?;
    let long = from.metadata()?.len();
    if long <= most {
        return Ok(());
    }
    let mut last = Vec::new();
    // One from before there was a limit can be far longer: its newest lines are kept.
    if long > 2 * most {
        from.seek(SeekFrom::Start(long - most))?;
        from.read_to_end(&mut last)?;
        let line = last.iter().position(|byte| *byte == b'\n');
        last.drain(..line.map_or(0, |at| at + 1));
    } else {
        from.read_to_end(&mut last)?;
    }
    let old = log.with_extension("log.1");
    // Whole before it takes the older one's place, and before anything is emptied.
    let partial = log.with_extension("log.partial");
    let mut to = std::fs::File::create(&partial)?;
    to.write_all(&last)?;
    std::fs::rename(&partial, &old)?;
    // What was written meanwhile.
    loop {
        last.clear();
        if from.read_to_end(&mut last)? == 0 {
            return from.set_len(0);
        }
        to.write_all(&last)?;
    }
}

/// The last lines a part wrote since `from`, for an error.
fn tail(log: &Path, from: u64) -> String {
    let text = since(log, from);
    let lines: Vec<&str> = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    let last = lines[lines.len().saturating_sub(5)..].join("\n  ");
    if last.is_empty() {
        format!("It wrote nothing in {}", log.display())
    } else {
        format!("The end of {}:\n  {last}", log.display())
    }
}

fn pid_of(process: &Process) -> Option<rustix::process::Pid> {
    rustix::process::Pid::from_raw(i32::try_from(process.pid).ok()?)
}

fn send(process: &Process, signal: rustix::process::Signal) {
    if let Some(pid) = pid_of(process) {
        let _ = rustix::process::kill_process(pid, signal);
    }
}

fn gone_within(process: &Process, limit: Duration) -> bool {
    let deadline = Instant::now() + limit;
    while alive(process) {
        if Instant::now() > deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    true
}

/// Whether this very process still runs: the number, started when ours was.
fn alive(process: &Process) -> bool {
    let here = !process.started.is_empty()
        && started_at(process.pid).is_some_and(|started| started == process.started);
    // One this program started stays in the list after it ends, until it's waited for.
    if !here && let Some(pid) = pid_of(process) {
        let _ = rustix::process::waitpid(Some(pid), rustix::process::WaitOptions::NOHANG);
    }
    here
}

/// When a process started, in the system's own words, or `None` if it isn't running.
#[cfg(target_os = "linux")]
fn started_at(pid: u32) -> Option<String> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The name, in brackets, can hold anything. After it: the state, then 18 more fields, then the start.
    let mut fields = stat.rsplit_once(')')?.1.split_whitespace();
    let state = fields.next()?;
    let threads: u32 = fields.nth(16)?.parse().ok()?;
    let started = fields.nth(1)?;
    // Ticks since the computer started, so the start of the computer has to go with it.
    let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap_or_default();
    // The first thread can end before the rest, which still hold the ports.
    (!matches!(state, "Z" | "X") || threads > 1).then(|| format!("{} {started}", boot.trim()))
}

#[cfg(not(target_os = "linux"))]
fn started_at(pid: u32) -> Option<String> {
    let out = Command::new("/bin/ps")
        .args(["-o", "stat=,lstart=", "-p", &pid.to_string()])
        .env("LC_ALL", "C")
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let (state, started) = text.trim().split_once(char::is_whitespace)?;
    (!state.starts_with('Z')).then(|| started.trim().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// RAL-323: a part that keeps its log open goes on writing to it, and its lines are all in one file or the other.
    #[test]
    fn a_long_log_is_moved_aside_while_its_part_writes() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("messages.log");
        let old = dir.path().join("messages.log.1");
        let open = || {
            let mut options = std::fs::OpenOptions::new();
            options.create(true).append(true).open(&log).unwrap()
        };
        let mut part = Command::new("sh")
            .args(["-c", "while read line; do echo \"$line\"; done"])
            .stdin(Stdio::piped())
            .stdout(open())
            .spawn()
            .unwrap();
        let mut say = part.stdin.take().unwrap();
        let mut tell = |line: &str| {
            use std::io::Write;
            let before = std::fs::metadata(&log).unwrap().len();
            writeln!(say, "{line}").unwrap();
            let until = Instant::now() + Duration::from_secs(10);
            while std::fs::metadata(&log).unwrap().len() == before {
                assert!(Instant::now() < until, "{line} was never written");
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        let read = |file: &Path| std::fs::read_to_string(file).unwrap();

        tell("failed: one");
        keep_logs_small(dir.path(), 20).unwrap();
        assert!(!old.exists(), "it's short");
        tell("failed: two");
        keep_logs_small(dir.path(), 20).unwrap();
        assert_eq!(read(&old), "failed: one\nfailed: two\n");
        assert_eq!(read(&log), "");
        tell("three");
        assert_eq!(read(&log), "three\n", "no gap where the old lines were");
        assert!(tail(&log, 24).ends_with("three"), "{}", tail(&log, 24));

        // Far too long, as one from before there was a limit: the newest whole lines are kept.
        for line in 0..20 {
            tell(&format!("line {line}"));
        }
        keep_logs_small(dir.path(), 20).unwrap();
        assert_eq!(read(&old), "line 18\nline 19\n");
        drop(say);
        part.wait().unwrap();
    }

    /// RAL-303: what the digest did before a stop says nothing of the one that has just started.
    #[test]
    fn a_digest_that_has_just_started_is_starting_until_it_is_late() {
        let now = 10_000_000;
        let ago = |seconds: i64| Some(now - seconds * 1000);
        let said = |last, started| digest_health(last, started, now);
        let starting = Ok("is starting".to_owned());
        let well = Ok("tells the Watchman what changed".to_owned());
        assert_eq!(said(None, ago(5)), starting, "a new Rally");
        assert_eq!(said(ago(9_000), ago(5)), starting, "after a long stop");
        assert_eq!(said(ago(9_000), ago(119)), starting);
        let late = said(ago(9_000), ago(120)).unwrap_err();
        assert!(late.contains("started 120 seconds ago"), "{late}");
        assert_eq!(said(ago(3), ago(5)), well);
        assert_eq!(said(ago(119), ago(9_000)), well);
        let stuck = said(ago(120), ago(9_000)).unwrap_err();
        assert!(stuck.contains("last looked at the ledger 120 seconds ago"));
        // One started by a Rally that didn't write it down.
        assert_eq!(said(ago(3), None), well);
        assert!(said(ago(120), None).is_err() && said(None, None).is_err());
    }

    #[test]
    fn a_process_is_known_by_its_start_as_well_as_its_number() {
        let me = std::process::id();
        let mut process = Process {
            pid: me,
            started: started_at(me).unwrap(),
            program: String::new(),
        };
        assert!(alive(&process));
        process.started.push('0');
        assert!(
            !alive(&process),
            "another process with a number we wrote down isn't ours"
        );
    }

    #[test]
    fn only_the_check_itself_says_the_ledger_is_damaged() {
        assert_eq!(found(200, r#"{"ok": true}"#), Ok(Some(Ok(()))));
        assert_eq!(found(429, r#"{"error": "too many checks"}"#), Ok(None));
        let damage = found(200, r#"{"ok": false, "problems": ["record 4 is gone"]}"#);
        let damage = damage.unwrap().unwrap().unwrap_err();
        assert!(
            damage.contains("record 4 is gone") && damage.contains("rally restore"),
            "{damage}"
        );
        for (status, body) in [
            (401, r#"{"error": "unknown token"}"#),
            (403, r#"{"error": "not yours"}"#),
            (500, r#"{"error": "the database went away"}"#),
            (500, r#"{"ok": false}"#),
            (502, "<html>"),
            (200, "{}"),
        ] {
            let why = found(status, body).unwrap_err();
            assert!(
                why.contains(&status.to_string())
                    && !why.contains("damaged")
                    && !why.contains("restore"),
                "{why}"
            );
        }
    }

    #[test]
    fn damage_shows_until_a_check_passes() {
        let root = Path::new("/a/rally/only/this/test/has");
        assert_eq!(remember(root, Ok(None)), Ok(false));
        let damage = Err("damaged".to_owned());
        assert_eq!(
            remember(root, Ok(Some(damage.clone()))),
            Err("damaged".into())
        );
        assert_eq!(remember(root, Ok(None)), Err("damaged".into()));
        // One that couldn't run says why, and forgets nothing.
        assert_eq!(remember(root, Err("a 500".into())), Err("a 500".into()));
        assert_eq!(remember(root, Ok(None)), Err("damaged".into()));
        assert_eq!(remember(root, Ok(Some(Ok(())))), Ok(true));
        assert_eq!(remember(root, Ok(None)), Ok(false));
    }

    #[test]
    fn a_long_or_odd_folder_has_its_socket_elsewhere() {
        let dir = tempfile::tempdir().unwrap();
        let plain = dir.path().join("parts");
        std::fs::create_dir(&plain).unwrap();
        assert_eq!(socket_dir(&plain).unwrap(), plain.join("run"));
        for odd in ["x".repeat(90), "it's here".to_owned()] {
            let got = socket_dir(&dir.path().join(odd)).unwrap();
            assert!(got.starts_with("/tmp"), "{}", got.display());
            assert!(got.join(SOCKET_NAME).as_os_str().len() <= SOCKET_PATH_LIMIT);
            std::fs::remove_dir(got).unwrap();
        }
    }
}
