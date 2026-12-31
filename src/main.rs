//! The `rally` command. It reads and writes through the service once paired, or works directly on a
//! ledger's Postgres database with `--db`, where nothing checks who is writing.
//!
//! All output is JSON, so that control characters in recorded text are escaped rather than reaching
//! the terminal.

use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use clap::{Args, CommandFactory as _, FromArgMatches as _, Parser, Subcommand};
use serde_json::{Value, json};

use rally::access::{Pairing, StateDir, write_private};
use rally::client;
use rally::key;
use rally::last_check;
use rally::ledger::{State, TeamStatus};
use rally::record::{Kind, Record, Source};
use rally::serve::{parse_window, read_github_token};
use rally::store::{Head, Location, Store};
use rally::view;
use rally::views::{self, Page};
use rally::web::{
    self, BackupWatch, DEFAULT_PROJECTS, LedgerReader, LocalSummaries, PastReader, Project,
};
use rally::window;

/// The standard `println!`, but a reader that has gone, as in `rally show | head`, isn't a fault
/// (RAL-279): what's left is dropped, and the command ends as it would have. Any other failure,
/// such as a full disk, is said, and the command fails.
macro_rules! println {
    ($($arg:tt)*) => {
        out(format_args!($($arg)*))
    };
}

/// The standard `eprintln!`, without its panic when nobody is reading (RAL-279).
macro_rules! eprintln {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr(), $($arg)*);
    }};
}

fn out(text: std::fmt::Arguments) {
    use std::io::Write as _;
    let mut stdout = std::io::stdout().lock();
    if let Err(error) = writeln!(stdout, "{text}").and_then(|()| stdout.flush())
        && error.kind() != std::io::ErrorKind::BrokenPipe
    {
        eprintln!("rally: can't write the output: {error}");
        std::process::exit(1);
    }
}

/// Rally runs a team of coding agents on your project, and shows you how the work is going.
#[derive(Parser)]
#[command(version = rally::version())]
struct Cli {
    #[command(flatten)]
    ledger: rally::store::LedgerFlags,
    /// The pairing file. Defaults to ~/.config/rally/client.json, or without one, to the Rally that
    /// `rally` started. With RALLY_HOME set, it's that Rally's.
    #[arg(long, env = "RALLY_CONFIG")]
    config: Option<PathBuf>,
    /// The credential to record when writing directly with --db. The service sets its own.
    #[arg(long, env = "RALLY_CREDENTIAL")]
    credential: Option<String>,
    /// Who you declare yourself to be.
    #[arg(long = "as", env = "RALLY_NAME")]
    name: Option<String>,
    /// With --entered-by: record this write as an entry made on the fallback board during an
    /// outage, at this time in milliseconds since the Unix epoch. The record keeps its own time
    /// too, so the gap shows.
    #[arg(long, requires = "entered_by")]
    entered_at_ms: Option<i64>,
    /// With --entered-at-ms: who made the entry on the fallback board. The entry is checked as
    /// that name, so a backfilled verification is still refused for its own submitter.
    #[arg(long, requires = "entered_at_ms")]
    entered_by: Option<String>,
    /// Record a claim, release, submit, amend, shelve or team state for a team that isn't the name
    /// you declare, or the merge of a story another team holds, on purpose (RAL-215, RAL-262). The
    /// record keeps that it was on the team's behalf. Without it, those are refused for any team
    /// but your own, or one your session is a confirmed restart of.
    #[arg(long, global = true)]
    on_behalf: bool,
    /// The idempotency key for this write (RAL-224), to retry one whose outcome was unknown: the
    /// key its error gave. A service that keeps keys records it once at most. Without it, each
    /// write has a new random key.
    #[arg(long, global = true, value_parser = parse_request_key)]
    request_key: Option<String>,
    /// Without one, `rally` starts Rally and shows the Watchman (RAL-273).
    #[command(subcommand)]
    command: Option<Command>,
}

/// Whether each watchman's `rally digest` looks stopped (RAL-87), for `brief` and `stalls`.
#[derive(Args, Clone, Debug)]
struct DigestCheck {
    /// Warn when a watchman's digest has had no pass on this machine for this long, or records have
    /// waited this long with no digest sent, such as 15m. No length has been agreed with the
    /// operator, so it has no default, and without it nothing is checked.
    #[arg(long, env = "RALLY_DIGEST_QUIET_AFTER", value_parser = parse_window)]
    digest_quiet_after: Option<u64>,
    /// The digest's state, as `rally digest --state-file`. Defaults to digest.json beside the
    /// pairing.
    #[arg(long)]
    digest_state_file: Option<PathBuf>,
    /// A watchman to check when none can be checked as designated, as `rally digest --watchman`.
    /// Declared.
    #[arg(long)]
    digest_watchman: Option<String>,
}

/// Adding to the operator's inbox, and ticking an item off (RAL-146).
#[derive(Subcommand)]
enum InboxAction {
    /// Raise an item for the operator: an action only the operator can take, or a notice to know
    /// of. Any team may. Nothing secret goes in it: text that looks like a token or key is refused.
    Add {
        /// The team raising it.
        #[arg(long)]
        team: String,
        /// What's needed, in one line.
        #[arg(long)]
        note: String,
        /// Something only the operator can do: a token, a sudo step, a merge permission, a purchase.
        #[arg(long, conflicts_with = "notice", required_unless_present = "notice")]
        action: bool,
        /// Something the operator should know and needn't act on.
        #[arg(long)]
        notice: bool,
        /// It's breaking work now, so it goes to the top.
        #[arg(long)]
        urgent: bool,
        /// The exact command or decision asked for, in one line.
        #[arg(long)]
        ask: Option<String>,
        /// The story it holds up.
        #[arg(long, conflicts_with_all = ["holds_up_team", "holds_up_service"])]
        story: Option<String>,
        /// The team it holds up.
        #[arg(long = "holds-up-team", conflicts_with = "holds_up_service")]
        holds_up_team: Option<String>,
        /// It holds up the service itself.
        #[arg(long = "holds-up-service")]
        holds_up_service: bool,
    },
    /// Tick an item off, as the operator: an action done, a notice seen, or a question to the
    /// operator answered (as `rally unblock --direct`). Recorded as declared, made at a terminal.
    Done {
        /// The item's record number, as `rally inbox` shows it.
        item: u64,
        /// How it was done, or the answer.
        #[arg(long, default_value = "done")]
        note: String,
    },
}

#[derive(Subcommand)]
enum Command {
    /// Choose the agent, the number of teams and how Rally starts. It asks a few questions.
    Setup {
        /// Take the usual answers and ask nothing.
        #[arg(long)]
        yes: bool,
    },
    /// Add, replace or remove your agent's API key. It asks for the key, and shows nothing as you type.
    Key {
        /// Nothing goes here: this is only to refuse a key without showing it again.
        #[arg(hide = true, trailing_var_arg = true, allow_hyphen_values = true)]
        nothing: Vec<String>,
    },
    /// Start a command with an agent's API key in the variable it reads. The key is on no command
    /// line this way (RAL-291).
    #[command(hide = true)]
    WithKey {
        agent: String,
        variable: String,
        #[arg(last = true, required = true)]
        command: Vec<std::ffi::OsString>,
    },
    /// Print the API key kept for an agent. Claude Code runs this itself, from the settings Rally
    /// gives its sessions (RAL-291).
    #[command(hide = true)]
    ReadKey { agent: String },
    /// Note that this agent is stopped at a prompt for the person. Its own hook runs this (RAL-330).
    #[command(hide = true)]
    SawPrompt,
    /// Note which conversation is this agent's. Its own hook runs this, when it names its own (RAL-348).
    #[command(hide = true)]
    SawSession,
    /// Become Marshal's shim, on the Marshal Rally started. The agents' sessions run this themselves.
    #[command(hide = true)]
    MarshalShim {
        shim: PathBuf,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<std::ffi::OsString>,
    },
    /// Show one agent's session in this terminal.
    Attach {
        /// Which one: watchman, lamplighter, team-1 and so on. Without it, says which are running.
        who: Option<String>,
    },
    /// See what's running, and what to do about anything that isn't.
    Status {
        /// Print it as JSON, for a program.
        #[arg(long)]
        json: bool,
    },
    /// Stop Rally. Everything recorded is kept, and `rally` starts it again.
    Stop {
        /// Stop only the teams. The Watchman and the Lamplighter go on.
        #[arg(long)]
        teams: bool,
    },
    /// Restart one of Rally's background parts, if `rally status` shows it failing.
    Restart {
        /// Its name, as `rally status` gives it, such as viewer. Without it, lists them.
        part: Option<String>,
    },
    /// The background part that backs the ledger up each day (RAL-274). `rally` starts it.
    #[command(hide = true)]
    KeepBackups,
    /// The background part that says when a check is due (RAL-294). `rally` starts it.
    #[command(hide = true)]
    KeepChecks,
    /// Begin a rally, as the Watchman: open it in the ledger, then a terminal for each team. Run
    /// again, it opens only what's missing.
    Begin {
        #[arg(long, required_unless_present = "teams_only")]
        name: Option<String>,
        /// A story prefix the rally works on, such as APP. Repeat for each.
        #[arg(long = "project", required_unless_present = "teams_only")]
        projects: Vec<String>,
        /// How many teams. Without it, the number chosen in `rally setup`.
        #[arg(long)]
        teams: Option<u8>,
        /// Only open the teams' terminals again; the ledger isn't touched.
        #[arg(long, conflicts_with_all = ["name", "projects"])]
        teams_only: bool,
    },
    /// Run the service on this machine. Needs --db and --head-file. Prints where it's listening.
    Serve(rally::serve::Args),
    /// Run the read-only viewer on this machine's loopback address. See docs/web.md.
    Web {
        #[arg(long, default_value = "127.0.0.1:7300")]
        bind: String,
        /// The projects to show. Defaults to projects.json beside the pairing
        /// (~/.config/rally/projects.json) when that exists, and otherwise the built-in list.
        #[arg(long)]
        projects: Option<PathBuf>,
        /// This machine's backup directory, to show how old the last backup is and whether that's
        /// overdue (RAL-15).
        #[arg(long)]
        backup_dir: Option<PathBuf>,
        /// With --backup-dir: a backup older than this many hours is shown as overdue.
        #[arg(long, default_value_t = 1.0)]
        backup_max_age_hours: f64,
        /// Read a team's day summaries from a local folder instead of GitHub, as PREFIX=FOLDER, for
        /// example APP=~/notes/app. Repeatable. The folder is only read.
        #[arg(long = "summaries", value_name = "PREFIX=FOLDER")]
        summaries: Vec<String>,
        /// Read the watchman's writeups from this local folder instead of GitHub.
        #[arg(long, value_name = "FOLDER")]
        watchman_summaries: Option<PathBuf>,
        /// The viewer key's private file (RAL-29), made if it isn't there. Defaults to web-key
        /// beside the pairing. The key never goes in a URL; sign in with --login.
        #[arg(long)]
        key_file: Option<PathBuf>,
        /// Ask the viewer running at --bind for a one-time code, and print the address to open
        /// with it. The code works once, within a minute.
        #[arg(long, conflicts_with = "new_key")]
        login: bool,
        /// Replace the viewer key, which signs every browser out of the running viewer.
        #[arg(long)]
        new_key: bool,
        /// How long a one-time code works, in seconds.
        #[arg(long, default_value_t = 60, hide = true)]
        code_seconds: u64,
        /// The commands to read the roster with, comma-separated, each run as `<command> roster`;
        /// the first that gives one is shown, and the page says which (RAL-116).
        #[arg(long, env = "RALLY_ROSTER_FROM", value_delimiter = ',',
              default_values_t = web::DEFAULT_ROSTER_FROM.map(String::from))]
        roster_from: Vec<String>,
        /// Rally's home, when `rally` started this viewer: the main screen then shows which
        /// sessions and parts are running (RAL-282).
        #[arg(long)]
        home: Option<PathBuf>,
    },
    /// Open the dashboard in your browser, signed in.
    // With the Rally that `rally` starts, it opens that Rally's own viewer, and starts none of its own
    // (RAL-306). With a pairing of its own, it starts one when none runs, and again when the build or
    // the settings differ (RAL-82).
    // `viewer` and `dashboard` are what people try first (RAL-334): they work, and no help lists them.
    #[command(aliases = ["viewer", "dashboard"], after_help = "\
The advanced options are remembered, so next time `rally view` alone is enough. The dashboard keeps \
running after this command ends.")]
    View {
        /// Restart the dashboard, even if nothing is wrong with it.
        #[arg(long, conflicts_with = "stop")]
        restart: bool,
        /// Stop the dashboard, and open nothing.
        #[arg(long)]
        stop: bool,
        /// Print the address to open, instead of opening a browser.
        #[arg(long)]
        no_open: bool,
        /// Where the dashboard listens, on this computer only. Usually 127.0.0.1:7300.
        #[arg(long, help_heading = ADVANCED)]
        bind: Option<String>,
        /// The projects list: a JSON file that says where each project's roadmap is.
        #[arg(long, help_heading = ADVANCED)]
        projects: Option<PathBuf>,
        /// A backup folder made by `rally backup`, to show how old the backup is.
        #[arg(long, help_heading = ADVANCED)]
        backup_dir: Option<PathBuf>,
        /// A folder of a project's day summaries. Repeatable; given at all, it replaces the saved list.
        #[arg(long = "summaries", value_name = "PREFIX=FOLDER", help_heading = ADVANCED)]
        summaries: Vec<String>,
        /// A folder of the Watchman's own day summaries.
        #[arg(long, value_name = "FOLDER", help_heading = ADVANCED)]
        watchman_summaries: Option<PathBuf>,
        /// The file that holds the dashboard's key.
        #[arg(long, help_heading = ADVANCED)]
        key_file: Option<PathBuf>,
        /// The browser to use, such as `flatpak run com.google.Chrome`, instead of your usual one.
        #[arg(long, conflicts_with = "window")]
        browser: Option<String>,
        /// Open it in a window of its own instead of a browser. The window remembers its size and place.
        #[arg(long, conflicts_with_all = ["stop", "no_open"])]
        window: bool,
        /// With --window, the page to open: `inbox/<record>`, `team/<name>`, `story/<ID>` or
        /// `project/<PREFIX>`. A window that's already open goes there.
        #[arg(long, requires = "window", value_name = "ROUTE")]
        at: Option<String>,
    },
    /// The window `rally view --window` opens, reading the viewer's address from its input.
    #[command(hide = true)]
    ViewWindow,
    /// On the service's host, add a machine and write its pair code to a private file.
    AddMachine {
        name: String,
        /// How the paired machine reaches the service.
        #[arg(long)]
        address: String,
        #[arg(long, env = "RALLY_STATE_DIR")]
        state_dir: PathBuf,
        /// Where to write the pair code, which holds a secret. It's never printed.
        #[arg(long)]
        out: PathBuf,
        /// It can read but not write, as the web app will.
        #[arg(long)]
        read_only: bool,
        /// It's the dashboard's (RAL-284): it reads, and the person can tick inbox items off and
        /// answer them there, but it can write nothing else. An older service can't read the list
        /// of paired machines with one of these in it, so upgrade the service first.
        #[arg(long, conflicts_with = "read_only")]
        viewer: bool,
    },
    /// On the service's host, stop a machine's token working.
    Revoke {
        name: String,
        #[arg(long, env = "RALLY_STATE_DIR")]
        state_dir: PathBuf,
    },
    /// Teach this repository's agents about Rally: write a marked block of instructions into its
    /// CLAUDE.md and AGENTS.md, whichever exist, or a new CLAUDE.md. Running it again replaces the
    /// block and nothing else. It names no address or credential, so the result is safe to commit.
    Init {
        /// A file to write instead of the defaults, relative to the repository root. May be repeated.
        #[arg(long = "file")]
        files: Vec<PathBuf>,
        /// The repository to write in. Defaults to the one holding the current directory.
        #[arg(long)]
        dir: Option<PathBuf>,
        /// The agents' harness, said explicitly: `prime-agent` adds a notice that its own
        /// messaging can stand in for Marshal (RAL-59).
        #[arg(long, env = "RALLY_HARNESS")]
        harness: Option<String>,
    },
    /// For a Claude Code SessionStart hook: print what the team should know, read-only through the
    /// service, as one <rally_state> block. Prints nothing and succeeds if anything fails, so a
    /// session never fails to start because of Rally. See docs/session-hook.md.
    SessionStart {
        /// Your team. Without one, it prints nothing.
        #[arg(long, env = "RALLY_TEAM")]
        team: Option<String>,
        /// Say on standard error why nothing was printed.
        #[arg(long)]
        verbose: bool,
        /// The session's harness, said explicitly: `prime-agent` adds a notice that its own
        /// messaging can stand in for Marshal (RAL-59).
        #[arg(long, env = "RALLY_HARNESS")]
        harness: Option<String>,
        /// Read Claude Code's SessionStart hook input from standard input: this session's id and
        /// folder, which tie it to its Marshal nickname so a restart is told what it needs to
        /// resume (RAL-152). Without RALLY_TEAM, the nickname is the team.
        #[arg(long)]
        hook: bool,
        /// This session's id, as the hook gives it, for running by hand.
        #[arg(long)]
        session_id: Option<String>,
        /// This session's folder, as the hook gives it, for running by hand.
        #[arg(long)]
        cwd: Option<String>,
    },
    /// Send each designated watchman one batched digest when the ledger changes, and nothing when
    /// it hasn't (RAL-8). See docs/digest.md. Sends through the first of RALLY_ROSTER_FROM that
    /// can reach the watchman (RAL-120), and otherwise only reports. It writes nothing to the
    /// ledger but the one inbox item of --alarm-after, and its close.
    Digest {
        /// Q: a digest goes once no new record has come for this long, such as 2m.
        #[arg(long = "quiet", env = "RALLY_DIGEST_QUIET", value_parser = parse_window)]
        quiet: Option<u64>,
        /// M: or once this long has passed since the first new record was seen, such as 10m.
        #[arg(long = "max", env = "RALLY_DIGEST_MAX", value_parser = parse_window)]
        max: Option<u64>,
        /// Repeat every this long until stopped, such as 30s. Without it, one pass.
        #[arg(long, value_parser = parse_window)]
        every: Option<u64>,
        /// Send to this watchman when none can be checked as designated (the service has no
        /// operator key). Declared: matched by name, not credential.
        #[arg(long)]
        watchman: Option<String>,
        /// Where each watchman's last digest is kept. Defaults to digest.json beside the pairing.
        #[arg(long)]
        state_file: Option<PathBuf>,
        /// Print the digest instead of sending it, and keep nothing.
        #[arg(long)]
        report_only: bool,
        /// With --every: the file the loop holds while it runs (RAL-154), with its process and
        /// settings. Defaults to digest.pid beside the pairing; its log is digest.log beside it.
        #[arg(long)]
        pid_file: Option<PathBuf>,
        /// Start the loop on its own, outliving this command, logging to digest.log. Needs
        /// --every. Refused while a digest holds the pid file.
        #[arg(long, requires = "every", conflicts_with_all = ["stop", "restart", "report_only"])]
        background: bool,
        /// Stop the digest the pid file names, and remove the file.
        #[arg(long, conflicts_with_all = ["restart", "report_only"])]
        stop: bool,
        /// Stop the digest the pid file names, if it's running, and start it again on its own:
        /// with the settings given, or without --every the ones it was started with. Logs why the
        /// previous one ended if it wasn't asked to.
        #[arg(long, conflicts_with = "report_only")]
        restart: bool,
        /// A project gated on this machine, not by CI on GitHub (RAL-180):
        /// `<PREFIX>=<logs dir>,<checkout>[,running=<window>]`, such as
        /// `DSM=~/.local/state/dsm-gates,~/Documents/GitHub/Discoteque`. Its merges are told from
        /// the gate's `<tip>.log` and `<tip>.ok` files and the checkout's git: green at the
        /// earliest landed tip that holds them, or red, running (2h by default) or no gate log.
        /// Repeatable; kept in the pid file, so a restart keeps it.
        #[arg(long = "gate")]
        gates: Vec<String>,
        /// Once a digest has been due but undelivered this long (the watchman can't be
        /// found on Marshal, or sending fails), raise ONE urgent item in the operator's inbox
        /// saying why, closed once a digest goes. Written as rally-digest, through the pairing.
        #[arg(long = "alarm-after", env = "RALLY_DIGEST_ALARM_AFTER", value_parser = parse_window,
              default_value = "15m")]
        alarm_after: u64,
    },
    /// The pushed head of the branch checked out here, as `owner/repo@<full sha>` (RAL-242): paste
    /// it into `--evidence` or a message rather than typing a sha. Read from the remote with
    /// `git ls-remote`; refused when HEAD is detached, the branch isn't pushed, or the branch here
    /// and there differ. In a repository that isn't on GitHub, the commit checked out here, as
    /// `local:<folder>@<full sha>` (RAL-278). Read-only; needs no pairing.
    Head {
        /// The remote to read. Without it: the branch's upstream, else the one whose
        /// owner is in your projects list (refused if there are two), else the only one.
        #[arg(long)]
        remote: Option<String>,
        /// Name the commit here without pushing it, as `local:<folder>@<full sha>`, though the
        /// repository is on GitHub. Rally then can't check it there, and says so.
        #[arg(long, conflicts_with = "remote")]
        local: bool,
    },
    /// For the operator: show the service's GitHub token can't merge (RAL-18). Reads pull request
    /// --pull, which must be already merged or closed, then tries to merge it naming a head no
    /// commit has, so nothing can merge even if the token could write. Succeeds only when GitHub
    /// refuses for want of access. See docs/evidence.md.
    CheckGithubToken {
        #[arg(long, env = "RALLY_GITHUB_TOKEN_FILE")]
        github_token_file: PathBuf,
        /// The repository, as owner/repo.
        #[arg(long)]
        repo: String,
        /// An already-merged pull request in it. An open one is refused, and nothing is tried.
        #[arg(long)]
        pull: u64,
    },
    /// A checkout's Levi tasks, read-only, each fact labelled observed or declared (RAL-40). Runs
    /// `levi --no-sync ls --all --json` in the checkout; writes nothing to Levi and never contacts
    /// a Levi hub. Needs no pairing. See docs/levi.md.
    Levi {
        /// The checkout to read.
        #[arg(long, default_value = ".")]
        repo: PathBuf,
        /// The `levi` to run.
        #[arg(long, env = "RALLY_LEVI", default_value = "levi")]
        levi: PathBuf,
    },
    /// Marshal's roster as Rally reads it (RAL-207), read-only: every source in RALLY_ROSTER_FROM
    /// (by default Rally reading Marshal's daemon itself), merged, stale rows left out,
    /// printed as JSON in `marshal-roster`'s shape, `{read_at, sessions}`, with `stale_sessions`,
    /// `read_with` and `passed_over` beside. It registers nothing and puts no row on the roster.
    /// Needs no pairing. Fails, saying why for each source, when none gives a roster.
    Roster,
    /// The operator designates the watchman, or with --end ends the designation (RAL-51). It prints
    /// the statement, then signs it with `ssh-keygen -Y sign` and the key given, which asks for
    /// Touch ID when the key is Secretive's. See docs/designation.md.
    Designate {
        /// The watchman's name. With --end, the one watchman whose designation to end, leaving
        /// the others in force (RAL-63).
        #[arg(long, required_unless_present = "end")]
        watchman: Option<String>,
        /// End the designation: with --watchman, that watchman's; without, every watchman's.
        #[arg(long)]
        end: bool,
        /// Bind the designation to the credential only the watchman's session holds (RAL-53), so a
        /// read counts as the watchman's only when made with it. See docs/designation.md.
        #[arg(long, conflicts_with = "end")]
        credential: Option<String>,
        /// Add this watchman to those in force, with this scope, instead of replacing them all
        /// (RAL-63): `all`, `team:<team>` or `machine:<credential>`. Needs --credential. The scope
        /// only decides whose read a merge waits for.
        #[arg(long, conflicts_with = "end", requires = "credential")]
        scope: Option<String>,
        /// The operator's public key file, as `ssh-keygen -f` takes it.
        #[arg(long)]
        key: PathBuf,
    },
    /// Who the watchman is, each designation checked again against the operator's key (RAL-51).
    Designation,
    /// Every verification and send-back, newest first, labelled watchman, peer or other by the
    /// designation in force when it was written (RAL-51).
    Verifications,
    /// For a newly designated watchman: every story a peer verified since the designation before
    /// it, merged or not, each awaiting the watchman's re-read until it records its own (RAL-52).
    Handover,
    /// One brief for a new watchman: each team's state, open claims (with whether the claimant's
    /// session is still on Marshal's roster), submissions waiting, open blockers, questions to the
    /// operator and who each holds up, and the handover list, each fact with its kind and age
    /// (RAL-22a). It confers no authority.
    Brief {
        #[command(flatten)]
        digest: DigestCheck,
        /// The short brief a restarted watchman reads first (RAL-157): scoped to the open rally,
        /// leading with what changed since its own last record, what each team landed, what's
        /// verified and not merged, what waits on it and on the operator, and the newest rulings.
        #[arg(long)]
        watchman: bool,
    },
    /// Where each project's roadmap stands (RAL-129): drafting, waiting for clearance, cleared at
    /// a commit, sent back, or revised after a clearance. A project's roadmap is its story
    /// <PREFIX>-0, submitted, cleared and sent back as any story is. Without a prefix, the open
    /// rally's projects. Read-only. See docs/clearance.md
    Roadmap {
        /// Project prefixes, such as ROO. Defaults to the open rally's projects.
        prefixes: Vec<String>,
    },
    /// Submissions waiting for a reader, oldest first, with the evidence and any requested reads'
    /// commits to read (RAL-51).
    Waiting {
        /// List closes due in every project, not only the open rally's (RAL-148).
        #[arg(long)]
        all: bool,
    },
    /// The ledger as it stood at a past record: its stories, teams and open blockers, replayed to
    /// that record, and the corrections made since to what it held then, labelled later (RAL-28).
    /// It's what the viewer shows for that moment.
    Past {
        /// The record number to stand at.
        as_of: u64,
    },
    /// Save a pair code from `add-machine` on this machine, read from standard input so that it
    /// stays out of shell history and process listings.
    Pair,
    /// Mark a story as ready to claim.
    Ready { story: String },
    /// Claim a ready or sent-back story.
    Claim {
        story: String,
        #[arg(long)]
        team: String,
    },
    /// Give up a claim.
    Release {
        story: String,
        #[arg(long)]
        team: String,
    },
    /// Submit a claimed story for review.
    Submit {
        story: String,
        #[arg(long)]
        team: String,
        /// What `rally head` prints: owner/repo@<full commit>, which Rally checks (RAL-5), or
        /// local:<folder>@<full commit> for a repository that isn't on GitHub.
        #[arg(long)]
        evidence: String,
        /// What you didn't test, in its own field.
        #[arg(long)]
        untested: Option<String>,
        /// The projects, whose `repo` the evidence must name for a story of that prefix (RAL-71),
        /// instead of the defaults.
        #[arg(long, env = "RALLY_PROJECTS")]
        projects: Option<PathBuf>,
        /// Skip this command's check of the evidence's form and repository, for evidence such as
        /// work outside GitHub. The service still checks what it can, and records what it couldn't.
        #[arg(long)]
        not_checkable: bool,
        /// For a multi-part story (RAL-79): the part this is, numbered from 1.
        #[arg(long)]
        part: Option<u32>,
        /// How many parts the story has, declared (RAL-79): with --part, or on the closing submit
        /// of a story in parts, to say how many it ended with.
        #[arg(long)]
        of: Option<u32>,
    },
    /// Correct the evidence of a story you submitted that's still in review (RAL-71), without a
    /// send-back. Checked as `submit` is, and recorded in the story's history as an amendment.
    Amend {
        story: String,
        #[arg(long)]
        team: String,
        /// What `rally head` prints: owner/repo@<full commit>, which Rally checks (RAL-5), or
        /// local:<folder>@<full commit> for a repository that isn't on GitHub.
        #[arg(long)]
        evidence: String,
        /// What you didn't test, in its own field.
        #[arg(long)]
        untested: Option<String>,
        /// The projects, whose `repo` the evidence must name for a story of that prefix, instead
        /// of the defaults.
        #[arg(long, env = "RALLY_PROJECTS")]
        projects: Option<PathBuf>,
        /// Skip this command's check of the evidence's form and repository.
        #[arg(long)]
        not_checkable: bool,
        /// For a multi-part story (RAL-79): the part this is, numbered from 1.
        #[arg(long)]
        part: Option<u32>,
        /// On the close of a story in parts, how many parts it ended with (RAL-79).
        #[arg(long)]
        of: Option<u32>,
    },
    /// Confirm someone else's submitted story, naming the commit you read. On one you already
    /// verified that isn't merged, it adds the commit to what you read, as when its branch moved
    /// (RAL-287).
    Verify {
        story: String,
        #[arg(long)]
        note: String,
        /// The full hash of the commit you read.
        #[arg(long)]
        commit: String,
        /// Your own team, so `waiting` can spread reads across teams (RAL-57).
        #[arg(long, env = "RALLY_TEAM")]
        team: Option<String>,
        /// For a multi-part story (RAL-79): the part this is, numbered from 1.
        #[arg(long)]
        part: Option<u32>,
    },
    /// Return someone else's submitted story, saying what's missing. A verified story can be
    /// returned too, until it's merged (RAL-287).
    SendBack {
        story: String,
        #[arg(long)]
        note: String,
        /// The full hash of the commit you read, if you read one.
        #[arg(long)]
        commit: Option<String>,
        /// Your own team, so `waiting` can spread reads across teams (RAL-57).
        #[arg(long, env = "RALLY_TEAM")]
        team: Option<String>,
        /// For a multi-part story (RAL-79): the part this is, numbered from 1.
        #[arg(long)]
        part: Option<u32>,
    },
    /// Say what your team, or one of its stories, is waiting on. Prints the blocker's record number.
    Block {
        #[arg(long)]
        team: String,
        /// The story that's waiting. Without it, the whole team is.
        #[arg(long)]
        story: Option<String>,
        /// Another story it waits on, which can be another team's.
        #[arg(long)]
        on_story: Option<String>,
        /// Another team it waits on.
        #[arg(long)]
        on_team: Option<String>,
        /// What it's waiting on, in words.
        #[arg(long)]
        note: String,
    },
    /// Close an open blocker, saying why. Closing a question to the operator (a blocker on the
    /// team `operator`) says where the answer came from: --direct, or --relayed-by.
    Unblock {
        /// The blocker's record number, as `block` or `blockers` gave it.
        blocker: u64,
        #[arg(long)]
        note: String,
        /// The operator answered you directly.
        #[arg(long, conflicts_with = "relayed_by")]
        direct: bool,
        /// Who relayed the operator's answer to you.
        #[arg(long)]
        relayed_by: Option<String>,
    },
    /// Record a hold in force and what releases it (RAL-64). Declared: it informs, and doesn't
    /// stop anything.
    Hold {
        #[arg(long)]
        team: String,
        #[arg(long)]
        story: Option<String>,
        /// What's held, in words.
        #[arg(long)]
        note: String,
        /// What releases it.
        #[arg(long)]
        releases: String,
    },
    /// Record a condition on the order of work (RAL-64), such as "RAL-9 before any deploy".
    Condition {
        #[arg(long)]
        team: String,
        #[arg(long)]
        story: Option<String>,
        #[arg(long)]
        note: String,
    },
    /// Record a standing grant from the operator, with its scope, and whether it came --direct
    /// or --relayed-by someone (RAL-64). The record confers no authority: approvals still come
    /// from the operator directly.
    Grant {
        /// The team it was given to.
        #[arg(long)]
        team: String,
        #[arg(long)]
        story: Option<String>,
        /// What it allows, and where.
        #[arg(long)]
        scope: String,
        /// The operator's words, or what was said.
        #[arg(long)]
        note: String,
        /// The operator gave it to you directly.
        #[arg(
            long,
            conflicts_with = "relayed_by",
            required_unless_present = "relayed_by"
        )]
        direct: bool,
        /// Who relayed it to you.
        #[arg(long)]
        relayed_by: Option<String>,
    },
    /// Open a rally (RAL-76): its name, the projects it works on by story prefix, and the teams
    /// in it. The viewer's board starts clean from here; the ledger keeps everything before it.
    OpenRally {
        #[arg(long)]
        name: String,
        /// A story prefix the rally works on, such as RAL. Repeat for each.
        #[arg(long = "project", required = true)]
        projects: Vec<String>,
        /// A team in the rally: a team name or a Marshal session nickname. Repeat for each.
        #[arg(long = "team")]
        teams: Vec<String>,
        /// A leg of the rally, a goal its work serves, as ID=TITLE, such as `2=Why` (RAL-212).
        /// Repeat for each, in order.
        #[arg(long = "leg", value_name = "ID=TITLE")]
        legs: Vec<String>,
    },
    /// Add a leg to the open rally, one of the goals its work serves, or remove one (RAL-212).
    /// A leg is a short id, such as 2, and a one-line title. Adding an id it has retitles it. Only
    /// those who may open a rally may do it.
    RallyLeg {
        /// `add` or `remove`
        action: String,
        /// The leg's id: 1 to 16 letters, digits or hyphens, such as 2.
        leg: String,
        /// With `add`: its one-line title, such as "Why".
        #[arg(long)]
        title: Option<String>,
        #[arg(long)]
        note: String,
    },
    /// Say which leg of the open rally a story serves (RAL-212), or with --clear that it serves
    /// none. A team or the watchman may; the newest says.
    Leg {
        story: String,
        /// The leg's id, such as 2.
        #[arg(required_unless_present = "clear")]
        leg: Option<String>,
        /// Who says so: your team, or watchman.
        #[arg(long)]
        team: String,
        #[arg(long)]
        note: Option<String>,
        /// Say it serves no leg.
        #[arg(long, conflicts_with = "leg")]
        clear: bool,
    },
    /// Close the open rally, saying why (RAL-76). It's kept whole as a past rally.
    CloseRally {
        #[arg(long)]
        note: String,
    },
    /// Add a project to the open rally by its story prefix, or remove one (RAL-135), as a team
    /// joins or leaves it. Only those who may open a rally may do it. The rally's board, brief,
    /// roadmaps and session briefings follow it at once, and the change is kept with the rally
    RallyProject {
        /// `add` or `remove`
        action: String,
        /// The project's story prefix, such as RAL
        prefix: String,
        #[arg(long)]
        note: String,
    },
    /// Add a session to the open rally by its Marshal nickname, or remove one (RAL-110). Only those
    /// who may open a rally may do it. `--succeeds` confirms a session as a restart of a listed one.
    RallySession {
        /// `add` or `remove`.
        action: String,
        /// The session's Marshal nickname, such as mellow-weevil.
        nickname: String,
        /// With `add`: the session this one is a restart of, which confirms the succession.
        #[arg(long)]
        succeeds: Option<String>,
        #[arg(long)]
        note: String,
    },
    /// Record a major event of the open rally (RAL-104), such as an incident that took the teams'
    /// time: a one-line headline, how serious it was, and what backs it. Declared, and shown in the
    /// viewer's report box, newest first.
    Event {
        /// One line saying what happened.
        #[arg(long)]
        headline: String,
        /// notice or incident.
        #[arg(long, value_parser = ["notice", "incident"])]
        severity: String,
        /// What backs it: a record number, pull request, commit or file. Repeat for each.
        #[arg(long = "backing")]
        backing: Vec<String>,
    },
    /// The operator's inbox (RAL-146): everything waiting on the operator, urgent first, then
    /// oldest first: operator items, and open questions to the operator. Read-only without a
    /// subcommand. See docs/inbox.md
    Inbox {
        /// Closed items too, after the open ones.
        #[arg(long)]
        all: bool,
        #[command(subcommand)]
        action: Option<InboxAction>,
    },
    /// Send a message to every team in the open rally, through its room on Marshal, which wakes
    /// them (RAL-233). Only those who may open a rally may, and only through a service started
    /// with --rally-rooms.
    Broadcast {
        /// What to say, up to 4000 characters.
        text: String,
    },
    /// List the rallies, newest first, and the one that's open (RAL-76).
    Rallies {
        /// Show them as they stood after this record.
        #[arg(long)]
        as_of: Option<u64>,
    },
    /// End a hold, condition or grant, saying why (RAL-64).
    EndStanding {
        /// Its record number, as `hold`, `condition`, `grant` or `brief` gave it.
        standing: u64,
        #[arg(long)]
        note: String,
    },
    /// Your team's next story (RAL-56): its own sent-back work, then shelved stories the operator
    /// has answered, then the first free story in roadmap order. Read-only: it says what to run
    /// to record a skip or a shelve. See docs/next.md.
    Next {
        #[arg(long, env = "RALLY_TEAM")]
        team: String,
        /// The roadmap to pick from. Without it, the projects list's path for --prefix, or for the
        /// project whose repo is this checkout's origin, and otherwise docs/roadmap.md (RAL-145).
        /// With no such file, or no stories in it, the ledger's own stories are picked from
        /// (RAL-277).
        #[arg(long)]
        roadmap: Option<PathBuf>,
        /// The story ID prefix, such as RAL. Without it, the one most of the roadmap's stories use.
        #[arg(long)]
        prefix: Option<String>,
        /// The projects list that gives each project's roadmap path, instead of projects.json
        /// beside the pairing or the built-in list.
        #[arg(long)]
        projects: Option<PathBuf>,
    },
    /// Take the next free story number for a prefix, as a new ready story with a title (RAL-55).
    /// Prints the story's ID. Two teams asking at once get different numbers. IDs written by hand
    /// with `ready` still work.
    NewStory {
        /// The prefix, such as RAL.
        prefix: String,
        #[arg(long)]
        title: String,
        /// The prefix's roadmap, so a number already written there isn't handed out. Without it,
        /// the projects list's path for the prefix, and otherwise docs/roadmap.md (RAL-145).
        #[arg(long)]
        roadmap: Option<PathBuf>,
        /// The GitHub repository, as owner/repo, whose open pull requests' roadmaps are read too
        /// (RAL-68). Defaults to this checkout's `origin` on github.com.
        #[arg(long)]
        repo: Option<String>,
        /// The projects list that gives each project's roadmap path, instead of projects.json
        /// beside the pairing or the built-in list.
        #[arg(long)]
        projects: Option<PathBuf>,
        /// The leg of the open rally the story serves, such as 2 (RAL-212).
        #[arg(long)]
        leg: Option<String>,
    },
    /// Prompts for the watchman from Marshal's roster and Rally's records (RAL-7): each row of the
    /// design's stall table that holds for a team, and whether every team is waiting at once.
    /// Read-only. Prompts, never conclusions. See docs/stalls.md.
    Stalls {
        /// The projects, with each one's `team` and `sessions`, instead of the defaults.
        #[arg(long)]
        projects: Option<PathBuf>,
        /// How long a claim, or the whole ledger, can go without a record before it counts as
        /// quiet. No length has been agreed with the operator, so it has no default; it's the
        /// same setting as `rally wake --quiet-after`.
        #[arg(long, env = "RALLY_WAKE_QUIET_AFTER", value_parser = parse_window)]
        quiet_after: Option<u64>,
        /// A heavy-run lock file, as `flock <lock> <command>` takes it: flag it if its holder, or
        /// anything under it, is stopped or a zombie (RAL-75). Repeatable. A `*` or `?` in the
        /// file name takes every matching file, such as every slot of a pool (RAL-163). Linux only.
        #[arg(long)]
        lock: Vec<PathBuf>,
        /// With --lock: also flag a holder that's been running at least this long and whose whole
        /// process tree used almost no CPU over --cpu-sample, as possibly hung (RAL-163). No length
        /// has been agreed with the operator, so it has no default, and without it nothing is
        /// sampled.
        #[arg(long, value_parser = parse_window)]
        hung_after: Option<u64>,
        /// How long to sample each lock holder's CPU use for --hung-after.
        #[arg(long, value_parser = parse_window, default_value = "5s")]
        cpu_sample: u64,
        /// With --lock: the waiting directory of a fair slot pool such as dsm-heavy's, where each
        /// waiter holds a file locked, instead of the one beside the pattern's slots
        /// (`/tmp/discosim-heavy*.lock` keeps `/tmp/discosim-heavy.waiting`). Each held slot's owner
        /// and each waiter, by owner, are read from it (RAL-188).
        #[arg(long)]
        queue: Option<PathBuf>,
        /// With --lock, for a fair slot pool's queue: how long a waiter may wait while another owner
        /// holds more slots, before it's an `unfair_slot_wait` prompt (RAL-188).
        #[arg(long, value_parser = parse_window, default_value = "10m")]
        queue_wait_after: u64,
        /// Print nothing when there's nothing to ask and everything needed was read, for a cron
        /// line (RAL-164). When something couldn't be read (the roster, a roadmap or other read, a
        /// lock file), it says what on a line each and fails, so a broken run can't read as
        /// all the agents being quiet (RAL-174).
        #[arg(long)]
        prompts_only: bool,
        #[command(flatten)]
        digest: DigestCheck,
    },
    /// Wake idle teams with their next story (RAL-54): for each team in the projects list with
    /// sessions mapped to it, idle (or its claim quiet) with a ready story, send one digest through
    /// Marshal, at most once per interval. Without a sender in RALLY_ROSTER_FROM, or with
    /// --report-only, it only reports. See docs/wake.md.
    Wake {
        /// The projects, with each one's `team` and `sessions`, instead of the defaults.
        #[arg(long)]
        projects: Option<PathBuf>,
        /// How long a claim can go without a record before its team counts as quiet, as agreed
        /// with the operator. Without it, only idle teams are woken.
        #[arg(long, env = "RALLY_WAKE_QUIET_AFTER", value_parser = parse_window)]
        quiet_after: Option<u64>,
        /// The least time between two digests to one team, as agreed with the operator. Without
        /// it, nothing is sent.
        #[arg(long, env = "RALLY_WAKE_INTERVAL", value_parser = parse_window)]
        interval: Option<u64>,
        /// Run a pass this often, until stopped. Without it, one pass.
        #[arg(long, value_parser = parse_window)]
        every: Option<u64>,
        /// Where to keep when each team was last woken. Defaults to wake.json beside the pairing.
        #[arg(long)]
        state_file: Option<PathBuf>,
        /// Report only: send nothing.
        #[arg(long)]
        report_only: bool,
    },
    /// Shelve a story whose question to the operator has had no answer within the window agreed
    /// with the operator, so your team can take its next story (RAL-56). The service checks the
    /// window against its own clock.
    Shelve {
        /// The record number of the blocker on the operator that holds the question.
        blocker: u64,
        #[arg(long, env = "RALLY_TEAM")]
        team: String,
    },
    /// Each team's track record as plain facts: stories verified, stories sent back and what was
    /// missing, and problems reported, which for now are the blockers it raised.
    TrackRecord {
        team: Option<String>,
        /// Show them as they stood after this record.
        #[arg(long)]
        as_of: Option<u64>,
        /// For the list: the teams after this one, as the last page's `next` gave it.
        #[arg(long)]
        after: Option<String>,
    },
    /// List open blockers, with what each waits on and its chain; with --all, closed ones too.
    Blockers {
        #[arg(long)]
        all: bool,
        /// Show them as they stood after this record.
        #[arg(long)]
        as_of: Option<u64>,
        /// The blockers after this record number, as the last page's `next` gave it.
        #[arg(long)]
        after: Option<String>,
    },
    /// Ask for a read of a story at a commit before it's merged. Open until a verify or send-back
    /// answers it, or it's withdrawn.
    RequestRead {
        story: String,
        /// The full hash of the commit to read.
        #[arg(long)]
        commit: String,
        #[arg(long)]
        note: String,
    },
    /// Withdraw a read you requested, or with --as-verifier, any requested read.
    WithdrawRead {
        story: String,
        /// The record that requested it, as `show` lists it.
        #[arg(long)]
        request: u64,
        #[arg(long)]
        note: String,
        #[arg(long)]
        as_verifier: bool,
    },
    /// Record that a story's work was merged at a commit. Allowed in any state and changes none;
    /// it doesn't say who merged, since every session shares one GitHub account.
    Merge {
        story: String,
        /// The full hash of the merged commit.
        #[arg(long)]
        commit: String,
        /// How many seconds to wait for a CI run on the merged commit to appear before saying it
        /// hasn't started yet (RAL-178); 0 reads once.
        #[arg(long, default_value_t = 8, value_parser = clap::value_parser!(u64).range(0..=60))]
        ci_wait: u64,
        /// Record it without checking that the commit is on the repository's default branch
        /// (RAL-220), such as for a backfill or while GitHub is down. Without it, a commit the
        /// local checkout (after a fetch) or GitHub says isn't on the default branch is refused,
        /// and so is one neither can say. The record keeps that it wasn't confirmed. In a project
        /// with no GitHub remote, a commit that isn't on its default branch is still marked so.
        #[arg(long)]
        unconfirmed: bool,
    },
    /// Record a batch of commits gated together, a "train" (RAL-157): `start` with its cars, the
    /// base it was built on and the tip the gate runs on; `end` it when it lands, fails or is
    /// abandoned. Only those who may open a rally may write these. Declared: it changes no story's
    /// state, so record each landing with `rally merge` too. `rally brief --watchman` shows the
    /// open batches first. Prints the record number of a start, which its end names.
    Batch {
        /// `start` or `end`.
        action: String,
        /// For start: the project's story prefix, such as DSM.
        #[arg(long)]
        project: Option<String>,
        /// For start: a car, as STORY@COMMIT (the commit its team sent) or STORY@COMMIT@PICKED (and
        /// the sha it became on the batch). Repeat for each, up to 30.
        #[arg(long = "car")]
        cars: Vec<String>,
        /// For start: the sha the batch was built on.
        #[arg(long)]
        base: Option<String>,
        /// For start: the one sha the gate runs on.
        #[arg(long)]
        tip: Option<String>,
        /// For start: the record number of a batch still gating that this one is built on.
        #[arg(long)]
        on_batch: Option<u64>,
        /// For start: how long the gate is expected to take, such as 50m; past it, the brief asks
        /// whether the gate is alive.
        #[arg(long, value_parser = parse_window)]
        expect: Option<u64>,
        /// For start: where the gate's log is.
        #[arg(long)]
        log: Option<String>,
        /// For end: the start's record number.
        #[arg(long)]
        batch: Option<u64>,
        /// For end: it landed, at this sha.
        #[arg(long, conflicts_with_all = ["failed", "abandoned"])]
        landed: Option<String>,
        /// For end: it failed.
        #[arg(long, conflicts_with = "abandoned")]
        failed: bool,
        /// For end: the gate stopped without an answer.
        #[arg(long)]
        abandoned: bool,
        /// For end: the gate's log (RAL-162). Rally hashes it and reads its result lines itself,
        /// and the service refuses it unless it names the batch's tip as the commit it ran on.
        /// Recorded as declared: the log as you keep it, with no retention promised.
        #[arg(long)]
        gate_log: Option<PathBuf>,
        #[arg(long)]
        note: String,
    },
    /// Withdraw a story whose work was dropped (RAL-214): from any state to dropped, which is
    /// terminal, or with --ready back to ready with no team holding it. It ends the claim, the
    /// assignment and any reads asked for; the history, the merge and the leg stay. Only those who
    /// may open a rally may do it. A dropped story is reopened by another withdraw, with --ready.
    Withdraw {
        story: String,
        /// Why: what dropped it, and who decided.
        #[arg(long)]
        note: String,
        /// Free it as ready rather than drop it.
        #[arg(long)]
        ready: bool,
    },
    /// Assign a story to a team (RAL-130), or with --end end its assignment. Normally the
    /// watchman's, once the project's roadmap is cleared (RAL-129); the service takes it only from
    /// those who may open a rally. Declared: it claims nothing and confers no authority, and
    /// `rally next` offers the team its assigned stories ahead of roadmap order. A newer
    /// assignment replaces it, and the story's merge ends it.
    Assign {
        story: String,
        #[arg(long)]
        team: String,
        #[arg(long)]
        note: String,
        /// End the story's assignment to --team.
        #[arg(long)]
        end: bool,
    },
    /// Record that you read the commit merged for a Verified story, when it isn't one the
    /// verification covers (RAL-85), such as a head that took a merge of main after the read. It's
    /// your own read, shown beside the verification; anyone who isn't an author can write it,
    /// including a watchman after the one who verified.
    ReadMerged {
        story: String,
        /// The story's latest recorded merge: its full hash, or an abbreviation that the checkout
        /// in the current directory expands to one commit. The full hash is
        /// recorded.
        #[arg(long)]
        commit: String,
        #[arg(long)]
        note: String,
        /// Your own team (RAL-57).
        #[arg(long, env = "RALLY_TEAM")]
        team: Option<String>,
    },
    /// Annotate an earlier record, which stays in the history, and optionally set the state.
    Correct {
        story: String,
        /// The record being corrected.
        #[arg(long)]
        corrects: u64,
        #[arg(long)]
        note: String,
        #[arg(long, value_parser = parse_state)]
        state: Option<State>,
        /// Your team, needed to set the state of a story your team holds.
        #[arg(long)]
        team: Option<String>,
        /// Record this as a verifier's correction, needed to move a story into or out of Verified
        /// or Sent back.
        #[arg(long)]
        as_verifier: bool,
        /// The full hash of the commit you read, needed with --state verified.
        #[arg(long)]
        commit: Option<String>,
    },
    /// Check the ledger for tampering. Fails if there's a problem. Save the head it prints somewhere
    /// else, and pass it back later with --expect.
    Check {
        /// A head saved earlier, as SEQ:HASH.
        #[arg(long, value_parser = parse_head)]
        expect: Option<Head>,
    },
    /// Before a deploy, run by the NEW build: recheck a backup directory from `rally backup` and
    /// replay every record in it, with no Postgres or service. Exits 0 when every record applies,
    /// 2 when this build is older than the ledger (a change kind or field it doesn't know), 3 when
    /// a record is refused under this build's rules, and 1 for anything else. See docs/service.md.
    ReplayCheck {
        #[arg(long)]
        from: PathBuf,
        /// The head the backup should reach, as SEQ:HASH, from the pull's output. Read here
        /// rather than by the argument parser, whose refusals exit 2, which means something else.
        #[arg(long)]
        expect: Option<String>,
    },
    /// From another machine, through the service: pull what's new into a backup directory, after
    /// rechecking it. Refuses, writing nothing, if the service's ledger no longer extends the
    /// backup's saved head. See docs/service.md.
    Backup {
        /// The backup directory, made private if it's new.
        #[arg(long)]
        to: PathBuf,
        /// When the service can't be reached, say the backup is overdue past this many hours.
        #[arg(long, default_value_t = 24.0)]
        max_age_hours: f64,
    },
    /// List the ledger's backups, or put it back as it was in one. What it holds now is kept too.
    // With --db and --head-file it fills a new, empty ledger instead: docs/service.md.
    #[command(after_help = "\
Advanced: with --db and --head-file before `restore`, naming a new, empty ledger, it restores a backup \
folder into that one and checks it. It refuses a ledger that already exists.")]
    Restore {
        /// The backup to go back to: its name, such as 2026-12-30, or its folder. Without it, lists them.
        #[arg(long)]
        from: Option<PathBuf>,
    },
    /// On the service's host, with --db: accept the current head after a lost or damaged head file.
    /// Refuses a broken chain. This also accepts any removal `check` was reporting, so compare with a
    /// head saved elsewhere first.
    AdoptHead,
    /// Declare your team's state: available, working, blocked or resting. A resting team isn't
    /// woken by `rally wake`.
    TeamState {
        team: String,
        #[arg(value_parser = parse_status)]
        status: TeamStatus,
        /// The story this is about, if any.
        #[arg(long)]
        story: Option<String>,
        /// Needed when blocked: what you're blocked on.
        #[arg(long)]
        note: Option<String>,
    },
    /// Show each team's declared state, or one team with its history.
    Teams {
        team: Option<String>,
        /// Show the state as it stood after this record.
        #[arg(long)]
        as_of: Option<u64>,
        /// For the list: the entries after this one, as the last page's `next` gave it.
        #[arg(long)]
        after: Option<String>,
        /// For a history: the entries before this record, as the last page's `earlier` gave it.
        #[arg(long)]
        before: Option<u64>,
    },
    /// The ledger's records, oldest first, one JSON object per line: `{"seq", "hash", "record"}`
    /// (RAL-245). For sweeps: the whole ledger is a few dozen reads of the export. Every page from
    /// --after on is read, and --change and --since are applied to each record. Not `rally record`,
    /// which is one team's history.
    Records {
        /// Start after this record.
        #[arg(long, default_value_t = 0)]
        after: u64,
        /// Only these changes, such as merge or new_story; comma-separated or given again.
        #[arg(long, value_delimiter = ',')]
        change: Vec<String>,
        /// Only records at or after this time: milliseconds since the epoch, an RFC 3339 time such
        /// as 2026-12-17T06:00:00-05:00, or a span back from now such as 12h or 2d.
        #[arg(long)]
        since: Option<String>,
    },
    /// Everything recorded about a team, oldest first: its declared states, its stories' records
    /// while it held them, and blockers by or on it, each with teams' annotations beside it (RAL-19).
    Record {
        team: String,
        /// Show it as it stood after this record.
        #[arg(long)]
        as_of: Option<u64>,
        /// The records after this one, as the last page's `next` gave it.
        #[arg(long)]
        after: Option<String>,
    },
    /// As a team, annotate an earlier record that names it, to correct it or disagree (RAL-19). It
    /// changes nothing else, and is shown beside the original.
    Annotate {
        /// The record being annotated.
        #[arg(long)]
        corrects: u64,
        #[arg(long)]
        team: String,
        #[arg(long)]
        note: String,
        /// On your own verification in force: a commit you also read, such as the head of a
        /// second pull request the story merged in (RAL-67). Repeatable. Only the verification's
        /// own credential and name can add one.
        #[arg(long = "also-read")]
        also_read: Vec<String>,
    },
    /// Before moving a branch: every story the commits in a range name must be verified (RAL-70).
    /// Lists each story named with its state, and fails if any is sent back, unverified, or not
    /// in the ledger under a prefix the ledger uses. Reads only commit messages.
    Gate {
        /// The commits to check, as git takes them, such as 19cc9d1..origin/main.
        range: String,
        /// The checkout to read the commits from.
        #[arg(long, default_value = ".")]
        repo: PathBuf,
        /// A story the range only mentions, such as one a commit files on the roadmap: listed,
        /// and not refused. Repeatable.
        #[arg(long)]
        allow: Vec<String>,
    },
    /// Whether a head is the change that was verified, re-based (RAL-170). Observed, recording
    /// nothing: the verified commit's change against its merge base with main, and the head's
    /// against its merge base with main's tip, compared patch by patch. Says "same change" only
    /// when they're identical, names the files and hunks that differ, and names separately any
    /// merge into the head that resolved a conflict. Local git first, GitHub as the fallback.
    Rebased {
        /// The story whose verified commit is compared.
        story: String,
        /// The head to compare, a full commit.
        #[arg(long)]
        head: String,
        /// The checkout to read the commits from.
        #[arg(long, default_value = ".")]
        checkout: PathBuf,
        /// The branch the head merges into.
        #[arg(long, default_value = "main")]
        base: String,
        /// For a story in parts, before its close: compare this part's verified commit.
        #[arg(long)]
        part: Option<u32>,
        /// Compare with this commit instead of the ledger's verified one, to replay a check after
        /// the fact (RAL-177). Said in the output; nothing is recorded.
        #[arg(long)]
        verified: Option<String>,
    },
    /// Wait until every check on a pull request's head, or on a commit, has finished, and say
    /// whether each passed (RAL-185). Observed, recording nothing. It waits for every check that ran
    /// on the base branch's tip or is on the head (GitHub's check runs and commit statuses, such as
    /// ci-local's), unless --check names them. A pull request's head is pinned when the wait starts. Exits 0 when every
    /// check passed, 1 on a check that didn't, 3 when the pull request's head moved, 4 at the
    /// timeout. See docs/wait-green.md.
    WaitGreen {
        /// A pull request's number, or a full commit.
        target: String,
        /// The repository, as owner/repo.
        #[arg(long)]
        repo: String,
        /// For a pull request: the head it must be at, a full commit; it ends with 3 at once if not.
        #[arg(long)]
        head: Option<String>,
        /// For a commit: the branch whose tip says which checks to wait for.
        #[arg(long, default_value = "main")]
        base: String,
        /// A check to wait for, by name (repeat for each), instead of those on the base's tip.
        #[arg(long = "check")]
        checks: Vec<String>,
        /// How long to wait in all. The local checks run one pull request at a time, so a queue can be long.
        #[arg(long, default_value = "3h", value_parser = parse_window)]
        timeout: u64,
        /// How often to read the checks again.
        #[arg(long, default_value = "30s", value_parser = parse_window)]
        every: u64,
    },
    /// Show the state of every story, or one story with its history.
    Show {
        story: Option<String>,
        /// Show the state as it stood after this record.
        #[arg(long)]
        as_of: Option<u64>,
        /// For the list: the entries after this one, as the last page's `next` gave it.
        #[arg(long)]
        after: Option<String>,
        /// For a history: the entries before this record, as the last page's `earlier` gave it.
        #[arg(long)]
        before: Option<u64>,
        /// One top-level state per story and no history (RAL-72).
        #[arg(long, conflicts_with = "before")]
        brief: bool,
        /// Print one field alone as plain text: state, team, submitted_by, verified_commit or
        /// merged_commit. For the list, one `ID<tab>value` line per story (RAL-72).
        #[arg(long, conflicts_with_all = ["brief", "before"])]
        field: Option<String>,
    },
}

fn parse_state(text: &str) -> Result<State, String> {
    serde_json::from_value(json!(text)).map_err(|_| {
        format!("{text:?} isn't a state: ready, claimed, in_review, verified or sent_back")
    })
}

fn parse_head(text: &str) -> Result<Head, String> {
    let (seq, hash) = text.split_once(':').ok_or("expected SEQ:HASH")?;
    let valid = hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit());
    match seq.parse() {
        Ok(seq) if valid => Ok(Head {
            seq,
            hash: hash.to_owned(),
        }),
        _ => Err("expected SEQ:HASH".to_owned()),
    }
}

fn parse_status(text: &str) -> Result<TeamStatus, String> {
    serde_json::from_value(json!(text))
        .map_err(|_| format!("{text:?} isn't a state: available, working, blocked or resting"))
}

/// Escapes what can move a terminal or disguise text: controls, including C1 and DEL, and invisible
/// and direction characters. JSON doesn't escape most of these, and they can only be in its strings,
/// where `\\uXXXX` means the same thing, so JSON output stays valid and unchanged in meaning.
fn escape_for_terminal(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for c in text.chars() {
        let invisible = matches!(
            c,
            '\u{ad}' | '\u{61c}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}'
                | '\u{2060}'..='\u{2069}' | '\u{feff}'
        );
        if (c.is_control() && c != '\n') || invisible {
            escaped.push_str(&format!("\\u{:04x}", u32::from(c)));
        } else {
            escaped.push(c);
        }
    }
    escaped
}

/// `text` without its story numbers, such as " (RAL-76)" or " (RAL-7, RAL-164)" (RAL-280). They're
/// for whoever changes the code; to anyone else a number means nothing.
fn without_story_numbers(text: &str) -> String {
    let is_story = |word: &str| {
        word.split_once('-').is_some_and(|(prefix, number)| {
            !prefix.is_empty()
                && prefix.chars().all(|c| c.is_ascii_uppercase())
                && number.starts_with(|c: char| c.is_ascii_digit())
                && number.chars().all(|c| c.is_ascii_alphanumeric())
        })
    };
    let mut out = String::new();
    let mut rest = text;
    while let Some(open) = rest.find(" (") {
        let inside = &rest[open + 2..];
        let end = inside.find(')');
        match end {
            Some(end) if inside[..end].split(", ").all(is_story) => {
                out.push_str(&rest[..open]);
                rest = &inside[end + 1..];
            }
            _ => {
                out.push_str(&rest[..open + 2]);
                rest = inside;
            }
        }
    }
    out + rest
}

/// `text` with Rally's own documents, such as `docs/wake.md`, as links: a download has none of them
/// (RAL-322). They're at this program's own commit, so that they fit it, or on main when it has none.
/// `docs/roadmap.md` stays, since it's the person's own.
fn with_doc_links(text: &str) -> String {
    let at = rally::COMMIT.get(..12).unwrap_or("main");
    let mut out = String::new();
    let mut rest = text;
    while let Some(start) = rest.find("docs/") {
        let name = &rest[start + 5..];
        let end = name
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-'))
            .unwrap_or(name.len());
        out.push_str(&rest[..start]);
        if end > 0 && name[end..].starts_with(".md") && &name[..end] != "roadmap" {
            out.push_str("https://github.com/Castor-o7/rally/blob/");
            out.push_str(at);
            out.push('/');
        }
        out.push_str("docs/");
        rest = name;
    }
    out + rest
}

/// `command` and its subcommands, with no story numbers in their help, and links to the documents.
fn plain_help(mut command: clap::Command) -> clap::Command {
    let plain = |text: Option<&clap::builder::StyledStr>| {
        text.map(|text| with_doc_links(&without_story_numbers(&text.to_string())))
    };
    if let Some(about) = plain(command.get_about()) {
        command = command.about(about);
    }
    if let Some(about) = plain(command.get_long_about()) {
        command = command.long_about(about);
    }
    command
        .mut_args(|mut arg| {
            if let Some(help) = plain(arg.get_help()) {
                arg = arg.help(help);
            }
            if let Some(help) = plain(arg.get_long_help()) {
                arg = arg.long_help(help);
            }
            arg
        })
        .mut_subcommands(plain_help)
}

/// Tells `rally head`'s rule whose repositories are the person's own, from the projects list. A list
/// that can't be read is left to the command that needs it.
fn own_repositories(config: Option<PathBuf>) {
    let list = config_path(config)
        .and_then(|config| default_projects_file(&config))
        .ok()
        .flatten()
        .and_then(|path| std::fs::read_to_string(path).ok())
        .and_then(|text| web::parse_projects(&text).ok());
    rally::head::set_owners(&list.map(|(projects, _)| projects).unwrap_or_default());
}

/// Plain `rally` where it can't show a session, such as Claude Code's `!`, a script or a pipe (RAL-316).
const NO_TERMINAL: &str = "\
Rally needs a terminal of its own, and there isn't one here. Nothing was started.
Open a terminal, go to your project's folder and type: rally

These work here too, except those marked *, which ask questions and need a terminal:
  rally status   see what's running
  rally view     open the dashboard, while Rally is running
  rally stop     stop Rally; everything recorded is kept
  rally setup *  choose the agent, the number of teams and more
  rally key *    add, replace or remove an API key
  rally --help   the other everyday commands, and how to list them all
";

/// What `rally --help` says (RAL-322): what a person types. `rally --help --all` has the rest.
const EVERYDAY_HELP: &str = "\
Rally runs a team of coding agents on your project, and shows you how the work is going.

To start, go to your project's folder in a terminal and type: rally

Every day:
  rally                start Rally, or come back to it
  rally status         see what's running
  rally view           open the dashboard, while Rally is running
  rally attach team-1  show one agent's session in this terminal
  rally stop           stop Rally; everything recorded is kept

Now and then:
  rally setup          choose the agent, the number of teams and more
  rally key            add, replace or remove an API key
  rally restart        restart one background part, if `rally status` shows it failing
  rally restore        list the ledger's backups, or go back to one

  rally <command> --help   more about one command
  rally --help --all       every command, including those the agents use
";

/// The commands [`EVERYDAY_HELP`] names. Options for writing to the ledger mean nothing to them.
const EVERYDAY: [&str; 8] = [
    "status", "view", "attach", "stop", "setup", "key", "restart", "restore",
];

/// Whether the words after `rally` ask for the help of every command: `--help --all`, or `help --all`.
fn asks_for_all_help(words: &[std::ffi::OsString]) -> bool {
    let all = |word: &std::ffi::OsString| word == "--all";
    let help = |word: &std::ffi::OsString| word == "--help" || word == "-h" || word == "help";
    words.iter().any(all)
        && words.iter().any(help)
        && words.iter().all(|word| all(word) || help(word))
}

/// Where an everyday command's help puts the options most people never need.
const ADVANCED: &str = "Advanced options";

/// Rally's commands, as its help shows them.
fn commands() -> clap::Command {
    let mut command = plain_help(Cli::command());
    let global: Vec<_> = command
        .get_arguments()
        .filter(|arg| arg.is_global_set())
        .map(|arg| arg.clone().hide(true))
        .collect();
    for name in EVERYDAY {
        command = command.mut_subcommand(name, |sub| sub.args(&global));
    }
    command
}

/// The commands about Rally on this computer (RAL-273), or `None` when it's another one.
fn launcher(command: Option<&Command>, with_db: bool) -> Option<Result<(), String>> {
    use rally::{home::Home, launch, parts, settings::Settings, setup};
    let run =
        |act: &dyn Fn(&Home) -> Result<(), String>| Some(Home::from_env().and_then(|h| act(&h)));
    match command {
        None => run(&launch::start),
        Some(Command::Setup { yes: true }) => run(&|home| setup::defaults(home).map(drop)),
        Some(Command::Setup { yes: false }) => run(&|home| {
            if !launch::at_a_terminal() {
                return Err("`rally setup` asks questions, so type it in a terminal; `rally setup --yes` takes the usual answers".to_owned());
            }
            // Settings that can't be read are what `setup` is there to replace.
            setup::run(home, Settings::load(home).unwrap_or_default()).map(drop)
        }),
        Some(Command::Key { nothing }) => run(&|home| {
            if !nothing.is_empty() {
                return Err(
                    "type `rally key` alone, and it asks for the key. If that was your key, \
                            it's now in your shell's history"
                        .to_owned(),
                );
            }
            if !launch::at_a_terminal() {
                return Err("`rally key` asks for the key, so type it in a terminal".to_owned());
            }
            setup::change_key(home)
        }),
        Some(Command::WithKey {
            agent,
            variable,
            command,
        }) => run(&|home| Err(key::become_with_key(home, agent, variable, command))),
        Some(Command::MarshalShim { shim, args }) => {
            run(&|home| Err(rally::own_marshal::OwnMarshal::of(home).become_shim(shim, args)))
        }
        Some(Command::ReadKey { agent }) => run(&|home| {
            let key = key::read(home, agent)?
                .ok_or("Rally has no API key for this agent. Type `rally key` to add one")?;
            println!("{}", key.reveal());
            Ok(())
        }),
        Some(Command::SawPrompt) => run(&launch::saw_prompt),
        Some(Command::SawSession) => run(&launch::saw_session),
        Some(Command::Attach { who }) => run(&|home| launch::attach_named(home, who.as_deref())),
        Some(Command::Status { json }) => run(&|home| {
            let mut status = launch::status(home)?;
            status["stopped_with_rally"] = json!(launch::stopped_with_rally(home));
            // The check before this one, for the Lamplighter itself.
            let last = last_check::read(home);
            let now_ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |since| since.as_millis() as i64);
            if std::env::var("RALLY_NAME").is_ok_and(|name| name == launch::LAMPLIGHTER) {
                // Not being able to keep it is no reason to hide the status.
                let _ = last_check::note(home, &status, now_ms);
            }
            let project = status["project"].as_str().map(Path::new);
            let room = rally::room::measure(home.root(), project);
            if *json {
                status["last_check"] = json!(last);
                status["computer"] = room.json();
                println!("{status:#}");
            } else {
                print!("{}", launch::status_words(&status));
                print!(
                    "{}{}",
                    room.words(),
                    last_check::words(last.as_ref(), now_ms)
                );
            }
            Ok(())
        }),
        Some(Command::Stop { teams }) => run(&|home| {
            println!("{}", launch::stop(home, *teams)?);
            Ok(())
        }),
        Some(Command::Restart { part }) => run(&|home| launch::restart(home, part.as_deref())),
        Some(Command::Restore { from }) if !with_db => run(&|home| {
            let from = from.as_deref().map(|from| from.to_string_lossy());
            println!("{}", parts::restore(home, from.as_deref())?);
            Ok(())
        }),
        Some(Command::KeepBackups) => run(&parts::keep_backups),
        Some(Command::KeepChecks) => run(&rally::checks::keep),
        Some(Command::Begin {
            name,
            projects,
            teams,
            ..
        }) => run(&|home| {
            let open = name.as_deref().map(|name| (name, projects.as_slice()));
            println!("{:#}", launch::begin(home, open, *teams)?);
            Ok(())
        }),
        Some(_) => None,
    }
}

fn main() -> ExitCode {
    let words: Vec<_> = std::env::args_os().skip(1).collect();
    let commands = commands();
    if asks_for_all_help(&words) {
        println!(
            "{}",
            commands.clone().render_long_help().to_string().trim_end()
        );
        return ExitCode::SUCCESS;
    }
    let matches = commands.override_help(EVERYDAY_HELP).get_matches();
    let mut cli = Cli::from_arg_matches(&matches).unwrap_or_else(|error| error.exit());
    // Alone, and typed by a person: anything else without a command is a mistake.
    if cli.command.is_none() && words.is_empty() && !rally::launch::at_a_terminal() {
        eprint!("{NO_TERMINAL}");
        std::process::exit(2);
    }
    if cli.command.is_none() && !words.is_empty() {
        eprintln!("rally: that has options but no command. `rally --help` lists the commands");
        return ExitCode::from(2);
    }
    if let Some(done) = launcher(cli.command.as_ref(), cli.ledger.db.is_some()) {
        return match done {
            Ok(()) => ExitCode::SUCCESS,
            Err(why) => {
                eprintln!("rally: {}", escape_for_terminal(&why));
                ExitCode::FAILURE
            }
        };
    }
    let Some(command) = cli.command.take() else {
        return ExitCode::from(2);
    };
    own_repositories(cli.config.clone());
    if let Command::SessionStart {
        team,
        verbose,
        harness,
        hook,
        session_id,
        cwd,
    } = &command
    {
        let harness = rally::session::Harness::parse(harness.as_deref());
        // The hook's input: one JSON object with the session's id and folder (RAL-152).
        let input: Value = if *hook {
            let mut text = String::new();
            let _ = std::io::Read::read_to_string(
                &mut std::io::Read::take(std::io::stdin(), 64 * 1024),
                &mut text,
            );
            serde_json::from_str(&text).unwrap_or(Value::Null)
        } else {
            Value::Null
        };
        let session = session_id
            .clone()
            .or_else(|| input["session_id"].as_str().map(str::to_owned));
        let folder = cwd
            .clone()
            .or_else(|| input["cwd"].as_str().map(str::to_owned));
        // After a compact, clear or resume, the hook runs again in the same conversation, so it
        // isn't a restart, and no earlier session is looked for (RAL-152).
        let continuing = matches!(
            input["source"].as_str(),
            Some("compact" | "clear" | "resume")
        );
        let who = session.zip(folder).map(|(id, cwd)| (id, cwd, continuing));
        session_start(cli.config.clone(), team.as_deref(), *verbose, harness, who);
        return ExitCode::SUCCESS;
    }
    if let Command::Head { remote, local } = &command {
        return match rally::head::head(Path::new("."), remote.as_deref(), *local) {
            Ok(out) => {
                println!("{}", escape_for_terminal(&out));
                ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("rally head: {}", escape_for_terminal(&error));
                ExitCode::FAILURE
            }
        };
    }
    if let Command::CheckGithubToken {
        github_token_file,
        repo,
        pull,
    } = &command
    {
        return match check_github_token(github_token_file, repo, *pull) {
            Ok(out) => {
                println!("{}", escape_for_terminal(&out));
                ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("rally: {}", escape_for_terminal(&error));
                ExitCode::FAILURE
            }
        };
    }
    if let Command::WaitGreen {
        target,
        repo,
        head,
        base,
        checks,
        timeout,
        every,
    } = &command
    {
        return match wait_green(
            target,
            repo,
            head.as_deref(),
            base,
            checks,
            *timeout,
            *every,
        ) {
            Ok((code, out)) => {
                let text = serde_json::to_string_pretty(&out).unwrap_or_default();
                println!("{}", escape_for_terminal(&text));
                ExitCode::from(code)
            }
            Err(error) => {
                eprintln!("rally: {}", escape_for_terminal(&error));
                ExitCode::from(2)
            }
        };
    }
    if let Command::ReplayCheck { from, expect } = &command {
        let expect = match expect.as_deref().map(parse_head).transpose() {
            Ok(expect) => expect,
            Err(error) => {
                eprintln!(
                    "rally: --expect: {}",
                    escape_for_terminal(&error.to_string())
                );
                return ExitCode::FAILURE;
            }
        };
        let check = rally::backup::replay_check(from, expect.as_ref());
        let text = serde_json::to_string_pretty(&check).unwrap_or_default();
        println!("{}", escape_for_terminal(&text));
        return ExitCode::from(check.code);
    }
    if let Command::Roster = &command {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.as_millis() as i64);
        return match rally::shims::roster_now(&rally::shims::from_env(), now_ms) {
            Ok(roster) => {
                let text = serde_json::to_string_pretty(&roster).unwrap_or_default();
                println!("{}", escape_for_terminal(&text));
                ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("rally: {}", escape_for_terminal(&error));
                ExitCode::FAILURE
            }
        };
    }
    if let Command::Levi { repo, levi } = &command {
        return match rally::levi::read(levi, repo) {
            Ok(out) => {
                let text = serde_json::to_string_pretty(&out).unwrap_or_default();
                println!("{}", escape_for_terminal(&text));
                ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("rally: {}", escape_for_terminal(&error.to_string()));
                ExitCode::FAILURE
            }
        };
    }
    match run(cli, command) {
        // Nothing to say prints nothing, not an empty line (RAL-164, for cron).
        Ok(output) if output.is_empty() => ExitCode::SUCCESS,
        Ok(output) => {
            println!("{}", escape_for_terminal(&output));
            ExitCode::SUCCESS
        }
        Err(error) => {
            if let Some(said) = rate_limited(error.as_ref()) {
                eprintln!("rally: {}", escape_for_terminal(&said));
                return ExitCode::from(EXIT_RATE_LIMITED);
            }
            eprintln!("rally: {}", escape_for_terminal(&error.to_string()));
            ExitCode::FAILURE
        }
    }
}

/// The exit code of a command the service's rate limit refused even after one wait (RAL-244):
/// sysexits' EX_TEMPFAIL, so a script can tell "try again later" from a real failure.
const EXIT_RATE_LIMITED: u8 = 75;

/// What to say for an error that's the rate limit's refusal (RAL-244), with when to retry; `None`
/// for any other error.
fn rate_limited(error: &(dyn std::error::Error + 'static)) -> Option<String> {
    let refused = error.downcast_ref::<rally::retry::Refused>()?;
    if refused.status != 429 {
        return None;
    }
    let when = refused
        .retry_after_ms
        .map_or("in a few seconds".to_owned(), |ms| {
            format!("in {} s", ms.div_ceil(1000))
        });
    Some(format!(
        "the service is rate-limiting this credential ({}); waited once and was refused again; \
         retry {when}",
        refused.reason
    ))
}

/// `rally wait-green` (RAL-185): pins the head, reads which checks to expect from the base's tip
/// unless they're named, and waits. Gives the exit code and what to print; `Err` is a usage error.
fn wait_green(
    target: &str,
    repo: &str,
    head: Option<&str>,
    base: &str,
    named: &[String],
    timeout_ms: u64,
    every_ms: u64,
) -> Result<(u8, Value), String> {
    if !rally::evidence::valid_repo(repo) {
        return Err(format!("{repo:?} isn't owner/repo"));
    }
    let full = rally::ledger::is_full_commit;
    if head.is_some_and(|sha| !full(sha)) {
        return Err("--head takes a full commit".into());
    }
    let pr: Option<u64> = target.parse().ok().filter(|_| !full(target));
    let (pinned, base) = match pr {
        Some(number) => {
            // RAL-238: a merged or closed pull request gets no more checks; waiting on one only
            // held the watcher to its timeout.
            if let Some(state) = web::pr_closed_state(repo, number)? {
                let state = state.to_lowercase();
                let ended = rally::wait_green::Ended::NotOpen(state.clone());
                let out = json!({
                    "kind": "observed", "recorded": false, "verdict": ended.word(), "pr": number,
                    "repo": repo, "state": state,
                    "said": format!("pull request {number} is {state}, so there's nothing to wait for"),
                });
                return Ok((ended.code(), out));
            }
            let (now, base) = web::pr_head_and_base(repo, number)?;
            if let Some(wanted) = head.filter(|wanted| *wanted != now) {
                let out = json!({
                    "kind": "observed", "recorded": false, "verdict": "moved", "pr": number,
                    "head": wanted, "moved_to": now,
                    "said": format!("pull request {number} is at {now}, not {wanted}"),
                });
                return Ok((3, out));
            }
            (now, base)
        }
        None if full(target) => (target.to_owned(), base.to_owned()),
        None => {
            return Err(format!(
                "{target:?} is neither a pull request's number nor a full commit"
            ));
        }
    };
    let (expected, expected_from) = if named.is_empty() {
        // The tip and its first parent: just after a merge, the tip's own local statuses may not
        // have been posted yet, and the parent's long have.
        let tip = web::branch_tip(repo, &base)?;
        let parent = web::first_parent(repo, &tip)?;
        let mut on_base = Vec::new();
        for commit in std::iter::once(&tip).chain(parent.as_ref()) {
            on_base.push(web::commit_checks(repo, commit)?);
        }
        (
            rally::wait_green::expected_names(&on_base),
            format!(
                "the checks that ran on {base}'s tip, {tip}, and its first parent (not those skipped there)"
            ),
        )
    } else {
        (named.to_vec(), "--check".to_owned())
    };
    // RAL-351: without --check, every check gates, hosted and local/*. With it, a local/* it doesn't
    // name is reported only.
    let only = (!named.is_empty()).then_some(named);
    // RAL-238: say up front what it waits for and when it gives up, so a watcher left running
    // says how long it will hold.
    eprintln!(
        "rally wait-green: waiting on {pinned} for {}{}; {}",
        if expected.is_empty() {
            "the checks on it".to_owned()
        } else {
            expected.join(", ")
        },
        if only.is_some() {
            "; any other local/* is reported, not waited for"
        } else {
            ""
        },
        rally::wait_green::gives_up_at(std::time::SystemTime::now(), timeout_ms)
    );
    let head_now = |number: u64| move || web::pr_now(repo, number);
    let pr_head = pr.map(head_now);
    // The wait sees only what gates; a local/* that --check didn't name is kept aside, as of the
    // latest read, for the report.
    let reported = std::cell::RefCell::new(Vec::<rally::wait_green::Check>::new());
    let checks = || {
        web::commit_checks(repo, &pinned).map(|all| {
            let (aside, gating): (Vec<_>, Vec<_>) = all
                .into_iter()
                .partition(|check| rally::wait_green::reported_only(check, only));
            *reported.borrow_mut() = aside;
            gating
        })
    };
    let sleep = std::thread::sleep;
    let reads = rally::wait_green::Reads {
        head_now: pr_head
            .as_ref()
            .map(|f| f as &dyn Fn() -> Result<rally::wait_green::PrNow, String>),
        checks: &checks,
        sleep: &sleep,
    };
    let (ended, mut out) = rally::wait_green::wait(
        &pinned,
        &expected,
        &reads,
        Duration::from_millis(timeout_ms),
        Duration::from_millis(every_ms),
    );
    out["repo"] = json!(repo);
    if let Some(number) = pr {
        out["pr"] = json!(number);
    }
    out["expected"] = json!(expected);
    out["expected_from"] = json!(expected_from);
    let reported = reported.into_inner();
    if only.is_some() {
        out["reported_only"] = json!(
            reported
                .iter()
                .map(|check| json!({"name": check.name, "state": check.state, "url": check.url}))
                .collect::<Vec<_>>()
        );
        // A finished local red must be impossible to miss, though it wasn't named.
        let reds = rally::wait_green::finished_red(&reported);
        out["local_red"] = json!(reds.iter().map(|check| &check.name).collect::<Vec<_>>());
        for red in &reds {
            eprintln!(
                "rally wait-green: {} {}; a local check --check didn't name, but look: {}",
                red.name,
                if red.state == "failure" {
                    "failed".to_owned()
                } else {
                    format!("ended {}", red.state)
                },
                red.url.as_deref().unwrap_or("(no address given)")
            );
        }
    }
    Ok((ended.code(), out))
}

/// `rally check-github-token`: whether the token can merge, by trying to on a head that can't
/// match (RAL-18). Succeeds only when the merge is refused for want of access.
fn check_github_token(path: &Path, repo: &str, pull: u64) -> Result<String, String> {
    let token = read_github_token(path)?;
    let github = rally::evidence::GitHub::new(token);
    let probe = github.probe_merge(repo, pull)?;
    let out = json!({"repo": repo, "pull": pull, "probe": probe});
    let text = serde_json::to_string_pretty(&out).unwrap_or_default();
    match probe {
        rally::evidence::MergeProbe::Refused { .. } => Ok(text),
        rally::evidence::MergeProbe::CanWrite { .. } => Err(format!(
            "the token got past GitHub's access check, so it can write; nothing merged.\n{text}"
        )),
        rally::evidence::MergeProbe::Unclear { .. } => Err(format!(
            "GitHub's answer doesn't show whether the token can write.\n{text}"
        )),
    }
}

/// `rally session-start`: the block, or nothing at all. Never fails.
fn session_start(
    config: Option<PathBuf>,
    team: Option<&str>,
    verbose: bool,
    harness: rally::session::Harness,
    who: Option<(String, String, bool)>,
) {
    let quiet = |why: &str| {
        if verbose {
            eprintln!("rally session-start: {why}");
        }
    };
    let started = std::time::Instant::now();
    // RAL-152: who this session is, tied to its Marshal nickname by its own transcript or the
    // roster, and where the project's transcripts and scratchpads are.
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let found = who
        .as_ref()
        .zip(home.as_ref())
        .and_then(|((id, cwd, continuing), home)| {
            let slug = rally::resume::project_slug(cwd);
            let dir = home.join(".claude/projects").join(&slug);
            let transcript = dir.join(format!("{id}.jsonl"));
            // Marshal's own hook runs beside this one at a session's start, so the session may not
            // be on the roster or tagged in its transcript yet: asked again, for up to 1.5 s.
            let until = std::time::Instant::now() + std::time::Duration::from_millis(1_500);
            let tie = loop {
                let roster = marshal_roster(std::time::Duration::from_millis(700));
                if let Some(tie) = rally::resume::identify(&transcript, id, roster.as_ref()) {
                    break tie;
                }
                if std::time::Instant::now() >= until {
                    return None;
                }
                std::thread::sleep(std::time::Duration::from_millis(250));
            };
            let scratch = std::env::temp_dir()
                .join(format!("claude-{}", rustix::process::getuid().as_raw()))
                .join(&slug);
            Some((tie, dir, scratch, id.clone(), *continuing))
        });
    let tied = found.as_ref().map(|((nickname, _), ..)| nickname.as_str());
    let Some(team) = team.filter(|t| !t.trim().is_empty()).or(tied) else {
        return quiet("no team: pass --team or set RALLY_TEAM, or run it as the hook (--hook)");
    };
    let path = match config_path(config) {
        Ok(path) => path,
        Err(error) => return quiet(&error.to_string()),
    };
    let Ok(text) = std::fs::read_to_string(&path) else {
        return quiet(&format!("no pairing at {}", path.display()));
    };
    let Ok(pairing) = serde_json::from_str::<Pairing>(&text) else {
        return quiet(&format!("{} can't be read", path.display()));
    };
    match rally::session::fetch(&pairing, rally::session::DEADLINE) {
        Ok((stories, blockers)) => {
            // The open rally and its roadmaps (RAL-131), in what's left of the deadline.
            let left = rally::session::DEADLINE.saturating_sub(started.elapsed());
            let context = rally::session::fetch_rally(&pairing, left);
            // What the operator ticked off of this team's items (RAL-146), in what's left.
            let left = rally::session::DEADLINE.saturating_sub(started.elapsed());
            let inbox = rally::session::fetch_inbox(&pairing, left);
            let now = now_ms().unwrap_or(0);
            // RAL-152: what a restart needs to resume, read-only, in what's left.
            let resume = match &found {
                Some(((nickname, tie), dir, scratch, id, continuing)) => {
                    let earlier_of = |name: &str| {
                        (!continuing)
                            .then(|| rally::resume::earlier_session(dir, name, id, scratch, now))
                            .flatten()
                    };
                    // An earlier session under this nickname, else (RAL-201) the earlier
                    // nickname a confirmed succession in the open rally names. Nothing else ties
                    // two nicknames: never a session's name or folder.
                    let mut earlier = earlier_of(nickname);
                    let via = if earlier.is_none() && !continuing {
                        context
                            .as_ref()
                            .and_then(|c| rally::resume::succession(&c.sessions, nickname))
                    } else {
                        None
                    };
                    if let Some(via) = &via {
                        earlier = earlier_of(&via.earlier);
                    }
                    let whose = via
                        .as_ref()
                        .map_or(nickname.as_str(), |v| v.earlier.as_str());
                    let left = rally::session::DEADLINE.saturating_sub(started.elapsed());
                    let records = rally::session::fetch_record(&pairing, whose, left);
                    rally::resume::lines(
                        nickname,
                        tie,
                        via.as_ref(),
                        earlier.as_ref(),
                        &records,
                        &stories,
                        now,
                    )
                }
                None => Vec::new(),
            };
            // RAL-171: conditions in force naming the team's stories, and its verified pull
            // requests fallen behind their base, each in what's left of the deadline.
            let left = rally::session::DEADLINE.saturating_sub(started.elapsed());
            let standings = rally::session::fetch_standings(&pairing, left);
            let mut about_stories = rally::session::condition_lines(
                team,
                &stories,
                standings.as_ref().map_err(String::as_str),
            );
            let left = rally::session::DEADLINE.saturating_sub(started.elapsed());
            about_stories.extend(behind_lines(team, &stories, left));
            // RAL-187: projects whose merges pass a gate, not a pull request's checks, from the
            // projects list beside the pairing; unreadable, every project is taken as by PR.
            let gated = projects_text(None, &path)
                .ok()
                .and_then(|text| web::parse_projects(&text).ok())
                .map(|(projects, _)| {
                    projects
                        .into_iter()
                        .filter(|p| p.gate.is_some())
                        .map(|p| p.prefix)
                        .collect()
                })
                .unwrap_or_default();
            let extra = rally::session::Extra {
                resume,
                about_stories,
                gated,
            };
            println!(
                "{}",
                rally::session::render_in(
                    team,
                    &stories,
                    &blockers,
                    harness,
                    context.as_ref(),
                    inbox.as_ref().map(|inbox| (inbox, now)),
                    &extra,
                )
            )
        }
        Err(error) => quiet(&escape_for_terminal(&error)),
    }
}

/// The team's verified, unmerged stories whose open pull request has fallen behind its base
/// (RAL-171), read through `gh` as the digest's RAL-105 section reads it, within `limit`: past
/// it, one line says it couldn't be checked in time, and nothing waits on `gh` longer.
fn behind_lines(
    team: &str,
    stories: &serde_json::Map<String, Value>,
    limit: std::time::Duration,
) -> Vec<String> {
    let own: serde_json::Map<String, Value> = stories
        .iter()
        .filter(|(_, row)| row["team"].as_str() == Some(team))
        .filter(|(_, row)| row["state"] == "verified" && row["merged"] != true)
        .map(|(id, row)| (id.clone(), row.clone()))
        .collect();
    if own.is_empty() {
        return Vec::new();
    }
    if limit.is_zero() {
        return vec![
            "- Whether your verified pull requests are behind their base couldn't be \
                     checked in time (rally digest says it)"
                .into(),
        ];
    }
    let (send, receive) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let stories = json!({ "stories": own });
        let _ = send.send(rally::digest::behind_base(
            &stories,
            &web::open_prs,
            &web::behind_by,
        ));
    });
    match receive.recv_timeout(limit) {
        Ok(lines) => lines
            .into_iter()
            .map(|line| line.replace(" [observed]", " (observed, through gh)"))
            .collect(),
        Err(_) => vec![
            "- Whether your verified pull requests are behind their base couldn't be \
                        checked in time (rally digest says it)"
                .into(),
        ],
    }
}

/// Marshal's roster, read from its daemon within `limit`, or `None` (RAL-152, RAL-199). Read-only.
/// Read only when `RALLY_ROSTER_FROM` lists it, as it does by default.
fn marshal_roster(limit: std::time::Duration) -> Option<Value> {
    if !rally::shims::from_env()
        .iter()
        .any(|source| source == rally::marshal::SOURCE)
    {
        return None;
    }
    rally::marshal::roster_at(&rally::marshal::daemon_address(), limit).ok()
}

/// The pairing at `path`, for commands that only work through the service.
fn read_pairing(path: &Path) -> Result<Pairing, Box<dyn std::error::Error>> {
    let text = std::fs::read_to_string(path)
        .map_err(|_| format!("no pairing at {}: run `rally pair`", path.display()))?;
    Ok(serde_json::from_str(&text).map_err(|_| format!("{} can't be read", path.display()))?)
}

/// `ssh-keygen -Y sign` over `statement` in the designation namespace, with the key at `key` (a
/// public key file, signed through the SSH agent, such as Secretive's).
fn ssh_sign(key: &Path, statement: &str) -> Result<String, Box<dyn std::error::Error>> {
    use std::io::Write;
    use std::process::Stdio;
    let mut child = std::process::Command::new("ssh-keygen")
        .args([
            "-q",
            "-Y",
            "sign",
            "-n",
            rally::designation::NAMESPACE,
            "-f",
        ])
        .arg(key)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|e| format!("ssh-keygen can't be run: {e}"))?;
    child
        .stdin
        .take()
        .ok_or("ssh-keygen's input")?
        .write_all(statement.as_bytes())?;
    let out = child.wait_with_output()?;
    if !out.status.success() {
        return Err("ssh-keygen didn't sign it, so nothing was recorded".into());
    }
    Ok(String::from_utf8(out.stdout)?)
}

/// Where reads and writes go.
enum Backend {
    /// Directly on the ledger's database, on the host.
    File(Box<Store>),
    Service(Pairing),
}

impl Backend {
    /// Writes go through the writer lock. Reads go straight to Postgres, read-only.
    fn choose(
        location: Option<&Location>,
        config: &Path,
        write: bool,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        if let Some(location) = location {
            let store = if write {
                Store::open(location)?
            } else {
                Store::open_read_only(location)?
            };
            return Ok(Self::File(Box::new(store)));
        }
        let text = std::fs::read_to_string(config).map_err(|_| {
            format!(
                "no pairing at {}: run `rally pair`, or use --db on the host",
                config.display()
            )
        })?;
        Ok(Self::Service(serde_json::from_str(&text).map_err(
            |_| format!("{} can't be read", config.display()),
        )?))
    }

    /// One page of a read, as a value.
    fn read_value(
        &self,
        path: &str,
        as_of: Option<u64>,
        page: &Page,
        local: impl FnOnce(&rally::ledger::Ledger, &Page) -> Result<Value, String>,
    ) -> Result<Value, Box<dyn std::error::Error>> {
        Ok(match self {
            Self::File(store) => store.with_ledger(as_of, |ledger| local(ledger, page))??,
            Self::Service(pairing) => {
                let mut query = Vec::new();
                if let Some(seq) = as_of {
                    query.push(format!("as_of={seq}"));
                }
                if let Some(after) = &page.after {
                    query.push(format!("after={}", encode(after)));
                }
                if let Some(before) = page.before {
                    query.push(format!("before={before}"));
                }
                let path = if query.is_empty() {
                    path.to_owned()
                } else if path.contains('?') {
                    format!("{path}&{}", query.join("&"))
                } else {
                    format!("{path}?{}", query.join("&"))
                };
                let reply = client::request(pairing, "GET", &path, None, &[])?;
                reply_value(&reply)?
            }
        })
    }

    fn read(
        &self,
        path: &str,
        as_of: Option<u64>,
        page: &Page,
        local: impl FnOnce(&rally::ledger::Ledger, &Page) -> Result<Value, String>,
    ) -> Result<String, Box<dyn std::error::Error>> {
        let value = self.read_value(path, as_of, page, local)?;
        Ok(serde_json::to_string_pretty(&value)?)
    }

    /// Every page of a list, up to `max_pages`, merged into one map under `field`, and whether
    /// there was more than that.
    fn read_all(
        &self,
        path: &str,
        field: &str,
        max_pages: usize,
        local: impl Fn(&rally::ledger::Ledger, &Page) -> Result<Value, String>,
    ) -> Result<(Value, bool), Box<dyn std::error::Error>> {
        self.read_all_as_of(path, None, field, max_pages, local)
    }

    /// [`Self::read_all`] as of a past record, if one is given. The field may be a map, whose
    /// pages are merged, or a list, whose pages are joined in order.
    fn read_all_as_of(
        &self,
        path: &str,
        as_of: Option<u64>,
        field: &str,
        max_pages: usize,
        local: impl Fn(&rally::ledger::Ledger, &Page) -> Result<Value, String>,
    ) -> Result<(Value, bool), Box<dyn std::error::Error>> {
        let mut page = Page::default();
        let mut merged = serde_json::Map::new();
        let mut listed: Vec<Value> = Vec::new();
        let mut is_list = false;
        let mut first: Option<Value> = None;
        let finish = |first: Option<Value>, merged, listed, is_list| {
            let mut value = first.unwrap_or_default();
            value[field] = if is_list {
                Value::Array(listed)
            } else {
                Value::Object(merged)
            };
            value
        };
        for _ in 0..max_pages {
            let value = self.read_value(path, as_of, &page, &local)?;
            if let Some(entries) = value[field].as_object() {
                merged.extend(entries.clone());
            } else if let Some(entries) = value[field].as_array() {
                is_list = true;
                listed.extend(entries.iter().cloned());
            }
            let next = value["next"].as_str().map(str::to_owned);
            first.get_or_insert(value);
            match next {
                Some(next) => page.after = Some(next),
                None => return Ok((finish(first, merged, listed, is_list), false)),
            }
        }
        Ok((finish(first, merged, listed, is_list), true))
    }
}

/// The most pages of stories that `rally gate` reads.
const GATE_PAGES: usize = 50;

/// The most pages of stories, and of blockers, that `rally next` reads.
const NEXT_PAGES: usize = 20;

/// `rally next`: the pick, worked out here, where the roadmap is (RAL-56).
/// What the pick reads from the ledger: stories, every blocker and the operator's away hour, all
/// as of the service's clock, with the service's operator window.
struct PickRead {
    stories: Value,
    blockers: Vec<Value>,
    away: Value,
    now_ms: i64,
    window_ms: Option<u64>,
    incomplete: bool,
    /// Set when the service is older than RAL-56 and gave no time, so this machine's was used.
    local_clock: bool,
}

impl PickRead {
    fn read(backend: &Backend) -> Result<Self, Box<dyn std::error::Error>> {
        let (stories, more_stories) =
            backend.read_all("/v1/stories", "stories", NEXT_PAGES, |ledger, page| {
                views::stories(ledger, None, page)
            })?;
        let mut blockers = Vec::new();
        let mut page = Page::default();
        let mut more_blockers = true;
        let mut away = Value::Null;
        let mut now_ms = None;
        for _ in 0..NEXT_PAGES {
            // Every page after the first is judged at the first page's instant, the service's.
            let path = match now_ms {
                Some(at_ms) => format!("/v1/blockers/all?at_ms={at_ms}"),
                None => "/v1/blockers/all".to_owned(),
            };
            let at_ms = now_ms;
            let value = backend.read_value(&path, None, &page, |ledger, page| match at_ms {
                Some(at_ms) => views::blockers_at(ledger, true, page, at_ms),
                None => views::blockers(ledger, true, page),
            })?;
            blockers.extend(value["blockers"].as_array().cloned().unwrap_or_default());
            // The first page's clock, the service's, decides everything time-based in the pick.
            if now_ms.is_none() {
                now_ms = value["now_ms"].as_i64();
                if value["operator_away_active"] == true {
                    away = value["operator_away"].clone();
                }
            }
            match value["next"].as_str() {
                Some(next) => page.after = Some(next.to_owned()),
                None => {
                    more_blockers = false;
                    break;
                }
            }
        }
        // The window is the service's, so what's due here is what it will accept.
        let window_ms = match backend {
            Backend::File(_) => None,
            Backend::Service(pairing) => reply_value(&client::request(
                pairing,
                "GET",
                "/v1/whoami",
                None,
                &[],
            )?)?["operator_window_ms"]
                .as_u64(),
        };
        let local_clock = now_ms.is_none();
        let now_ms = now_ms.unwrap_or_else(|| {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_millis() as i64)
        });
        Ok(Self {
            stories,
            blockers,
            away,
            now_ms,
            window_ms,
            incomplete: more_stories || more_blockers,
            local_clock,
        })
    }

    fn pick(&self, team: &str, items: &[rally::next::Item]) -> Value {
        let empty = serde_json::Map::new();
        let ledger = rally::next::Ledger {
            stories: self.stories["stories"].as_object().unwrap_or(&empty),
            blockers: &self.blockers,
            away: Some(&self.away).filter(|away| !away.is_null()),
        };
        let mut result = rally::next::pick(team, items, &ledger, self.window_ms, self.now_ms);
        if self.local_clock {
            result["clock"] = json!(
                "The service is older than RAL-56 and gave no time, so this machine's clock was used."
            );
        }
        if self.incomplete {
            result["incomplete"] = json!(
                "The ledger has more stories or blockers than were read, so this pick may be \
                 wrong: check `rally show` and `rally blockers` before taking it."
            );
        }
        result
    }
}

/// The most times `new-story` tries the next number when another team takes it first.
const NEW_STORY_TRIES: usize = 20;

/// A submit or amend record (RAL-71).
fn submission(
    story: &str,
    team: &str,
    evidence: &str,
    untested: Option<String>,
    amend: bool,
    part: Option<u32>,
    of: Option<u32>,
) -> (Kind, Value) {
    let mut body = json!({"change": "submit", "story": story, "team": team, "evidence": evidence});
    if let Some(untested) = untested {
        body["untested"] = json!(untested);
    }
    if amend {
        body["amend"] = json!(true);
    }
    if let Some(part) = part {
        body["part"] = json!(part);
    }
    if let Some(of) = of {
        body["of"] = json!(of);
    }
    (Kind::Declared, body)
}

/// Checks evidence at submit (RAL-71): it must be `owner/repo@<full commit>`, and for a story whose
/// prefix the projects list, name that project's repository. Caught here, a typo costs a retry
/// rather than a send-back.
fn check_evidence(
    story: &str,
    evidence: &str,
    projects: Option<&Path>,
    config: &Path,
) -> Result<(), Box<dyn std::error::Error>> {
    let file = match projects {
        Some(path) => Some(path.to_owned()),
        None => default_projects_file(config)?,
    };
    let text = match &file {
        Some(path) => std::fs::read_to_string(path).map_err(|error| {
            format!(
                "couldn't read the projects list {}: {error}",
                path.display()
            )
        })?,
        None => DEFAULT_PROJECTS.to_owned(),
    };
    let projects: Vec<Project> =
        projects_from(&text).map_err(|error| format!("the projects list isn't usable: {error}"))?;
    match evidence_problem(story, evidence, &projects) {
        Some(problem) => Err(problem.into()),
        None => Ok(()),
    }
}

/// Why `evidence` won't do for `story`, if it won't (RAL-71).
fn evidence_problem(story: &str, evidence: &str, projects: &[Project]) -> Option<String> {
    let (repo, _) = match rally::evidence::parse(evidence) {
        Ok(parsed) => parsed,
        // A commit in a local repository (RAL-278), which must be this folder's.
        Err(_) if let Some((_, commit)) = rally::evidence::parse_local(evidence) => {
            return local_commit_problem(&commit);
        }
        // It ends with what to do here. An agent copies an example, and takes an override it's
        // offered (RAL-365); `--help` has both.
        Err(why) => {
            let why = if why.contains("owner/repo") {
                "the evidence doesn't name a repository and a full commit"
            } else {
                &why
            };
            let here = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            let form = rally::head::form(&here)
                .map(|form| format!(", which is {form} here"))
                .unwrap_or_default();
            return Some(format!(
                "{why}: commit your work, then give what `rally head` prints{form}"
            ));
        }
    };
    let prefix = story.split_once('-').map_or(story, |(prefix, _)| prefix);
    if let Some(project) = projects
        .iter()
        .find(|project| project.prefix.eq_ignore_ascii_case(prefix))
        && !project.repo.eq_ignore_ascii_case(&repo)
    {
        return Some(format!(
            "the evidence names {repo}, but {prefix} stories are in {}: check the repository's \
             spelling, or give --projects with the right repo for {prefix}",
            project.repo
        ));
    }
    None
}

/// Why `commit`, from a local repository, can't be recorded from this folder, if it can't
/// (RAL-278): the service can't see it, so the only check there is is that it's here.
fn local_commit_problem(commit: &str) -> Option<String> {
    let here = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    (!rally::merge_check::has_commit(&here, commit)).then(|| {
        format!(
            "this folder's git repository has no commit {commit}: run this in the project, or in a \
             worktree of it"
        )
    })
}

/// Why `commit` can't be verified for a story submitted with `evidence`, if it can't (RAL-373): it's neither what
/// the team submitted nor built on it. The service has no copy of the project, so only this command can look.
/// Evidence that names no commit, and a commit the service will refuse for its form, are left to the service.
fn not_submitted(evidence: &str, commit: &str) -> Option<String> {
    let submitted = rally::evidence::commit_of(evidence)?;
    if !rally::ledger::is_full_commit(commit) {
        return None;
    }
    let here = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    match rally::merge_check::built_on(&here, &submitted, commit) {
        Some(true) => None,
        Some(false) => Some(format!(
            "The team submitted {submitted}. {commit} isn't that one, and isn't built on it. Read what the \
             team submitted and verify that. If the work has moved to another commit, the team records it \
             first with `rally amend`."
        )),
        None => Some(format!(
            "Can't tell whether {commit} is built on {submitted}, which the team submitted: this copy of \
             the project doesn't have both. Run `git fetch`, then verify again."
        )),
    }
}

/// `owner/repo` from a github.com remote URL, in https or ssh form.
fn github_repo(url: &str) -> Option<String> {
    let rest = url
        .trim()
        .strip_prefix("https://github.com/")
        .or_else(|| url.trim().strip_prefix("git@github.com:"))
        .or_else(|| url.trim().strip_prefix("ssh://git@github.com/"))?;
    let repo = rest.trim_end_matches('/').trim_end_matches(".git");
    rally::evidence::valid_repo(repo).then(|| repo.to_owned())
}

/// This checkout's `origin`, as `owner/repo`, if it's on github.com.
fn origin_repo() -> Option<String> {
    std::process::Command::new("git")
        .args(["remote", "get-url", "origin"])
        .output()
        .ok()
        .and_then(|out| github_repo(&String::from_utf8_lossy(&out.stdout)))
}

/// The roadmap `rally next` and `rally new-story` read, and where its path came from (RAL-145):
/// `--roadmap`; else the projects list's path for `prefix`, or, without a prefix, for the project
/// whose repo is this checkout's origin; else `docs/roadmap.md`. A projects list that's there
/// but can't be read is an error, never a quiet fall back.
fn roadmap_path(
    roadmap: Option<PathBuf>,
    prefix: Option<&str>,
    projects: Option<&Path>,
    config: &Path,
    origin: impl FnOnce() -> Option<String>,
) -> Result<(PathBuf, String), Box<dyn std::error::Error>> {
    if let Some(roadmap) = roadmap {
        return Ok((roadmap, "--roadmap".to_owned()));
    }
    let file = match projects {
        Some(path) => Some(path.to_owned()),
        None => default_projects_file(config)?,
    };
    let text = match &file {
        Some(path) => std::fs::read_to_string(path)
            .map_err(|e| format!("couldn't read the projects list {}: {e}", path.display()))?,
        None => DEFAULT_PROJECTS.to_owned(),
    };
    let list: Vec<Project> =
        projects_from(&text).map_err(|error| format!("the projects list isn't usable: {error}"))?;
    let source = file.map_or_else(
        || "the built-in projects list".to_owned(),
        |path| path.display().to_string(),
    );
    let found = match prefix {
        Some(prefix) => list
            .iter()
            .find(|project| project.prefix.eq_ignore_ascii_case(prefix))
            .map(|project| (project, format!("{source}, for {}", project.prefix))),
        None => origin().and_then(|repo| {
            list.iter()
                .find(|project| project.repo.eq_ignore_ascii_case(&repo))
                .map(|project| (project, format!("{source}, for {repo}")))
        }),
    };
    Ok(match found {
        Some((project, from)) => (PathBuf::from(&project.path), from),
        None => (
            PathBuf::from("docs/roadmap.md"),
            "the default: no project in the projects list matched".to_owned(),
        ),
    })
}

/// What the service read of open pull requests' roadmaps (RAL-68), or why it couldn't.
fn open_pull_ids(backend: &Backend, repo: Option<&str>, roadmap: &Path, prefix: &str) -> Value {
    let not = |reason: &str| json!({"checked": false, "reason": reason});
    let Backend::Service(pairing) = backend else {
        return not("on the host there's no GitHub token: run it through the service");
    };
    let repo = match repo {
        Some(repo) => Some(repo.to_owned()),
        None => origin_repo(),
    };
    let Some(repo) = repo else {
        return not("no GitHub repository: give --repo owner/repo");
    };
    let Some(path) = roadmap.to_str().filter(|p| rally::evidence::valid_path(p)) else {
        return not("the roadmap isn't a plain path inside the repository");
    };
    let query = format!(
        "/v1/open-ids?repo={}&path={}&prefix={}",
        encode(&repo),
        encode(path),
        encode(prefix)
    );
    match client::request(pairing, "GET", &query, None, &[])
        .map_err(|e| e.to_string())
        .and_then(|reply| reply_value(&reply).map_err(|e| e.to_string()))
    {
        Ok(value) => value,
        Err(error) => not(&format!("the service couldn't be asked: {error}")),
    }
}

/// `rally new-story`: the next free number for `prefix`, above every one in the ledger and in the
/// roadmap, written in one append. If another team takes it first, the ledger refuses and this
/// tries the next (RAL-55).
///
/// `roadmap` is the local roadmap and the GitHub repository whose open pull requests' roadmaps are
/// read too, if given.
fn new_story(
    prefix: &str,
    title: &str,
    (roadmap, repo): (&Path, Option<&str>),
    location: Option<&Location>,
    config: &Path,
    name: Option<&str>,
    credential: Option<&str>,
) -> Result<String, Box<dyn std::error::Error>> {
    if prefix.is_empty() || !prefix.chars().all(|c| c.is_ascii_uppercase()) {
        return Err(format!("{prefix:?} isn't a prefix: capital letters, such as RAL").into());
    }
    let name = name.ok_or("--as or RALLY_NAME is needed to write")?;
    // A roadmap that isn't there has no numbers to avoid. Its story files count (RAL-251).
    let written = rally::roadmap_d::read_local(roadmap)
        .map(|text| {
            rally::next::items(&text, prefix)
                .iter()
                .filter_map(|item| item.id.split_once('-')?.1.parse::<u64>().ok())
                .max()
                .unwrap_or(0)
        })
        .unwrap_or(0);
    let lead = format!("{prefix}-");
    let backend = Backend::choose(location, config, true)?;
    let (stories, _) = backend.read_all("/v1/stories", "stories", NEXT_PAGES, |ledger, page| {
        views::stories(ledger, None, page)
    })?;
    let mut highest = stories["stories"]
        .as_object()
        .map(|rows| {
            rows.keys()
                .filter_map(|id| id.strip_prefix(&lead)?.parse::<u64>().ok())
                .max()
                .unwrap_or(0)
        })
        .unwrap_or(0)
        .max(written);
    // Numbers written in open pull requests' roadmaps aren't handed out either (RAL-68).
    let open = open_pull_ids(&backend, repo, roadmap, prefix);
    if open["checked"] == true {
        highest = highest.max(open["highest"].as_u64().unwrap_or(0));
    }
    for _ in 0..NEW_STORY_TRIES {
        let story = format!("{prefix}-{}", highest + 1);
        let body = json!({"change": "new_story", "story": story, "title": title});
        let outcome: Result<Value, String> = match &backend {
            Backend::File(store) => {
                let credential = credential
                    .ok_or("--credential or RALLY_CREDENTIAL is needed to write with --db")?;
                let source = Source {
                    credential: credential.to_owned(),
                    declared_name: Some(name.to_owned()),
                    request: None,
                };
                let record = Record::new(Kind::Declared, source, now_ms()?, body)?;
                store
                    .append(&record)
                    .map(|seq| json!({"recorded": seq}))
                    .map_err(|e| e.to_string())
            }
            Backend::Service(pairing) => {
                let request = json!({"kind": Kind::Declared, "declared_name": name, "body": body})
                    .to_string();
                let reply = client::request(pairing, "POST", "/v1/records", Some(&request), &[])?;
                reply_value(&reply).map_err(|e| e.to_string())
            }
        };
        match outcome {
            Ok(mut recorded) => {
                recorded["story"] = json!(story);
                recorded["open_pull_requests"] = open;
                return Ok(recorded.to_string());
            }
            // Someone took it first: the refusal says how high the prefix now reaches, so take
            // the next after a short, uneven pause, so that racing writers spread out.
            Err(error) if error.contains("isn't the next free number") => {
                highest = error
                    .rsplit("already reaches ")
                    .next()
                    .and_then(|rest| {
                        rest.trim()
                            .trim_end_matches(|c: char| !c.is_ascii_digit())
                            .parse()
                            .ok()
                    })
                    .unwrap_or(highest + 1)
                    .max(highest + 1);
                let mut jitter = [0u8; 1];
                let _ = getrandom::fill(&mut jitter);
                std::thread::sleep(std::time::Duration::from_millis(
                    5 + u64::from(jitter[0] % 40),
                ));
            }
            Err(error) => return Err(error.into()),
        }
    }
    Err(format!("other teams kept taking {prefix} numbers first; try again").into())
}

/// One pass of `rally wake` (RAL-54).
/// One `rally stalls` report (RAL-7). Gathers what `rally wake` does, plus each team's open
/// blockers, and leaves the judgement to `rally::stall`.
/// RAL-87: whether each watchman in `watchmen` (a designation report's list) has a digest that
/// looks stopped, from the state `rally digest` keeps on this machine.
fn digest_check(check: &DigestCheck, watchmen: &Value, config: &Path, now_ms: i64) -> Value {
    let Some(window_ms) = check.digest_quiet_after else {
        return json!({"checked": false, "reason": "give --digest-quiet-after, with the window the \
                      operator agreed, to check whether each watchman's digest is running"});
    };
    let mut names: Vec<(String, &str)> = watchmen
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|w| Some((w["name"].as_str()?.to_owned(), "designated")))
        .collect();
    if names.is_empty()
        && let Some(name) = &check.digest_watchman
    {
        names.push((name.clone(), "named with --digest-watchman (declared)"));
    }
    let file = check
        .digest_state_file
        .clone()
        .unwrap_or_else(|| config.with_file_name("digest.json"));
    let mut value = json!({"checked": true, "window_ms": window_ms, "state_file": file});
    if names.is_empty() {
        value["warnings"] = json!([]);
        value["note"] = json!("no watchman is designated or named, so there's no digest to check");
        return value;
    }
    let state: Option<std::collections::BTreeMap<String, rally::digest::Kept>> =
        match std::fs::read_to_string(&file) {
            Ok(text) => match serde_json::from_str(&text) {
                Ok(state) => Some(state),
                Err(error) => {
                    value["state_unreadable"] = json!(error.to_string());
                    None
                }
            },
            Err(_) => None,
        };
    value["warnings"] = json!(rally::digest::quiet_warnings(
        &names,
        state.as_ref(),
        window_ms,
        now_ms
    ));
    value
}

/// A projects list, with any field this build doesn't know left out and said on standard error
/// rather than the whole file refused (RAL-164).
fn projects_from(text: &str) -> Result<Vec<Project>, String> {
    let (projects, warnings) = web::parse_projects(text)?;
    for warning in warnings {
        eprintln!("rally: {}", escape_for_terminal(&warning));
    }
    Ok(projects)
}

/// The projects list `rally stalls` and `rally wake` read (RAL-164): the one given, else
/// projects.json beside the pairing as the other commands read it, else the built-in one.
fn projects_text(
    given: Option<&Path>,
    config: &Path,
) -> Result<String, Box<dyn std::error::Error>> {
    let path = match given {
        Some(path) => Some(path.to_owned()),
        None => default_projects_file(config)?,
    };
    match path {
        Some(path) => Ok(std::fs::read_to_string(&path)
            .map_err(|e| format!("can't read {}: {e}", path.display()))?),
        None => Ok(DEFAULT_PROJECTS.to_owned()),
    }
}

/// Each project's `stalls.locks` from the projects list beside the pairing (RAL-191), or why the
/// list couldn't be read.
fn lock_patterns(config: &Path) -> Result<Vec<(String, Vec<PathBuf>)>, String> {
    let text = projects_text(None, config).map_err(|e| e.to_string())?;
    let projects = projects_from(&text)?;
    Ok(projects
        .into_iter()
        .map(|project| {
            let locks = project
                .stalls
                .map(|stalls| stalls.locks.iter().map(PathBuf::from).collect())
                .unwrap_or_default();
            (project.prefix, locks)
        })
        .collect())
}

/// The `builds` section of the watchman's brief (RAL-167): the service's commit by its own word,
/// this CLI's, main's tip, and what's merged but not live, all observed; never fatal to the brief.
fn builds_section(location: Option<&Location>, config: &Path) -> Value {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as i64);
    // Through the service only: on the host with --db there's no service to ask.
    let live: Option<String> = match location {
        Some(_) => None,
        None => read_pairing(config)
            .ok()
            .and_then(|pairing| client::request(&pairing, "GET", "/v1/whoami", None, &[]).ok())
            .and_then(|reply| reply_value(&reply).ok())
            .and_then(|who| who["commit"].as_str().map(str::to_owned)),
    };
    let cli = rally::commit();
    let Some(repo) = rally::builds::own_repo() else {
        return json!({"unread": "this build doesn't name its repository"});
    };
    let main = web::branch_tip(repo, "main");
    let behind = live.as_deref().map(|live| web::compare(repo, live, "main"));
    let staged = live
        .as_deref()
        .zip(cli)
        .filter(|(live, cli)| live != cli)
        .map(|(live, cli)| web::compare(repo, live, cli));
    // What this CLI doesn't have yet (RAL-195).
    let cli_behind = cli
        .zip(main.as_ref().ok())
        .filter(|(cli, main)| cli != main)
        .map(|(cli, _)| web::compare(repo, cli, "main"));
    // What each commit that landed on main changed (RAL-195), read a few at a time; past
    // BUILDS_FILE_READS of them none is read, and the section says so.
    let files = behind
        .as_ref()
        .and_then(|b| b.as_ref().ok())
        .map(|compare| {
            let shas = rally::builds::commits_to_read(compare, BUILDS_FILE_READS)?;
            let mut read = std::collections::HashMap::new();
            for chunk in shas.chunks(8) {
                let results: Vec<_> = std::thread::scope(|scope| {
                    let handles: Vec<_> = chunk
                        .iter()
                        .map(|sha| scope.spawn(move || web::commit_files(repo, sha)))
                        .collect();
                    handles
                        .into_iter()
                        .map(|handle| {
                            handle
                                .join()
                                .unwrap_or_else(|_| Err("the read stopped".to_owned()))
                        })
                        .collect()
                });
                read.extend(chunk.iter().cloned().zip(results));
            }
            Ok(read)
        });
    // The viewer `rally view` started here, by its own run file.
    let run_path = config.with_file_name(view::RUN_FILE);
    let viewer = match view::read_json::<view::Running>(&run_path) {
        Ok(Some(running)) if view::alive(running.pid) => Ok(running.build),
        Ok(_) => Err("no viewer started by `rally view` is running on this machine".to_owned()),
        Err(why) => Err(why),
    };
    rally::builds::section(rally::builds::Read {
        live: live.as_deref(),
        cli,
        main: Some(main),
        behind,
        staged,
        cli_behind,
        files,
        viewer: Some(viewer),
        now_ms: now,
    })
}

/// The most commits whose files the `builds` section reads from GitHub, one request each.
const BUILDS_FILE_READS: usize = 60;

/// `rally rebased` (RAL-170): local git if the checkout has every commit, else GitHub's compares,
/// saying why local git wasn't used; never "same change" when it can't tell.
fn rebased_value(
    detail: &Value,
    part: Option<u32>,
    given: Option<&str>,
    head: &str,
    checkout: &Path,
    base: &str,
) -> Value {
    use rally::rebased;
    let (repo, verified, replay) = match rebased::pick_verified(detail, part, given) {
        Ok(found) => found,
        Err(why) => return rebased::cant_tell(&why),
    };
    if let Some(mut out) = rebased::compared_with_itself(&verified, head) {
        out["verified"] = json!(verified);
        out["head"] = json!(head);
        return out;
    }
    let main = match web::branch_tip(&repo, base) {
        Ok(sha) => sha,
        Err(why) => {
            return rebased::cant_tell(&format!("can't read {base}'s tip on GitHub: {why}"));
        }
    };
    let mut out = match rebased::local(checkout, &verified, head, &main) {
        Ok(out) => out,
        Err(local_why) => {
            // RAL-225: a head already on main is compared from its first parent, as local git
            // does: main's compare with the head says "ahead" or "identical" when it holds it.
            let landed = web::compare(&repo, head, &main)
                .ok()
                .filter(|c| c["status"] == "ahead" || c["status"] == "identical")
                .and_then(|_| web::first_parent(&repo, head).ok().flatten());
            let from = landed.as_deref().unwrap_or(&main);
            let compares = web::compare_files(&repo, from, &verified)
                .and_then(|v| Ok((v, web::compare_files(&repo, from, head)?)));
            let mut out = match compares {
                Ok((v, h)) => rebased::from_github(&v, &h),
                Err(why) => rebased::cant_tell(&format!("GitHub's compare failed: {why}")),
            };
            if let Some(first_parent) = landed {
                out["on_main"] = json!({
                    "first_parent": first_parent,
                    "note": "the head is already on main: compared as the change it brought onto \
                             its first parent, and the verified commit against that first parent",
                });
            }
            out["local_git"] = json!(format!("not used: {local_why}"));
            out
        }
    };
    out["kind"] = json!("observed");
    out["repo"] = json!(repo);
    out["verified"] = json!(verified);
    if let Some(replay) = replay {
        out["verified_given"] = replay;
    }
    out["head"] = json!(head);
    out[base] = json!(main);
    out
}

/// 0xF triage W2, for the digest: whether `landed` brought the same change as `verified`, judged as
/// `rally rebased` judges a head already on main (RAL-225): both compared on GitHub from the landed
/// commit's first parent.
fn same_change_on_github(repo: &str, verified: &str, landed: &str) -> Result<bool, String> {
    if !rally::ledger::is_full_commit(verified) || !rally::ledger::is_full_commit(landed) {
        return Err("compares full commits only".into());
    }
    let from = web::first_parent(repo, landed)?.ok_or("the landed commit has no parent")?;
    let v = web::compare_files(repo, &from, verified)?;
    let h = web::compare_files(repo, &from, landed)?;
    Ok(rally::rebased::from_github(&v, &h)["verdict"] == "same change")
}

/// The designation report: the host's own, unchecked, or the service's.
fn designation_value(
    location: Option<&Location>,
    config: &Path,
) -> Result<Value, Box<dyn std::error::Error>> {
    if let Some(location) = location {
        return Ok(Store::open_read_only(location)?.designation_report(None)?);
    }
    let pairing = read_pairing(config)?;
    reply_value(&client::request(
        &pairing,
        "GET",
        "/v1/designation",
        None,
        &[],
    )?)
}

/// What `rally stalls` was asked to check, beyond where to read (RAL-164).
struct StallOptions<'a> {
    quiet_after: Option<u64>,
    locks: &'a [PathBuf],
    hung: Option<rally::lock_holder::Hung>,
    cpu_sample: u64,
    queue: Option<&'a Path>,
    queue_wait_after: u64,
    prompts_only: bool,
}

fn stalls_pass(
    projects: Option<&Path>,
    location: Option<&Location>,
    config: &Path,
    options: StallOptions,
    digest: &DigestCheck,
) -> Result<String, Box<dyn std::error::Error>> {
    let StallOptions {
        quiet_after,
        locks,
        hung,
        cpu_sample,
        queue,
        queue_wait_after,
        prompts_only,
    } = options;
    // Beside the pairing when not given, as the other commands read it (RAL-164).
    let text = projects_text(projects, config)?;
    let projects: Vec<Project> = projects_from(&text)?;
    let backend = Backend::choose(location, config, false)?;
    let read = PickRead::read(&backend)?;
    let now_ms = read.now_ms;
    let teams = backend.read_value("/v1/teams", None, &Page::default(), |ledger, page| {
        views::teams(ledger, None, page)
    })?;
    // From the daemons in RALLY_ROSTER_FROM, by default Marshal's (RAL-120, RAL-199).
    let (roster, roster_read) = rally::shims::roster_or_note(&rally::shims::from_env());
    let empty = serde_json::Map::new();
    let stories = read.stories["stories"].as_object().unwrap_or(&empty);
    let open: Vec<&Value> = read
        .blockers
        .iter()
        .filter(|blocker| blocker["closed"].is_null())
        .collect();
    // The newest record Rally has seen: on a story, a blocker or a team's state.
    let last_record_ms = stories
        .values()
        .filter_map(|story| story["last_at_ms"].as_i64())
        .chain(read.blockers.iter().filter_map(|b| b["at_ms"].as_i64()))
        .chain(
            teams["teams"]
                .as_object()
                .unwrap_or(&empty)
                .values()
                .filter_map(|team| team["at_ms"].as_i64()),
        )
        .max()
        .unwrap_or(0);
    // RAL-163: with a rally open, its teams are the ones checked: those named when it opened and
    // those holding its stories, each with its own session on the roster (a team is its session's
    // nickname, and a confirmed restart keeps the link). The projects list's teams are the
    // fallback, and with a rally open the ones outside it are counted, not checked.
    let rallies = backend
        .read_value("/v1/rallies", None, &Page::default(), views::rallies)
        .ok();
    let rally_projects = rallies.as_ref().and_then(open_rally_projects);
    let in_rally = |id: &str| {
        rally_projects.as_ref().is_none_or(|projects| {
            let prefix = id.split_once('-').map_or(id, |(prefix, _)| prefix);
            projects.iter().any(|p| p.eq_ignore_ascii_case(prefix))
        })
    };
    // Each team to check: its name, the names its sessions go by, and the projects whose roadmaps
    // give its ready story.
    let mut plans: Vec<(String, Vec<String>, Vec<&Project>)> = Vec::new();
    let mut outside = Vec::new();
    match &rally_projects {
        Some(prefixes) => {
            let open = &rallies.as_ref().expect("read above")["open"];
            let mut names: std::collections::BTreeSet<String> = open["teams"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|t| t.as_str().map(|t| t.trim().to_lowercase()))
                .collect();
            // A team with live work in the rally: a claim, a story sent back or in review, one
            // riding a batch, or a landing it owes a submit. A verified story keeps its team, so
            // that alone doesn't count.
            for (id, story) in stories {
                let live = matches!(
                    story["state"].as_str(),
                    Some("claimed" | "sent_back" | "in_review")
                ) || story["riding_batch"].is_object()
                    || story["submitted_since_landing"] == false;
                if in_rally(id)
                    && live
                    && let Some(team) = story["team"].as_str()
                {
                    names.insert(team.trim().to_lowercase());
                }
            }
            let rally_listed: Vec<&Project> = projects
                .iter()
                .filter(|p| prefixes.iter().any(|x| x.eq_ignore_ascii_case(&p.prefix)))
                .collect();
            for name in names {
                let sessions = successors(open, &name);
                plans.push((name, sessions, rally_listed.clone()));
            }
            outside = projects
                .iter()
                .filter_map(|p| p.team.clone())
                .filter(|t| {
                    !plans
                        .iter()
                        .any(|(name, _, _)| name == &t.trim().to_lowercase())
                })
                .collect();
        }
        None => {
            for project in &projects {
                if let Some(team) = project.team.as_deref() {
                    plans.push((team.to_owned(), project.sessions.clone(), vec![project]));
                }
            }
        }
    }
    let mut facts = Vec::new();
    let mut errors = Vec::new();
    for (team, session_names, roadmaps) in &plans {
        let team = team.as_str();
        let key = team.trim().to_lowercase();
        let same = |name: Option<&str>| name.is_some_and(|name| name.trim().to_lowercase() == key);
        let mut ready = None;
        for project in roadmaps {
            match web::read_roadmap(project) {
                Ok((_, text)) => {
                    ready = ready.or_else(|| {
                        read.pick(team, &rally::next::items(&text, &project.prefix))["next"]
                            ["story"]
                            .as_str()
                            .map(str::to_owned)
                    });
                }
                Err(error) => errors.push(json!({"team": team, "error":
                    format!("{}'s roadmap couldn't be read: {error}", project.prefix)})),
            }
        }
        let mine = |story: &Value| same(story["team"].as_str());
        let claims: Vec<(String, i64)> = stories
            .iter()
            .filter(|(id, story)| {
                in_rally(id)
                    && matches!(story["state"].as_str(), Some("claimed" | "sent_back"))
                    && mine(story)
            })
            .map(|(id, story)| (id.clone(), story["last_at_ms"].as_i64().unwrap_or(0)))
            .collect();
        // RAL-163: its claims riding a batch the watchman gates, and landings it owes a submit.
        let riding = claims
            .iter()
            .filter_map(|(id, _)| {
                let r = &stories[id]["riding_batch"];
                Some(rally::stall::Riding {
                    story: id.clone(),
                    batch: r["batch"].as_u64()?,
                    started_ms: r["at_ms"].as_i64().unwrap_or(now_ms),
                    expect_minutes: r["expect_minutes"].as_u64().map(|m| m as u32),
                    built_on_unlanded: r["built_on_unlanded"].as_u64(),
                })
            })
            .collect();
        let owed = stories
            .iter()
            .filter(|(id, story)| {
                in_rally(id) && mine(story) && story["submitted_since_landing"] == false
            })
            .filter_map(|(id, story)| {
                Some((
                    id.clone(),
                    story["landed_in_batch"].as_u64()?,
                    story["landed_at_ms"].as_i64()?,
                ))
            })
            .collect();
        let blockers = open
            .iter()
            .filter(|blocker| {
                same(blocker["team"].as_str()) && blocker["story"].as_str().is_none_or(in_rally)
            })
            .map(|blocker| rally::stall::Waiting {
                seq: blocker["seq"].as_u64().unwrap_or(0),
                story: blocker["story"].as_str().map(str::to_owned),
                on: blocker["on_team"]
                    .as_str()
                    .or(blocker["on_story"].as_str())
                    .map(str::to_owned),
                note: blocker["note"].as_str().unwrap_or_default().to_owned(),
            })
            .collect();
        facts.push(rally::stall::Facts {
            name: team.to_owned(),
            sessions: roster
                .as_ref()
                .map(|roster| rally::wake::sessions_of(roster, session_names))
                .unwrap_or_default(),
            status: teams["teams"][&key]["status"].as_str().map(str::to_owned),
            claims,
            ready,
            blockers,
            riding,
            owed,
        });
    }
    let mut report = rally::stall::report(&facts, last_record_ms, quiet_after, now_ms);
    if roster.is_none() {
        // Without the roster, only what Rally alone says holds: the declared blockers, and the
        // batches the watchman declared (RAL-163).
        if let Some(prompts) = report["prompts"].as_array_mut() {
            prompts.retain(|row| {
                matches!(
                    row["row"].as_str(),
                    Some("declared_blocked" | "riding_batch" | "owes_submit")
                )
            });
        }
        report["every_team_waiting"] = Value::Null;
        report["roster"] = json!({"available": false, "note": "no shim's roster could be read, so \
            only declared blockers and batches are shown"});
    } else {
        report["roster"] = json!({"available": true});
    }
    // Which shim the roster came from, and why any before it didn't give one (RAL-120), and how
    // many rows no live shim backs were left out (RAL-202).
    for field in ["read_with", "passed_over", "stale_sessions"] {
        report["roster"][field] = roster_read[field].clone();
    }
    // Which locks to read, and with what window: the flags, or else, with a rally open, each of
    // its projects' own `stalls` from the projects list (RAL-164).
    let mut lock_plans: Vec<(
        Vec<PathBuf>,
        Option<rally::lock_holder::Hung>,
        Option<&Path>,
    )> = Vec::new();
    if !locks.is_empty() {
        lock_plans.push((locks.to_vec(), hung, queue));
    } else if let Some(prefixes) = &rally_projects {
        for project in projects
            .iter()
            .filter(|p| prefixes.iter().any(|x| x.eq_ignore_ascii_case(&p.prefix)))
        {
            let Some(config) = &project.stalls else {
                continue;
            };
            if config.locks.is_empty() {
                continue;
            }
            let after = match config.hung_after.as_deref().map(parse_window) {
                Some(Ok(ms)) => Some(ms),
                Some(Err(why)) => {
                    errors.push(json!({"project": project.prefix,
                        "error": format!("its stalls.hung_after isn't a window: {why}")}));
                    None
                }
                None => None,
            };
            let hung = after.map(|after_ms| rally::lock_holder::Hung {
                after_ms,
                sample_ms: cpu_sample,
            });
            lock_plans.push((config.locks.iter().map(PathBuf::from).collect(), hung, None));
        }
    }
    if !lock_plans.is_empty() {
        // The kernel's account of each lock, which needs no roster: shown with or without it.
        let mut seen_all = Vec::new();
        let mut queues = Vec::new();
        for (patterns, hung, queue) in &lock_plans {
            let (held, seen) = rally::lock_holder::check_with(patterns, roster.as_ref(), *hung);
            if let Some(prompts) = report["prompts"].as_array_mut() {
                prompts.extend(held);
            }
            seen_all.extend(seen);
            // A fair pool's waiters wait in a directory of their own, not on the slots (RAL-188).
            let (waits, rows) = rally::slot_queue::check_now(patterns, *queue, queue_wait_after);
            if let Some(prompts) = report["prompts"].as_array_mut() {
                prompts.extend(waits);
            }
            queues.extend(rows);
        }
        report["locks"] = json!(seen_all);
        if !queues.is_empty() {
            report["queues"] = json!(queues);
        }
    }
    report["last_record_ms"] = json!(last_record_ms);
    if let Some(prefixes) = &rally_projects {
        let checked: Vec<&str> = facts.iter().map(|f| f.name.as_str()).collect();
        report["rally"] = json!({"projects": prefixes, "teams_checked": checked,
            "outside": outside,
            "note": "With a rally open, its teams are checked: those named when it opened and \
                     those holding its stories. Teams in the projects list outside it are named \
                     here, not checked (RAL-163)."});
    }
    // A watchman whose digest has stopped is a stall of its own (RAL-87), the one of 2026-11-06.
    if digest.digest_quiet_after.is_some() {
        match designation_value(location, config) {
            Ok(designation) => {
                let checked = digest_check(digest, &designation["watchmen"], config, now_ms);
                if let (Some(prompts), Some(warnings)) = (
                    report["prompts"].as_array_mut(),
                    checked["warnings"].as_array(),
                ) {
                    prompts.extend(warnings.iter().map(|warning| {
                        let mut row = warning.clone();
                        row["row"] = json!("digest_quiet");
                        row
                    }));
                }
                report["digest"] = checked;
            }
            Err(error) => {
                errors.push(json!({"digest": format!("the designation couldn't be read: {error}")}))
            }
        }
    }
    if !errors.is_empty() {
        report["errors"] = json!(errors);
    }
    // What it needed and couldn't see (RAL-174): a quiet answer is only an all clear when nothing
    // is on this list.
    let blind = blind_spots(&report);
    if !blind.is_empty() {
        report["blind"] = json!(blind);
    }
    // For a cron line (RAL-164): nothing at all when there's nothing to ask, and it saw everything.
    let nothing = report["prompts"].as_array().is_none_or(Vec::is_empty)
        && report["every_team_waiting"].is_null()
        && report["errors"].is_null();
    if prompts_only && blind.is_empty() && nothing {
        return Ok(String::new());
    }
    let text = serde_json::to_string_pretty(&report)?;
    // Under --prompts-only, a blind run fails, each blind spot on a line of its own ahead of the
    // report, so a broken cron run can't read as all the
    // agents being quiet (RAL-174).
    if prompts_only && !blind.is_empty() {
        let lines: Vec<String> = blind.iter().map(|b| format!("can't see: {b}")).collect();
        return Err(format!(
            "stalls couldn't see everything it needed, so no prompt here isn't an all clear:\n{}\n{text}",
            lines.join("\n")
        )
        .into());
    }
    Ok(text)
}

/// What a `rally stalls` report needed and couldn't read (RAL-174): the roster (without it, no
/// team can be seen to be idle or quiet), each read that failed (a roadmap through `gh`, the
/// designation), and each lock file that couldn't be read, such as a pattern that matched nothing.
fn blind_spots(report: &Value) -> Vec<String> {
    let mut out = Vec::new();
    if report["roster"]["available"] == false {
        let why: Vec<String> = report["roster"]["passed_over"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|p| {
                format!(
                    "{}: {}",
                    p["command"].as_str().unwrap_or("?"),
                    p["reason"].as_str().unwrap_or("?")
                )
            })
            .collect();
        out.push(format!(
            "the roster: no shim's roster could be read{}, so no team can be seen to be idle or \
             quiet (is the shim on PATH?)",
            if why.is_empty() {
                String::new()
            } else {
                format!(" ({})", why.join("; "))
            }
        ));
    }
    // The same failure for many teams (one roadmap read for each) is one line, naming them.
    let mut failures: Vec<(String, Vec<String>)> = Vec::new();
    for error in report["errors"].as_array().into_iter().flatten() {
        let what = error["error"]
            .as_str()
            .or_else(|| error["digest"].as_str())
            .map(str::to_owned)
            .unwrap_or_else(|| error.to_string());
        let whose = error["team"]
            .as_str()
            .or_else(|| error["project"].as_str())
            .map(str::to_owned);
        match failures.iter_mut().find(|(w, _)| *w == what) {
            Some((_, names)) => names.extend(whose),
            None => failures.push((what, whose.into_iter().collect())),
        }
    }
    for (what, names) in failures {
        out.push(if names.is_empty() {
            what
        } else {
            format!("{what} (for {})", names.join(", "))
        });
    }
    for lock in report["locks"].as_array().into_iter().flatten() {
        if lock["checked"] == false {
            out.push(format!(
                "the lock {}: {}",
                lock["lock"].as_str().unwrap_or("?"),
                lock["reason"]
                    .as_str()
                    .or_else(|| lock["error"].as_str())
                    .unwrap_or("it couldn't be read")
            ));
        }
    }
    for queue in report["queues"].as_array().into_iter().flatten() {
        if queue["checked"] == false {
            out.push(format!(
                "the queue {}: {}",
                queue["queue"].as_str().unwrap_or("?"),
                queue["reason"].as_str().unwrap_or("can't see the queue")
            ));
        }
    }
    out
}

/// `--every` for `digest` and `wake` (RAL-86): each report and each failed pass on its own line,
/// backing off through failures that clear with time, until one that won't, which is returned. A report
/// `is_news` says no to isn't printed.
fn run_every(
    every_ms: u64,
    preflight: impl FnMut() -> Result<(), Box<dyn std::error::Error>>,
    pass: impl FnMut() -> Result<String, Box<dyn std::error::Error>>,
    mut is_news: impl FnMut(&str) -> bool,
) -> Box<dyn std::error::Error> {
    rally::retry::run(
        every_ms,
        preflight,
        pass,
        |line| {
            if !is_news(line) {
                return;
            }
            println!("{}", escape_for_terminal(line));
            let _ = std::io::Write::flush(&mut std::io::stdout());
        },
        |ms| std::thread::sleep(std::time::Duration::from_millis(ms)),
    )
}

/// `rally digest --stop`, `--background` and `--restart` (RAL-154): what was found and done, as
/// JSON, with each step also in digest.log beside the pid file.
fn digest_control(
    pid_file: &Path,
    given: Option<rally::digest_loop::Settings>,
    gates_only: Option<Vec<String>>,
    stop: bool,
    restart: bool,
) -> Result<String, Box<dyn std::error::Error>> {
    use rally::digest_loop as dl;
    let log = pid_file.with_extension("log");
    let mut out = json!({"pid_file": pid_file, "log": log});
    if stop {
        let stopped = dl::stop(pid_file)?;
        dl::log_line(&log, &format!("--stop: {}", stopped.line()))?;
        out["stopped"] = json!(stopped.line());
        return Ok(out.to_string());
    }
    let remembered = dl::read(pid_file)?.map(|held| held.settings);
    if restart {
        let stopped = dl::stop(pid_file)?;
        // An end nobody asked for is said in the log, so an unexpected death is seen.
        dl::log_line(&log, &format!("--restart: {}", stopped.line()))?;
        out["before"] = json!(stopped.line());
    } else if let Some(held) = dl::live(pid_file)? {
        return Err(format!(
            "a digest already runs as process {}, holding {}: use --restart",
            held.pid,
            pid_file.display()
        )
        .into());
    }
    let mut settings = given.or(remembered).ok_or(
        "no settings to start the digest with: give --every, --quiet and --max (the pid file \
         remembers them after that)",
    )?;
    if let Some(gates) = gates_only {
        settings.gates = gates;
    }
    let exe = std::env::current_exe()?;
    let pid = dl::start(&exe, &settings, pid_file, &log)?;
    out["started"] = json!({"pid": pid, "args": settings.args(pid_file)});
    Ok(out.to_string())
}

/// The most pages of records one digest pass reads.
const DIGEST_PAGES: usize = 20;

/// RAL-221: how long a digest may be due but undelivered before the operator's inbox is told, and
/// the credential that writes it with --db (through the pairing, none is needed).
struct DigestAlarm<'a> {
    after_ms: u64,
    credential: Option<&'a str>,
}

/// One pass of `rally digest` (RAL-8): for each watchman, read the records after its last digest,
/// decide, and send a digest when one is due.
#[allow(clippy::too_many_arguments)]
fn digest_pass(
    location: Option<&Location>,
    config: &Path,
    state_file: &Path,
    times: rally::digest::Times,
    named: Option<&str>,
    report_only: bool,
    gates: &[rally::gate_check::Gate],
    alarm: DigestAlarm<'_>,
) -> Result<String, Box<dyn std::error::Error>> {
    use rally::digest::{Alarm, Decision, Delivery, Kept, Watchman};
    let backend = Backend::choose(location, config, false)?;
    let get = |path: &str| -> Result<Value, Box<dyn std::error::Error>> {
        match &backend {
            Backend::Service(pairing) => Ok(reply_value(&client::request(
                pairing,
                "GET",
                path,
                None,
                &[],
            )?)?),
            Backend::File(store) => Ok(match path {
                "/v1/handover" => store.handover_report(None)?,
                // So a due digest can be built straight from the database too (RAL-102).
                "/v1/waiting" => store.waiting_report(None, false)?,
                // RAL-225: for the everyone-waiting line.
                "/v1/brief" => store.brief_report(None, crate::now_ms()?)?,
                _ => return Err(format!("{path} isn't read from the database here").into()),
            }),
        }
    };
    let export = |after: u64| -> Result<Value, Box<dyn std::error::Error>> {
        match &backend {
            Backend::Service(_) => get(&format!("/v1/export?after={after}")),
            Backend::File(store) => {
                let (records, head) = store.export(after)?;
                Ok(json!({"records": records, "head": head}))
            }
        }
    };
    // Every page of the story list, for RAL-31's comparison of merges and RAL-102's repositories,
    // from the service or straight from the database.
    let all_stories = || -> Result<Value, Box<dyn std::error::Error>> {
        let (stories, _) = backend.read_all_as_of(
            "/v1/stories",
            None,
            "stories",
            DIGEST_PAGES,
            |ledger, page| views::stories(ledger, None, page),
        )?;
        Ok(json!({"stories": stories["stories"]}))
    };
    // The projects whose merges pass a gate that isn't CI on GitHub (RAL-161), from the projects
    // list beside the pairing, or the built-in one.
    let projects_read = {
        let file = default_projects_file(config)
            .ok()
            .flatten()
            .map(|path| std::fs::read_to_string(&path).map_err(|error| error.to_string()));
        rally::brief::brief_projects(file).0
    };
    // Each project's prefix and repository, for a merge whose story has no evidence (RAL-180).
    let prefix_repos: Vec<(String, String)> = projects_read
        .iter()
        .map(|p| (p.prefix.clone(), p.repo.clone()))
        .collect();
    let local_gates: Vec<rally::digest::LocalGate> = {
        projects_read
            .into_iter()
            .filter_map(|p| {
                Some(rally::digest::LocalGate {
                    gate: p.gate?,
                    name: p.name,
                    repo: p.repo,
                })
            })
            .collect()
    };
    // RAL-237: projects with no CI at all, whose waiting submissions don't say "CI none".
    let no_ci_repos: Vec<String> = local_gates
        .iter()
        .filter(|g| g.gate.trim().eq_ignore_ascii_case("none"))
        .map(|g| g.repo.clone())
        .collect();
    let handover = get("/v1/handover")?;
    let mut watchmen: Vec<Watchman> = handover["watchmen"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|w| {
            Some(Watchman {
                name: w["name"].as_str()?.to_owned(),
                credential: w["credential"].as_str().map(str::to_owned),
            })
        })
        .collect();
    let mut how = "designated";
    if watchmen.is_empty()
        && let Some(name) = named
    {
        watchmen.push(Watchman {
            name: name.to_owned(),
            credential: None,
        });
        how = "named with --watchman (declared)";
    }
    if watchmen.is_empty() {
        return Ok(
            json!({"sent": [], "note": "no watchman is designated or named, so nothing is sent"})
                .to_string(),
        );
    }
    let mut state: std::collections::BTreeMap<String, Kept> = std::fs::read_to_string(state_file)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default();
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as i64);
    let shims = rally::shims::from_env();
    let can_send = rally::shims::available(&shims);
    // Through Marshal's daemon, a designated name is followed through the open rally's session
    // records to a live session (RAL-199). Both are read once, when a digest is first due.
    let through_marshal = shims.iter().any(|source| source == rally::marshal::SOURCE);
    let launched = (named == Some(rally::launch::WATCHMAN)
        && std::env::var_os(rally::home::HOME_ENV).is_some())
    .then(rally::home::Home::from_env)
    .transpose()?;
    let routing: std::cell::OnceCell<(Value, Vec<String>)> = std::cell::OnceCell::new();
    // The name a digest for `name` goes to, or `None` with the reason in `row`.
    let route_to = |name: &str, row: &mut Value| -> Option<String> {
        // Started by `rally` (RAL-274): the launcher wrote down the Watchman's session.
        if let Some(home) = &launched {
            let to = rally::launch::address(home, name);
            if to.is_none() {
                // Neither is anything to alarm the operator about: `rally status` says the second.
                row["not_told"] = json!(true);
                row["decision"] = json!(if rally::launch::cannot_hear(home, name) {
                    "due, and kept: the Watchman's agent can't be sent messages"
                } else {
                    "due, and kept until the Watchman is started"
                });
            }
            return to;
        }
        if through_marshal {
            let (open, live) = routing.get_or_init(|| {
                let open = get("/v1/rallies")
                    .map(|rallies| rallies["open"].clone())
                    .unwrap_or(Value::Null);
                let live = rally::marshal::roster()
                    .map(|roster| {
                        roster["sessions"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            // Only live rows: a ghost with the designated name never ends a
                            // route early at a dead session (RAL-202).
                            .filter(|s| rally::shims::stale(s).is_none())
                            .filter_map(|s| s["nickname"].as_str().map(str::to_owned))
                            .collect()
                    })
                    .unwrap_or_default();
                (open, live)
            });
            match rally::marshal::route(name, open, live) {
                Ok(route) => {
                    row["routed"] = json!({
                        "to": route.to,
                        "chain": route.chain,
                        "records": route.records,
                        "note": "routing only: the designation is unchanged",
                    });
                    Some(route.to)
                }
                Err(why) => {
                    row["decision"] = json!("due, but the watchman can't be found on Marshal");
                    row["error"] = json!(why);
                    None
                }
            }
        } else {
            Some(name.to_owned())
        }
    };
    let mut rows = Vec::new();
    // Each watchman's progress is kept as soon as its own turn ends, so a read that fails for a
    // later watchman can't lose an earlier one's send and have it sent twice (RAL-86).
    let failed = rally::digest::keep_each(&watchmen, &mut state, |watch, before| {
        let turn = || -> Result<(Kept, Value), Box<dyn std::error::Error>> {
            let mut kept = match before {
                Some(kept) => kept.clone(),
                // A first run starts at the current head, so it doesn't send the whole history.
                None => {
                    rally::digest::start_at(export(u64::MAX)?["head"]["seq"].as_u64().unwrap_or(0))
                }
            };
            let mut recs = Vec::new();
            let mut after = kept.head;
            for _ in 0..DIGEST_PAGES {
                let page = export(after)?;
                let got = rally::digest::records(&page);
                let Some(last) = got.last().map(|r| r.seq) else {
                    break;
                };
                recs.extend(got);
                after = last;
                if page.get("next").is_none() {
                    break;
                }
            }
            let mut row = json!({"watchman": watch.name, "how": how});
            // `step` and `sent` start what's kept afresh, so carry when a digest last went (RAL-87).
            let last_sent_ms = kept.last_sent_ms;
            // RAL-102: each new merge, the watchman's own included, has its CI on the base checked
            // now and on each pass until it's told. What was told is kept only once it's been sent.
            let mut stories_read = None;
            if recs
                .iter()
                .any(|r| r.seq > kept.ci_checked_to && r.body["change"] == "merge")
            {
                let stories = all_stories()?;
                rally::digest::take_in_merges_with(
                    &mut kept,
                    &recs,
                    &stories,
                    now_ms,
                    &prefix_repos,
                );
                stories_read = Some(stories);
            }
            // A local gate's merges held from an earlier pass are named with their batch, so the
            // stories are read for them too (RAL-161).
            if stories_read.is_none()
                && kept.ci.iter().any(|pending| {
                    pending.repo.as_deref().is_some_and(|repo| {
                        local_gates
                            .iter()
                            .any(|g| g.repo.eq_ignore_ascii_case(repo))
                    })
                })
            {
                stories_read = Some(all_stories()?);
            }
            // RAL-222: a merge corrected since it was taken in is withdrawn, and said so.
            let withdrawn = rally::digest::withdraw_corrected(&mut kept, &recs);
            let before_ci = kept.ci.clone();
            // Projects whose gate isn't CI on GitHub are told once, not looked for (RAL-161).
            // Projects gated on this machine are told from the gate's files and git (RAL-180).
            let gate_read = |gate: &rally::gate_check::Gate, commit: &str| {
                rally::gate_check::verdict(gate, commit, now_ms.max(0) as u64)
            };
            let ci = rally::digest::check_ci_gated(
                &mut kept,
                &web::pr_head,
                &web::ci_state,
                now_ms,
                &local_gates,
                stories_read.as_ref().unwrap_or(&Value::Null),
                gates,
                &gate_read,
            );
            let mut ci = ci;
            ci.lines.splice(0..0, withdrawn);
            if !ci.lines.is_empty() {
                row["ci"] = json!(ci.lines);
            }
            let mut decision = rally::digest::step(&mut kept, &recs, watch, times, now_ms);
            // Something the base's CI said can't wait for the batch, so it goes now.
            if ci.urgent && !matches!(decision, Decision::Send { .. }) {
                let newest = recs.last().map_or(kept.head, |r| r.seq).max(kept.head);
                decision = Decision::Send {
                    from: kept.head,
                    to: newest,
                };
            }
            // RAL-148: what the last digest sent listed for the handover.
            let told_keys = kept.handover_told.clone();
            let told = told_keys.as_deref();
            let stories_for =
                |read: &mut Option<Value>| -> Result<Value, Box<dyn std::error::Error>> {
                    if read.is_none() {
                        *read = Some(all_stories()?);
                    }
                    Ok(read.clone().unwrap_or_default())
                };
            // RAL-146: the operator's inbox; a service older than it has none to give.
            let inbox = get("/v1/inbox").ok();
            let due = matches!(decision, Decision::Send { .. });
            // RAL-225: when every team waits on the watchman or the operator, one line saying so,
            // from the brief, read only when a digest is built; this watchman's own team left out.
            let everyone = if due || report_only {
                get("/v1/brief").ok().and_then(|brief| {
                    rally::digest::waiting_line(
                        brief["everyone_waiting"]["teams"].as_array()?,
                        &[watch.name.as_str()],
                    )
                })
            } else {
                None
            };
            match decision {
                Decision::Nothing => row["decision"] = json!("nothing new"),
                Decision::Batching { due_in_ms } => {
                    row["decision"] = json!("batching");
                    row["due_in_s"] = json!(due_in_ms / 1000);
                    if report_only {
                        // Nothing is kept, so show what the digest would say now.
                        let to = recs.last().map_or(kept.head, |r| r.seq);
                        let waiting = get("/v1/waiting")?;
                        let stories = stories_for(&mut stories_read)?;
                        let behind =
                            rally::digest::behind_base(&stories, &web::open_prs, &web::behind_by);
                        let reads = rally::digest::Reads {
                            waiting: &waiting,
                            handover: &handover,
                            stories: &stories,
                            landed: &web::pr_head,
                            same_change: Some(&same_change_on_github),
                            ci: &ci.lines,
                            behind: &behind,
                            handover_told: told,
                            inbox: inbox.as_ref(),
                            everyone_waiting: everyone.as_deref(),
                            no_ci_repos: &no_ci_repos,
                        };
                        row["preview"] = json!(rally::digest::render(
                            kept.head, to, &recs, watch, &reads, now_ms
                        ));
                    }
                }
                Decision::Send { from, to } => {
                    let waiting = get("/v1/waiting")?;
                    let stories = stories_for(&mut stories_read)?;
                    let behind =
                        rally::digest::behind_base(&stories, &web::open_prs, &web::behind_by);
                    let reads = rally::digest::Reads {
                        waiting: &waiting,
                        handover: &handover,
                        stories: &stories,
                        landed: &web::pr_head,
                        same_change: Some(&same_change_on_github),
                        ci: &ci.lines,
                        behind: &behind,
                        handover_told: told,
                        inbox: inbox.as_ref(),
                        everyone_waiting: everyone.as_deref(),
                        no_ci_repos: &no_ci_repos,
                    };
                    let digest = rally::digest::render(from, to, &recs, watch, &reads, now_ms);
                    if report_only {
                        row["decision"] = json!("due (report only: not sent)");
                        row["digest"] = json!(digest);
                        // Where it would go, so a report-only run shows the route too, beside
                        // its own decision.
                        let mut probe = json!({});
                        match route_to(&watch.name, &mut probe) {
                            Some(_) if !probe["routed"].is_null() => {
                                row["routed"] = probe["routed"].take();
                            }
                            Some(_) => {}
                            None => row["would_not_send"] = probe["error"].take(),
                        }
                    } else if !can_send {
                        row["decision"] = json!(format!(
                            "due, but none of {} is on this machine",
                            shims.join(", ")
                        ));
                    } else if let Some(recipient) = route_to(&watch.name, &mut row) {
                        match rally::shims::tell(&shims, "digest", &recipient, &digest) {
                            Ok(through) => {
                                rally::digest::sent(&mut kept, to);
                                kept.handover_told = Some(rally::digest::handover_keys(&handover));
                                row["decision"] = json!("sent");
                                row["sent_by"] = json!(through);
                                row["covered"] = json!(format!("{}–{to}", from + 1));
                            }
                            Err(error) => {
                                row["decision"] = json!("due, but sending failed");
                                row["error"] = json!(error);
                            }
                        }
                    }
                }
            }
            // An urgent CI line that wasn't sent is told again next pass (RAL-102), and so is a
            // local gate's line, which can wait but mustn't be lost (RAL-161).
            if (ci.urgent || ci.held) && row["decision"] != "sent" {
                kept.ci = before_ci;
            }
            // RAL-221: a digest due but undelivered for a while raises one urgent item for the
            // operator, closed once one goes. A report-only run keeps nothing, so raises nothing.
            if !report_only {
                let why = row["error"]
                    .as_str()
                    .or_else(|| row["decision"].as_str())
                    .unwrap_or("not sent")
                    .to_owned();
                let delivery = match (due, row["decision"] == "sent") {
                    (_, true) => Delivery::Sent,
                    _ if row["not_told"] == true => Delivery::NotDue,
                    (true, false) => Delivery::Undelivered(&why),
                    (false, false) => Delivery::NotDue,
                };
                let raised = rally::digest::undelivered(
                    &mut kept,
                    &watch.name,
                    delivery,
                    alarm.after_ms,
                    now_ms,
                );
                let write = |body: Value| {
                    write_declared(
                        location,
                        config,
                        rally::digest::ALARM_TEAM,
                        alarm.credential,
                        body,
                    )
                    .map_err(|error| error.to_string())
                };
                match raised {
                    Some(Alarm::Raise(body)) => match write(body) {
                        Ok(reply) => {
                            kept.alarm_item = reply["recorded"].as_u64();
                            row["alarm"] = json!({"raised": kept.alarm_item});
                        }
                        // Not kept, so the next pass tries again.
                        Err(error) => row["alarm"] = json!({"not_raised": error}),
                    },
                    Some(Alarm::Close { item, body }) => {
                        // Ticked off by the operator meanwhile: nothing left to close.
                        // Read here, not with `get`, so it's read from the database with --db too;
                        // if it can't be read, the close is tried anyway.
                        let open = backend
                            .read_value("/v1/inbox", None, &Page::default(), move |ledger, _| {
                                Ok(rally::inbox::inbox(ledger, false, now_ms))
                            })
                            .map_or(true, |inbox| {
                                inbox["items"]
                                    .as_array()
                                    .is_some_and(|rows| rows.iter().any(|r| r["seq"] == item))
                            });
                        if !open {
                            kept.alarm_item = None;
                            row["alarm"] = json!({"already_closed": item});
                        } else {
                            match write(body) {
                                Ok(_) => {
                                    kept.alarm_item = None;
                                    row["alarm"] = json!({"closed": item});
                                }
                                Err(error) => row["alarm"] = json!({"not_closed": error}),
                            }
                        }
                    }
                    None => {}
                }
            }
            // Only a pass that got this far counts as one (RAL-87); a failed one returns above.
            kept.last_pass_ms = Some(now_ms);
            kept.last_sent_ms = if row["decision"] == "sent" {
                Some(now_ms)
            } else {
                last_sent_ms
            };
            Ok((kept, row))
        };
        let (kept, row) = turn()?;
        rows.push(row);
        Ok(kept)
    });
    if !report_only {
        // Fatal if it fails: the next pass would reload the old heads and send again (RAL-86).
        rally::retry::keep_or_exit(
            state_file,
            write_private(state_file, serde_json::to_string_pretty(&state)?.as_bytes()),
        )?;
    }
    if let Some(error) = failed {
        return Err(error);
    }
    Ok(json!({"at_ms": now_ms, "watchmen": rows}).to_string())
}

fn wake_pass(
    projects: Option<&Path>,
    location: Option<&Location>,
    config: &Path,
    state_file: &Path,
    times: rally::wake::Times,
    report_only: bool,
) -> Result<String, Box<dyn std::error::Error>> {
    use rally::wake::{Decision, Sender};
    // Beside the pairing when not given, as the other commands read it (RAL-164).
    let text = projects_text(projects, config)?;
    let projects: Vec<Project> = projects_from(&text)?;
    let backend = Backend::choose(location, config, false)?;
    let read = PickRead::read(&backend)?;
    let now_ms = read.now_ms;
    let teams = backend.read_value("/v1/teams", None, &Page::default(), |ledger, page| {
        views::teams(ledger, None, page)
    })?;
    // Marshal is optional: without it, teams are only reported (RAL-120).
    let shims = rally::wake::Shims(rally::shims::from_env());
    let can_send = rally::shims::available(&shims.0);
    let sender: Option<&dyn Sender> = (can_send && !report_only).then_some(&shims);
    let (roster, roster_read) = rally::shims::roster_or_note(&shims.0);
    let roster = roster.unwrap_or(Value::Null);
    let mut state: Value = std::fs::read_to_string(state_file)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_else(|| json!({"teams": {}}));
    let mut decisions = std::collections::BTreeMap::new();
    let mut rows = Vec::new();
    for project in &projects {
        let Some(team) = project.team.as_deref() else {
            continue;
        };
        let key = team.trim().to_lowercase();
        let mut row = json!({"team": team, "project": project.name});
        let pick = match web::read_roadmap(project) {
            Ok((_, text)) => read.pick(team, &rally::next::items(&text, &project.prefix)),
            Err(error) => {
                row["error"] = json!(format!("the roadmap couldn't be read: {error}"));
                rows.push(row);
                continue;
            }
        };
        let empty = serde_json::Map::new();
        let claims: Vec<(String, i64)> = read.stories["stories"]
            .as_object()
            .unwrap_or(&empty)
            .iter()
            .filter(|(_, story)| {
                story["state"] == "claimed"
                    && story["team"]
                        .as_str()
                        .is_some_and(|t| t.trim().to_lowercase() == key)
            })
            .map(|(id, story)| (id.clone(), story["last_at_ms"].as_i64().unwrap_or(0)))
            .collect();
        let seen: Vec<u64> = state["teams"][&key]["answers_seen"]
            .as_array()
            .map(|seen| seen.iter().filter_map(Value::as_u64).collect())
            .unwrap_or_default();
        let answers: Vec<u64> = pick["shelved"]
            .as_array()
            .map(|shelves| {
                shelves
                    .iter()
                    .filter(|shelf| shelf["answered"] == true)
                    .filter_map(|shelf| shelf["blocker"].as_u64())
                    .collect()
            })
            .unwrap_or_default();
        let fresh: Vec<u64> = answers
            .iter()
            .copied()
            .filter(|b| !seen.contains(b))
            .collect();
        let facts = rally::wake::Team {
            name: team.to_owned(),
            sessions: rally::wake::sessions_of(&roster, &project.sessions),
            status: teams["teams"][&key]["status"].as_str().map(str::to_owned),
            pick: pick.clone(),
            claims,
            last_woken_ms: state["teams"][&key]["last_woken_ms"].as_i64(),
            answered: !fresh.is_empty(),
        };
        let decision = rally::wake::decide(&facts, times, now_ms);
        row["next"] = pick["next"]["story"].clone();
        if let Decision::Wake(digest) = &decision {
            match sender {
                Some(sender) => match sender.send(&rally::wake::wake_target(&facts), digest) {
                    Ok(through) => {
                        row["sent_by"] = json!(through);
                        state["teams"][&key]["last_woken_ms"] = json!(now_ms);
                        let mut all = seen.clone();
                        all.extend(fresh);
                        state["teams"][&key]["answers_seen"] = json!(all);
                    }
                    Err(error) => row["error"] = json!(error),
                },
                None => row["sent_by"] = json!(null),
            }
        }
        decisions.insert(team.to_owned(), decision);
        rows.push(row);
    }
    let mut report = rally::wake::report(&decisions, now_ms);
    // Each team's decision, with what was read and sent.
    if let Some(list) = report["teams"].as_array_mut() {
        for entry in list.iter_mut() {
            if let Some(row) = rows.iter().find(|row| row["team"] == entry["team"]) {
                for field in ["project", "next", "sent_by", "error"] {
                    if let Some(value) = row.get(field) {
                        entry[field] = value.clone();
                    }
                }
            }
        }
        for row in rows
            .iter()
            .filter(|row| !decisions.contains_key(row["team"].as_str().unwrap_or("")))
        {
            list.push(row.clone());
        }
    }
    report["sender"] = json!(sender.map_or_else(|| "none: report only".to_owned(), |s| s.name()));
    report["roster"] = roster_read;
    report["untrusted_text"] = json!(views::UNTRUSTED_TEXT);
    if let Some(parent) = state_file.parent() {
        rally::retry::keep_or_exit(state_file, std::fs::create_dir_all(parent))?;
    }
    // Fatal if it fails: the next pass would reload the old times and wake the teams again
    // (RAL-86).
    rally::retry::keep_or_exit(
        state_file,
        rally::access::write_keeping(state_file, serde_json::to_string_pretty(&state)?.as_bytes()),
    )?;
    rally::access::write_keeping(
        &state_file.with_file_name("wake-status.json"),
        serde_json::to_string_pretty(&report)?.as_bytes(),
    )?;
    Ok(serde_json::to_string_pretty(&report)?)
}

/// The roadmap's prefix and stories for `rally next`, or, as the inner error, why there are none
/// to pick from: no such file, or one with no story IDs in it, such as a project's own prose. A
/// roadmap named with `--roadmap`, or one that's there and can't be read, is an outer error.
#[allow(clippy::type_complexity)]
fn roadmap_stories(
    roadmap: &Path,
    from: &str,
    prefix: Option<String>,
) -> Result<Result<(String, Vec<rally::next::Item>), String>, Box<dyn std::error::Error>> {
    let named = from == "--roadmap";
    // The file and its story files (RAL-251).
    let text = match rally::roadmap_d::read_local(roadmap) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && !named => {
            return Ok(Err(format!("there's no {} here", roadmap.display())));
        }
        Err(e) => {
            return Err(format!("can't read {} (from {from}): {e}", roadmap.display()).into());
        }
    };
    match prefix.or_else(|| rally::next::prefix_of(&text)) {
        Some(prefix) => {
            let items = rally::next::items(&text, &prefix);
            if items.is_empty() && !named {
                return Ok(Err(format!(
                    "{} has no {prefix} stories",
                    roadmap.display()
                )));
            }
            Ok(Ok((prefix, items)))
        }
        None if named => Err(format!(
            "{} has no stories with IDs: pass --prefix",
            roadmap.display()
        )
        .into()),
        None => Ok(Err(format!(
            "{} has no stories with IDs",
            roadmap.display()
        ))),
    }
}

/// The title a story was made with (RAL-55), from its detail, or null if it was made without one.
fn story_title(shown: &Value) -> Value {
    shown["detail"]["history"]
        .as_array()
        .into_iter()
        .flatten()
        .find_map(|entry| entry["change"]["title"].as_str())
        .map_or(Value::Null, |title| json!(title))
}

fn next(
    team: &str,
    (roadmap, roadmap_from): &(PathBuf, String),
    prefix: Option<String>,
    location: Option<&Location>,
    config: &Path,
) -> Result<String, Box<dyn std::error::Error>> {
    let backend = Backend::choose(location, config, false)?;
    let read = PickRead::read(&backend)?;
    let (mut result, prefix) = match roadmap_stories(roadmap, roadmap_from, prefix.clone())? {
        Ok((prefix, items)) => {
            let mut result = read.pick(team, &items);
            result["roadmap"] = json!(roadmap);
            result["roadmap_from"] = json!(roadmap_from);
            (result, Some(prefix))
        }
        // No roadmap to pick from (RAL-277): the ledger's stories are, those of `--prefix`, else of
        // the open rally's projects, else all of them.
        Err(why) => {
            let prefixes = match prefix {
                Some(prefix) => Some(vec![prefix]),
                None => open_rally_projects(&backend.read_value(
                    "/v1/rallies",
                    None,
                    &Page::default(),
                    views::rallies,
                )?),
            };
            let empty = serde_json::Map::new();
            let stories = read.stories["stories"].as_object().unwrap_or(&empty);
            let items = rally::next::ledger_items(stories, prefixes.as_deref());
            let mut result = read.pick(team, &items);
            rally::next::say_ledger_order(&mut result);
            result["roadmap"] = Value::Null;
            result["roadmap_from"] = json!(format!("the ledger's own stories: {why}"));
            let only = prefixes.filter(|list| list.len() == 1);
            (result, only.and_then(|mut list| list.pop()))
        }
    };
    // A story the roadmap doesn't title has the title it was made with (RAL-55).
    if let Some(story) = result["next"]["story"].as_str().map(str::to_owned)
        && result["next"]["title"].is_null()
    {
        let shown = backend.read_value(
            &format!("/v1/stories/{}", encode(&story)),
            None,
            &Page::default(),
            |ledger, page| views::stories(ledger, Some(&story), page),
        )?;
        result["next"]["title"] = story_title(&shown);
    }
    // A team's own declared state, such as resting (RAL-54).
    let teams = backend.read_value("/v1/teams", None, &Page::default(), |ledger, page| {
        views::teams(ledger, None, page)
    })?;
    if let Some(state) = teams["teams"].get(team.trim().to_lowercase()) {
        result["team_status"] = state["status"].clone();
    }
    // Where the project's roadmap stands (RAL-131): until it's cleared, its stories are offered
    // as the roadmap orders them, but the roadmap comes first.
    if !result["roadmap"].is_null()
        && let Some(prefix) = &prefix
        && let Some(summary) = read_roadmaps(&backend, std::slice::from_ref(prefix)).pop()
    {
        if let Some(note) = rally::roadmaps::first_note(&summary) {
            result["roadmap_first"] = json!(note);
        }
        result["project_roadmap"] = summary;
    }
    // What the person answered this team lately (RAL-284), in case messaging didn't bring it. An
    // older service, or a read that fails, leaves it out.
    let now = now_ms()?;
    if let Ok(all) = backend.read_value("/v1/inbox/all", None, &Page::default(), |ledger, _| {
        Ok(rally::inbox::inbox(ledger, true, now))
    }) {
        let answers = rally::inbox::answers_to(&all, team, now);
        if !answers.is_empty() {
            result["answers"] = json!({"from_the_dashboard": answers,
                                       "note": rally::answers::NO_PERMISSION});
        }
    }
    result["prefix"] = json!(prefix);
    result["untrusted_text"] = json!(views::UNTRUSTED_TEXT);
    Ok(serde_json::to_string_pretty(&result)?)
}

/// The open rally's projects, from `views::rallies`, if one is open.
/// The names a team's sessions go by in the open rally `open` (RAL-163): the team's own name,
/// which is its session's nickname, and every session confirmed as a restart of it, either way
/// and through chains (`rally-session --succeeds`, RAL-110).
fn successors(open: &Value, team: &str) -> Vec<String> {
    let links: Vec<(String, String)> = open["sessions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|entry| entry["remove"] != true)
        .filter_map(|entry| {
            Some((
                entry["session"].as_str()?.trim().to_lowercase(),
                entry["succeeds"].as_str()?.trim().to_lowercase(),
            ))
        })
        .collect();
    let mut names = vec![team.trim().to_lowercase()];
    let mut grew = true;
    while grew {
        grew = false;
        for (a, b) in &links {
            for (from, to) in [(a, b), (b, a)] {
                if names.contains(from) && !names.contains(to) {
                    names.push(to.clone());
                    grew = true;
                }
            }
        }
    }
    names
}

fn open_rally_projects(rallies: &Value) -> Option<Vec<String>> {
    let projects = rallies["open"]["projects"].as_array()?;
    Some(
        projects
            .iter()
            .filter_map(|p| p.as_str().map(str::to_owned))
            .collect(),
    )
}

/// Where each project's roadmap stands (RAL-129), read from its story `<PREFIX>-0`. A roadmap
/// that can't be read says why rather than passing for one that doesn't exist.
fn read_roadmaps(backend: &Backend, prefixes: &[String]) -> Vec<Value> {
    prefixes
        .iter()
        .map(|prefix| {
            let id = rally::ledger::roadmap_story(prefix);
            let read = backend.read_value(
                &format!("/v1/stories/{}", encode(&id)),
                None,
                &Page::default(),
                |ledger, page| views::stories(ledger, Some(&id), page),
            );
            match read {
                Ok(value) => rally::roadmaps::summarize(prefix, Some(&value["detail"])),
                Err(error) if error.to_string().contains("isn't in the ledger") => {
                    rally::roadmaps::summarize(prefix, None)
                }
                Err(error) => json!({
                    "project": prefix, "story": id, "stage": "unread",
                    "note": format!("couldn't be read: {error}"),
                }),
            }
        })
        .collect()
}

/// The reply's JSON, or the service's reason for refusing.
fn reply_value(reply: &client::Reply) -> Result<Value, Box<dyn std::error::Error>> {
    let value: Value = serde_json::from_str(&reply.body)
        .map_err(|_| format!("the service sent an unreadable reply ({})", reply.status))?;
    if (200..300).contains(&reply.status) {
        Ok(value)
    } else {
        // Typed, so a long-running loop can tell a refusal that clears with time (RAL-86).
        Err(Box::new(rally::retry::Refused::of(reply)))
    }
}

/// Makes a name safe to put in a URL path.
fn encode(text: &str) -> String {
    let mut encoded = String::new();
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.~".contains(&byte) {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

/// Creates an empty private file, refusing one that already exists.
fn create_new_private(path: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
        .open(path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(())
}

fn config_path(config: Option<PathBuf>) -> Result<PathBuf, Box<dyn std::error::Error>> {
    match config {
        Some(path) => Ok(path),
        // The default is a hand-made setup's pairing, never the one of the Rally that started them.
        None if std::env::var_os(rally::launch::AGENT_ENV).is_some() => {
            Err("this session was started by Rally, and has no pairing with its ledger: \
                 RALLY_CONFIG isn't set. Tell the person, who can type `rally stop` and then `rally`."
                .into())
        }
        None => {
            let home = std::env::var_os("HOME").ok_or("HOME isn't set; use --config")?;
            let by_hand = PathBuf::from(home).join(".config/rally/client.json");
            // A hand-made setup keeps its own ledger, unless RALLY_HOME names a Rally. Anyone else
            // has only the one that `rally` started.
            let named = std::env::var_os(rally::home::HOME_ENV).is_some_and(|home| !home.is_empty());
            let started = rally::parts::person_pairing(&rally::home::Home::from_env()?);
            if named || (!by_hand.exists() && started.exists()) {
                Ok(started)
            } else {
                Ok(by_hand)
            }
        }
    }
}

/// The viewer's projects file when `--projects` isn't given (RAL-74): `projects.json` beside the
/// pairing (`~/.config/rally/projects.json` by default), or `None` for the built-in list when there
/// isn't one. A file that's there but can't be read is an error, never a quiet fall back to the
/// built-in list.
fn default_projects_file(config: &Path) -> Result<Option<PathBuf>, Box<dyn std::error::Error>> {
    let path = config.with_file_name("projects.json");
    match std::fs::metadata(&path) {
        Ok(_) => Ok(Some(path)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("can't read {}: {error}", path.display()).into()),
    }
}

/// The most pages of each list the viewer reads, each of up to [`views::LIST_LIMIT`] entries.
const VIEWER_PAGES: usize = 20;

/// The most pages of later corrections the viewer reads for a past moment.
const PAST_CORRECTION_PAGES: usize = 5;

/// Reads the ledger as it stood at a past record, and the corrections made since to what it
/// held then (RAL-28). The past state is a replay to that record, through the same views as
/// the present one, so it's what `rally show --as-of` would show.
fn past_reader(location: Option<Location>, config: PathBuf) -> PastReader {
    let read = move |seq: u64| -> Result<Value, Box<dyn std::error::Error>> {
        let backend = Backend::choose(location.as_ref(), &config, false)?;
        read_past(&backend, seq)
    };
    Box::new(move |seq| read(seq).map_err(|error| error.to_string()))
}

/// Reads one story for the viewer, as `rally show <ID>` does (RAL-312).
fn story_reader(location: Option<Location>, config: PathBuf) -> web::StoryReader {
    let read =
        move |id: &str, before: Option<u64>| -> Result<Option<Value>, Box<dyn std::error::Error>> {
            let backend = Backend::choose(location.as_ref(), &config, false)?;
            let page = Page {
                before,
                ..Page::default()
            };
            match &backend {
                Backend::File(store) => store.with_ledger(None, |ledger| {
                    ledger
                        .story(id)
                        .map(|_| views::stories(ledger, Some(id), &page))
                        .transpose()
                        .map_err(Into::into)
                })?,
                Backend::Service(pairing) => {
                    let mut path = format!("/v1/stories/{}", encode(id));
                    if let Some(seq) = before {
                        path += &format!("?before={seq}");
                    }
                    let reply = client::request(pairing, "GET", &path, None, &[])?;
                    match reply.status {
                        404 => Ok(None),
                        _ => Ok(Some(reply_value(&reply)?)),
                    }
                }
            }
        };
    std::sync::Arc::new(move |id, before| read(id, before).map_err(|error| error.to_string()))
}

/// The past moment [`past_reader`] and `rally past` show.
fn read_past(backend: &Backend, seq: u64) -> Result<Value, Box<dyn std::error::Error>> {
    if seq == 0 {
        return Err("a past moment is a record number, from 1".into());
    }
    let as_of = Some(seq);
    let (stories, more_stories) = backend.read_all_as_of(
        "/v1/stories",
        as_of,
        "stories",
        VIEWER_PAGES,
        |ledger, page| views::stories(ledger, None, page),
    )?;
    // The moment the replay stands at, which may be earlier than asked for past the end.
    let then = stories["as_of"].as_u64().unwrap_or(seq);
    let then_ms = stories["as_of_at_ms"].as_i64().unwrap_or(0);
    let (teams, more_teams) =
        backend.read_all_as_of("/v1/teams", as_of, "teams", VIEWER_PAGES, |ledger, page| {
            views::teams(ledger, None, page)
        })?;
    // Blockers as they stood, judged at that moment's own time, not today's.
    let blockers = backend.read_value(
        &format!("/v1/blockers?at_ms={then_ms}"),
        as_of,
        &Page::default(),
        |ledger, page| views::blockers_at(ledger, false, page, ledger.last_at_ms()),
    )?;
    let mut value = json!({
        "untrusted_text": views::UNTRUSTED_TEXT,
        "as_of": then,
        "as_of_at_ms": then_ms,
        "stories": stories["stories"],
        "teams": teams["teams"],
        "blockers": blockers["blockers"],
        "blockers_truncated": blockers.get("next").is_some(),
        "truncated": more_stories || more_teams,
    });
    // Corrections come from the ledger as it is now, so they're shown as later. A service from
    // before RAL-28 can't list them, which is said rather than shown as none.
    match backend.read_all(
        &format!("/v1/corrections?since={then}"),
        "corrections",
        PAST_CORRECTION_PAGES,
        |ledger, page| views::corrections_since(ledger, then, page),
    ) {
        Ok((corrections, more)) => {
            value["now"] = corrections["as_of"].clone();
            value["corrections"] = corrections["corrections"].clone();
            value["corrections_truncated"] = json!(more);
        }
        Err(error) => value["corrections_unavailable"] = json!(error.to_string()),
    }
    Ok(value)
}

/// The rallies, for the viewer (RAL-76). A service older than RAL-76 has none to give, and says
/// so with a 404 for the route; anything else that goes wrong (a refused token, a network error,
/// a busy service) is an error, never taken for an older service (RAL-77).
fn read_rallies(backend: &Backend) -> Value {
    let unavailable = |older: bool, reason: String| json!({"available": false, "older_service": older, "reason": reason});
    match backend {
        Backend::File(_) => backend
            .read_value("/v1/rallies", None, &Page::default(), views::rallies)
            .unwrap_or_else(|error| unavailable(false, error.to_string())),
        Backend::Service(pairing) => {
            match client::request(pairing, "GET", "/v1/rallies", None, &[]) {
                Err(error) => {
                    unavailable(false, format!("the service couldn't be reached: {error}"))
                }
                Ok(reply) if reply.status == 404 => unavailable(
                    true,
                    "the service has no /v1/rallies (it's older than RAL-76)".into(),
                ),
                Ok(reply) => reply_value(&reply)
                    .unwrap_or_else(|error| unavailable(false, error.to_string())),
            }
        }
    }
}

/// How the viewer sees, cheaply, that the ledger may have changed (RAL-234), so it reads it again
/// within seconds of a write rather than at its next poll: through the service, the inbox's
/// `as_of`, a read of the service's kept state; on the host, [`Store::change_mark`], over one
/// connection kept open, opened again after a failure.
fn ledger_mark(location: Option<Location>, config: PathBuf) -> web::MarkReader {
    let held: std::sync::Mutex<Option<Store>> = std::sync::Mutex::new(None);
    Box::new(move || {
        let mark = || -> Result<String, Box<dyn std::error::Error>> {
            match &location {
                Some(location) => {
                    let mut held = held.lock().unwrap_or_else(|e| e.into_inner());
                    if held.is_none() {
                        *held = Some(Store::open_read_only(location)?);
                    }
                    let store = held.as_ref().expect("opened above");
                    match store.change_mark() {
                        Ok(mark) => Ok(mark.to_string()),
                        Err(error) => {
                            *held = None;
                            Err(error.into())
                        }
                    }
                }
                None => {
                    let Backend::Service(pairing) = Backend::choose(None, &config, false)? else {
                        unreachable!("no location, so a pairing");
                    };
                    let inbox =
                        reply_value(&client::request(&pairing, "GET", "/v1/inbox", None, &[])?)?;
                    Ok(inbox["as_of"].to_string())
                }
            }
        };
        mark().map_err(|error| error.to_string())
    })
}

/// Reads the ledger's stories, teams and check, from its database or through the service.
fn ledger_reader(
    location: Option<Location>,
    config: PathBuf,
    answers: Option<std::sync::Arc<rally::answers::Answers>>,
) -> LedgerReader {
    let read = move || -> Result<Value, Box<dyn std::error::Error>> {
        // Read-only, straight from Postgres: the viewer has no write path.
        let backend = Backend::choose(location.as_ref(), &config, false)?;
        // Check first: reads refuse a broken chain, and the failure itself is what has to show.
        let (check, read_only, who) = match &backend {
            // Opened read-only above.
            Backend::File(store) => (json!(store.verify(None)?), json!(true), Value::Null),
            Backend::Service(pairing) => {
                let check = reply_value(&client::request(pairing, "GET", "/v1/check", None, &[])?)?;
                let who = reply_value(&client::request(pairing, "GET", "/v1/whoami", None, &[])?)?;
                (check, who["read_only"].clone(), who)
            }
        };
        if check["ok"] != json!(true) {
            return Ok(json!({"check": check, "read_only": read_only}));
        }
        // Pages of a list may come from different moments if writes land in between; each
        // shows its own `as_of`, and the first page's is the one reported.
        let (stories, more_stories) =
            backend.read_all("/v1/stories", "stories", VIEWER_PAGES, |ledger, page| {
                views::stories(ledger, None, page)
            })?;
        let (teams, more_teams) =
            backend.read_all("/v1/teams", "teams", VIEWER_PAGES, |ledger, page| {
                views::teams(ledger, None, page)
            })?;
        // Open blockers for RAL-23, one page; more than that is flagged rather than read.
        let blockers =
            backend.read_value("/v1/blockers", None, &Page::default(), |ledger, page| {
                views::blockers(ledger, false, page)
            })?;
        // Each team's track record, one page (RAL-27); more teams than that is flagged.
        let tracks = backend.read_value(
            "/v1/track-records",
            None,
            &Page::default(),
            |ledger, page| views::track_records(ledger, None, page),
        )?;
        let rallies = read_rallies(&backend);
        // The operator's inbox (RAL-146), with what was closed in the last few minutes as ticked
        // rows (RAL-234). An older service without the read says so.
        let now = now_ms()?;
        let inbox = match &backend {
            Backend::File(_) => rally::inbox::shown(
                &backend.read_value(
                    "/v1/inbox/all",
                    None,
                    &Page::default(),
                    move |ledger, _| Ok(rally::inbox::inbox(ledger, true, now)),
                )?,
                now,
            ),
            Backend::Service(pairing) => {
                match client::request(pairing, "GET", "/v1/inbox/all", None, &[]) {
                    Ok(reply) if reply.status == 404 => {
                        json!({"available": false, "older_service": true,
                    "reason": "the service has no /v1/inbox (it's older than RAL-146)"})
                    }
                    Ok(reply) => reply_value(&reply).map_or_else(
                        |error| json!({"available": false, "reason": error.to_string()}),
                        |all| rally::inbox::shown(&all, now),
                    ),
                    Err(error) => json!({"available": false, "reason": error.to_string()}),
                }
            }
        };
        if let Some(answers) = &answers {
            answers.look(&who, &inbox, &rallies["open"]);
        }
        // What's standing in force (RAL-136). An older service without the read says so.
        let standings = match &backend {
            Backend::File(_) => backend
                .read_value("/v1/standings", None, &Page::default(), views::standings)
                .unwrap_or_else(|error| json!({"available": false, "reason": error.to_string()})),
            Backend::Service(pairing) => {
                match client::request(pairing, "GET", "/v1/standings", None, &[]) {
                    Ok(reply) if reply.status == 404 => {
                        json!({"available": false, "older_service": true,
                    "reason": "the service has no /v1/standings (it's older than RAL-136)"})
                    }
                    Ok(reply) => reply_value(&reply).unwrap_or_else(
                        |error| json!({"available": false, "reason": error.to_string()}),
                    ),
                    Err(error) => json!({"available": false, "reason": error.to_string()}),
                }
            }
        };
        Ok(json!({
            "rallies": rallies,
            "standings": standings,
            "inbox": inbox,
            "as_of": stories["as_of"],
            "as_of_at_ms": stories["as_of_at_ms"],
            "stories": stories["stories"],
            "track_records": tracks["teams"],
            "verifiers": tracks["verifiers"],
            "track_records_truncated": tracks.get("next").is_some(),
            "plain_facts": tracks["plain_facts"],
            "problems_reported_are": tracks["problems_reported_are"],
            "teams": teams["teams"],
            "blockers": blockers["blockers"],
            "blockers_truncated": blockers.get("next").is_some(),
            "truncated": more_stories || more_teams,
            "check": check,
            "read_only": read_only,
            "viewer": who["viewer"] == true,
        }))
    };
    Box::new(move || read().map_err(|error| error.to_string()))
}

/// The record that ticks inbox item `item` off (RAL-146): a close of an operator item, saying
/// where it was ticked, or for a question to the operator an unblock answered directly, so it
/// closes as a question always has.
fn inbox_close(
    backend: &Backend,
    item: u64,
    note: &str,
    via: &str,
) -> Result<Value, Box<dyn std::error::Error>> {
    let now = now_ms()?;
    let inbox = backend.read_value("/v1/inbox", None, &Page::default(), move |ledger, _| {
        Ok(rally::inbox::inbox(ledger, false, now))
    })?;
    let found = inbox["items"]
        .as_array()
        .and_then(|rows| rows.iter().find(|row| row["seq"] == item))
        .ok_or_else(|| format!("record {item} isn't an open item in the operator's inbox"))?;
    Ok(if found["from"] == "question" {
        json!({"change": "unblock", "blocker": item, "note": note, "answer": {"from": "direct"}})
    } else {
        json!({"change": "close_item", "item": item, "note": note, "via": via})
    })
}

/// The name a tick in the viewer is declared under (RAL-146).
const TICK_NAME: &str = rally::inbox::TICK_NAME;

/// How the viewer ticks inbox items off (RAL-146): with the writing pairing beside its own,
/// `client.json`, when there is one; or with its own, when that's the dashboard's (RAL-284). The
/// tick is declared as the operator's, and the service records which machine's credential made it.
/// Also whether only the viewer's own pairing could do it.
fn inbox_ticker(config: &Path) -> (Option<web::Ticker>, bool) {
    let read = |path: &Path| -> Option<Pairing> {
        serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()
    };
    let own = read(config);
    let beside = read(&config.with_file_name("client.json"));
    let only_own = beside.is_none();
    if own.is_none() && only_own {
        return (None, false);
    }
    let ticker: web::Ticker = Box::new(move |item| {
        let as_viewer = own.as_ref().filter(|own| whoami_says(own, "viewer"));
        let pairing = as_viewer
            .or(beside.as_ref())
            .ok_or("this viewer's pairing can't tick items off")?
            .clone();
        let backend = Backend::Service(pairing.clone());
        let tick = || -> Result<Value, Box<dyn std::error::Error>> {
            let body = inbox_close(&backend, item, rally::inbox::VIEWER_TICK_NOTE, "viewer")?;
            let request = json!({"kind": Kind::Declared, "declared_name": TICK_NAME, "body": body})
                .to_string();
            post_record(&pairing, &request, &body_of(&request), None)
        };
        tick().or_else(|error| {
            already_closed(&Backend::Service(pairing.clone()), item).ok_or(error.to_string())
        })
    });
    (Some(ticker), only_own)
}

/// The person's answers (RAL-284), through the viewer's own pairing at `config`, with which were
/// sent kept beside `key_file`. With `home`, they also reach the agents `rally` started (RAL-289).
fn inbox_answers(
    config: &Path,
    key_file: &Path,
    home: Option<rally::home::Home>,
) -> Option<std::sync::Arc<rally::answers::Answers>> {
    let pairing: Pairing = serde_json::from_str(&std::fs::read_to_string(config).ok()?).ok()?;
    let writer = pairing.clone();
    let mut file = key_file.file_name().unwrap_or_default().to_os_string();
    file.push(".answers");
    Some(std::sync::Arc::new(rally::answers::Answers::new(
        Box::new(move || {
            client::request(&pairing, "GET", "/v1/inbox/all", None, &[])
                .and_then(|reply| reply_value(&reply))
                .map_err(|error| error.to_string())
        }),
        Box::new(move |body, key| {
            let request = json!({"kind": Kind::Declared, "declared_name": TICK_NAME, "body": body});
            let reply = client::request(
                &writer,
                "POST",
                "/v1/records",
                Some(&request.to_string()),
                &[("Idempotency-Key", key)],
            )
            .map_err(|error| error.to_string())?;
            let value = serde_json::from_str(&reply.body)
                .unwrap_or_else(|_| json!({"error": reply.body.trim()}));
            Ok((reply.status, value))
        }),
        Box::new(move |asker, open, body| {
            let address = rally::marshal::daemon_address();
            rally::answers::through_marshal(&address, home.as_ref(), asker, open, body)
        }),
        key_file.with_file_name(file),
    )))
}

/// When a tick from the viewer wasn't written (RAL-234): whether its item is closed now, by
/// someone else or an earlier tick, read from the ledger rather than told from the refusal's words.
/// A closed item is the tick's answer, `{"already_closed": <its close>}`, and nothing is written;
/// otherwise the refusal stands. A read that fails leaves the refusal standing too.
fn already_closed(backend: &Backend, item: u64) -> Option<Value> {
    let now = now_ms().ok()?;
    let all = backend
        .read_value("/v1/inbox/all", None, &Page::default(), move |ledger, _| {
            Ok(rally::inbox::inbox(ledger, true, now))
        })
        .ok()?;
    let row = all["items"]
        .as_array()?
        .iter()
        .find(|row| row["seq"] == item)?;
    let closed = row.get("closed").filter(|closed| !closed.is_null())?;
    Some(json!({"item": item, "already_closed": closed}))
}

/// How a viewer on the host ticks inbox items off (RAL-146), when it was given `--credential`:
/// through the writer lock, as any write with `--db` is, declared as the operator's.
fn host_ticker(location: Location, credential: String) -> web::Ticker {
    Box::new(move |item| {
        let tick = || -> Result<Value, Box<dyn std::error::Error>> {
            let store = Store::open(&location)?;
            let backend = Backend::File(Box::new(store));
            let body = inbox_close(&backend, item, rally::inbox::VIEWER_TICK_NOTE, "viewer")?;
            let Backend::File(store) = backend else {
                unreachable!("opened on the host");
            };
            let source = Source {
                credential: credential.clone(),
                declared_name: Some(TICK_NAME.to_owned()),
                request: None,
            };
            let record = Record::new(Kind::Declared, source, now_ms()?, body)?;
            Ok(json!({"recorded": store.append(&record)?}))
        };
        tick().or_else(|error| {
            let closed = Store::open(&location)
                .ok()
                .and_then(|store| already_closed(&Backend::File(Box::new(store)), item));
            closed.ok_or(error.to_string())
        })
    })
}

/// Where `rally view` opens the viewer: a browser (the desktop's default, or the one named), or a
/// window of its own (RAL-208).
enum Open {
    Browser(Option<String>),
    /// A window, going to the route if one is given.
    Window(Option<String>),
}

/// Whether no Rally was ever set up here: there's no pairing for a viewer to read with, and none answers.
fn nothing_to_view(config: &Path, bind: Option<&str>) -> Result<bool, String> {
    if view::viewer_pairing(config).exists() {
        return Ok(false);
    }
    let saved: view::Settings =
        view::read_json(&config.with_file_name(view::SETTINGS_FILE))?.unwrap_or_default();
    Ok(!view::answering(bind.unwrap_or(saved.bind())))
}

/// `rally view` (RAL-82): makes sure the viewer runs this build with these settings, then opens it.
fn view_command(
    config: &Path,
    launched: Option<&rally::home::Home>,
    given: &view::Settings,
    restart: bool,
    stop: bool,
    no_open: bool,
    open: Open,
) -> Result<String, Box<dyn std::error::Error>> {
    // The Rally that `rally` started has one viewer, its own (RAL-306). The rest is for a pairing made by hand.
    if let Some(home) = launched {
        let config = rally::parts::person_pairing(home);
        return match rally::launch::dashboard(home, given, restart, stop)? {
            rally::launch::Dashboard::Up(settings, notes) => {
                let log = home.log("viewer")?;
                open_viewer(&config, &settings, notes, &log, no_open, open)
            }
            rally::launch::Dashboard::Stopped(count) => {
                let note = match count {
                    0 => "no viewer was running".to_owned(),
                    _ => format!("stopped {count} that Rally had left running"),
                };
                Ok(json!({"stopped": [note]}).to_string())
            }
        };
    }
    // Not viewer.json: that name is the viewer's read-only pairing, beside client.json.
    let saved_path = config.with_file_name(view::SETTINGS_FILE);
    let run_path = config.with_file_name(view::RUN_FILE);
    let log = config.with_file_name(view::LOG_FILE);
    let saved: view::Settings = view::read_json(&saved_path)?.unwrap_or_default();
    let settings = saved.merged(given);
    if settings != saved {
        view::write_json(&saved_path, &settings)?;
    }
    let bind = settings.bind().to_owned();
    let exe = std::env::current_exe()?;
    let build = view::build_id(rally::COMMIT, &exe)?;
    let running: Option<view::Running> =
        view::read_json(&run_path)?.filter(|r: &view::Running| view::alive(r.pid));
    let ours = running.as_ref().map(|r| r.pid);
    let by_hand: Vec<u32> = view::find_viewers(&bind)
        .into_iter()
        .filter(|pid| Some(*pid) != ours)
        .collect();
    let mut notes: Vec<String> = Vec::new();
    let reason: Option<std::borrow::Cow<str>> = if stop {
        Some("you asked to stop it".into())
    } else if restart {
        Some("you asked to restart it".into())
    } else {
        running
            .as_ref()
            .and_then(|r| view::why_restart(r, &build, &settings))
            .map(std::borrow::Cow::Owned)
    };
    let mut current = running;
    if let Some(reason) = reason {
        if let Some(r) = current.take() {
            view::stop(r.pid)?;
            notes.push(format!("stopped the viewer (process {}): {reason}", r.pid));
        }
        let _ = std::fs::remove_file(&run_path);
        if stop || restart {
            for pid in &by_hand {
                view::stop(*pid)?;
                notes.push(format!(
                    "stopped a viewer started by hand (process {pid}): {reason}"
                ));
            }
        }
    }
    if stop {
        if notes.is_empty() {
            notes.push("no viewer was running".into());
        }
        return Ok(json!({"stopped": notes}).to_string());
    }
    if current.is_none() {
        if view::answering(&bind) {
            if by_hand.is_empty() || restart {
                return Err(format!(
                    "something other than a Rally viewer answers at {bind}: stop it, or use --bind"
                )
                .into());
            }
            notes.push(format!(
                "a viewer started by hand serves {bind}, so it's opened as it is; \
                 `rally view --restart` replaces it with this build and the saved settings"
            ));
        } else {
            // The viewer reads with the read-only pairing when there is one.
            let pairing = view::viewer_pairing(config);
            let global = vec!["--config".to_owned(), pairing.display().to_string()];
            let pid = view::start(&exe, &global, &settings, &log)?;
            view::write_json(
                &run_path,
                &view::Running {
                    pid,
                    build: build.clone(),
                    settings: settings.clone(),
                },
            )?;
            notes.push(format!("started the viewer (process {pid}) at {bind}"));
        }
    }
    open_viewer(config, &settings, notes, &log, no_open, open)
}

/// What `rally view` did, for a person at a terminal (RAL-313).
fn view_words(done: &Value) -> String {
    let sentence = |text: &str| {
        let mut letters = text.chars();
        let first = letters.next().map(|c| c.to_uppercase().to_string());
        format!("{}{}.", first.unwrap_or_default(), letters.as_str())
    };
    let list = |of: &str| {
        let items = done[of].as_array().cloned().unwrap_or_default();
        items
            .iter()
            .filter_map(Value::as_str)
            .map(sentence)
            .collect::<Vec<_>>()
    };
    if done["stopped"].is_array() {
        return list("stopped").join("\n");
    }
    let mut lines = list("notes");
    if let Some(url) = done["open"].as_str() {
        lines.push(format!(
            "Open this address in your browser. It works once, for one minute:\n  {url}"
        ));
    } else if done["window"].is_null() {
        lines.push("The dashboard is open in your browser.".to_owned());
        if let Some(code) = done["code"].as_str() {
            let minutes = done["code_seconds"].as_u64().unwrap_or(0) / 60;
            lines.push(format!(
                "If it asks for a code, paste this one. It works once, for {minutes} minutes:\n\n  {code}\n"
            ));
        }
    } else {
        lines.push("The dashboard is open in its own window.".to_owned());
    }
    lines.join("\n")
}

/// Opens the viewer that runs with `settings`, signed in.
fn open_viewer(
    config: &Path,
    settings: &view::Settings,
    mut notes: Vec<String>,
    log: &Path,
    no_open: bool,
    open: Open,
) -> Result<String, Box<dyn std::error::Error>> {
    let bind = settings.bind().to_owned();
    let exe = std::env::current_exe()?;
    // An open window is brought forward, and taken to the route, rather than a second opened. Its
    // session outlives a restart of the viewer, so it needs no code.
    if let Open::Window(route) = &open {
        let files = window::Files::beside(config);
        if window::steer(&files.socket, route.as_deref()) {
            notes.push(match route {
                Some(route) => format!("brought the open window forward, at {route}"),
                None => "brought the open window forward".to_owned(),
            });
            return Ok(
                json!({"viewer": format!("http://{bind}/"), "window": "reused",
                             "notes": notes})
                .to_string(),
            );
        }
    }
    let key_file = settings
        .key_file
        .clone()
        .unwrap_or_else(|| config.with_file_name("web-key"));
    let browser = match open {
        Open::Browser(browser) => browser,
        Open::Window(route) => {
            let files = window::Files::beside(config);
            let login: Value = serde_json::from_str(&web_login(&bind, &key_file, false)?)?;
            let url = login["open"].as_str().ok_or("the viewer gave no address")?;
            let global = vec!["--config".to_owned(), config.display().to_string()];
            let pid = window::start(&exe, &global, url, route.as_deref(), &files)?;
            notes.push(format!("opened the viewer's window (process {pid})"));
            return Ok(json!({"viewer": format!("http://{bind}/"), "window": pid,
                             "notes": notes, "log": files.log})
            .to_string());
        }
    };
    let mut out = json!({"viewer": format!("http://{bind}/"), "opened": false, "notes": notes,
                         "log": log});
    // Opened without the code, which any account on this computer could read on the browser's command line.
    if !no_open {
        let login: Value = serde_json::from_str(&web_login(&bind, &key_file, true)?)?;
        // An older viewer, started by hand, has no box for it.
        if login["to_paste"] == json!(true)
            && view::open(&format!("http://{bind}/"), browser.as_deref()).is_ok()
        {
            out["opened"] = json!(true);
            for (to, from) in [
                ("code", "code"),
                ("code_seconds", "expires_in_seconds"),
                ("signed_in", "signed_in"),
            ] {
                out[to] = login[from].clone();
            }
            return Ok(out.to_string());
        }
    }
    let login: Value = serde_json::from_str(&web_login(&bind, &key_file, false)?)?;
    out["open"] = login["open"].clone();
    out["note"] = login["note"].clone();
    Ok(out.to_string())
}

/// `rally web --login`: asks the running viewer for a one-time code, showing the key in a header
/// over loopback, never in a URL or an argument, and prints the address to open (RAL-29).
fn web_login(
    bind: &str,
    key_file: &Path,
    to_paste: bool,
) -> Result<String, Box<dyn std::error::Error>> {
    use std::io::{Read, Write};
    let address: std::net::SocketAddr = bind.parse()?;
    if !address.ip().is_loopback() {
        return Err(format!("the viewer only runs on a loopback address, not {address}").into());
    }
    let key = std::fs::read_to_string(key_file)
        .map_err(|e| format!("can't read {}: {e}", key_file.display()))?;
    let key = key.trim();
    let mut stream =
        std::net::TcpStream::connect_timeout(&address, std::time::Duration::from_secs(5))
            .map_err(|e| format!("no viewer is answering at {address}: {e}"))?;
    stream.set_read_timeout(Some(std::time::Duration::from_secs(10)))?;
    write!(
        stream,
        "POST {} HTTP/1.1\r\nHost: {address}\r\nAuthorization: Bearer {key}\r\n\
         {}Content-Length: 0\r\nConnection: close\r\n\r\n",
        web::CODE_PATH,
        if to_paste {
            format!("{}: 1\r\n", web::TO_PASTE)
        } else {
            String::new()
        }
    )?;
    let mut reply = String::new();
    stream.read_to_string(&mut reply)?;
    let (head, body) = reply.split_once("\r\n\r\n").unwrap_or((&reply, ""));
    if !head.starts_with("HTTP/1.1 200") {
        let status = head.lines().next().unwrap_or("no answer");
        return Err(format!("the viewer refused: {status}: {}", body.trim()).into());
    }
    let value: Value =
        serde_json::from_str(body.trim()).map_err(|_| "the viewer sent an unreadable code")?;
    let code = value["code"].as_str().ok_or("the viewer sent no code")?;
    if to_paste {
        return Ok(value.to_string());
    }
    Ok(json!({
        "open": format!("http://{address}/?code={code}"),
        "expires_in_seconds": value["expires_in_seconds"],
        "note": "The code works once. Open it in the browser you'll view from.",
    })
    .to_string())
}

/// Where the viewer reaches the ledger: through the pairing at `config`, or on the host with
/// `location`; and on the host, the credential its ticks are written as, if it may tick (RAL-146).
struct ViewerLedger {
    location: Option<Location>,
    config: PathBuf,
    credential: Option<String>,
}

fn run_viewer(
    bind: &str,
    projects: Option<PathBuf>,
    ledger: ViewerLedger,
    backup: Option<BackupWatch>,
    reads: web::LocalReads,
    sign_in: web::SignIn,
) -> Result<String, Box<dyn std::error::Error>> {
    let ViewerLedger {
        location,
        config,
        credential,
    } = ledger;
    let key_file = sign_in.key_file.as_path();
    let projects_from = projects
        .as_ref()
        .map_or_else(|| json!("built-in"), |path| json!(path));
    let text = match &projects {
        Some(path) => std::fs::read_to_string(path)
            .map_err(|e| format!("can't read {}: {e}", path.display()))?,
        None => DEFAULT_PROJECTS.to_owned(),
    };
    let projects: Vec<Project> = self::projects_from(&text).map_err(|e| {
        let from = projects_from.as_str().unwrap_or("built-in");
        format!("{from} isn't a projects list: {e}")
    })?;
    // A prefix the viewer doesn't list would be silently ignored, so refuse it.
    if let Some(prefix) = reads
        .local
        .by_prefix
        .keys()
        .find(|prefix| !projects.iter().any(|project| &project.prefix == *prefix))
    {
        return Err(format!("--summaries names {prefix}, which isn't a listed project").into());
    }
    let address: std::net::SocketAddr = bind.parse()?;
    if !address.ip().is_loopback() {
        return Err(format!("the viewer only runs on a loopback address, not {address}").into());
    }
    // The viewer key, once the address is known to be loopback: kept in a private file and never
    // printed (RAL-29). A key others can read isn't a key.
    #[cfg(unix)]
    if let Ok(metadata) = std::fs::metadata(key_file) {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o077 != 0 {
            return Err(format!(
                "{} can be read by others; make it private (chmod 600) or remove it",
                key_file.display()
            )
            .into());
        }
    }
    match std::fs::read_to_string(key_file) {
        Ok(text) if web::is_key(text.trim()) => {}
        Ok(_) => return Err(format!("{} doesn't hold a viewer key", key_file.display()).into()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if let Some(parent) = key_file.parent() {
                std::fs::create_dir_all(parent)?;
            }
            rally::access::write_private(key_file, web::new_key()?.as_bytes())?;
        }
        Err(error) => return Err(format!("can't read {}: {error}", key_file.display()).into()),
    }
    let listener = TcpListener::bind(address)?;
    let listening = listener.local_addr()?;
    println!(
        "{}",
        json!({"listening": listening.to_string(), "key_file": key_file,
               "projects": projects_from,
               "sign_in": format!("rally web --bind {listening} --login")})
    );
    std::io::Write::flush(&mut std::io::stdout())?;
    let answers = match &location {
        None => inbox_answers(&config, key_file, reads.home.clone()),
        Some(_) => None,
    };
    let reader = ledger_reader(location.clone(), config.clone(), answers.clone());
    let mark = ledger_mark(location.clone(), config.clone());
    let (tick, tick_as_viewer) = match (&location, credential) {
        (None, _) => inbox_ticker(&config),
        (Some(location), Some(credential)) => {
            (Some(host_ticker(location.clone(), credential)), false)
        }
        // On the host without --credential, the viewer reads only.
        (Some(_), None) => (None, false),
    };
    let story = story_reader(location.clone(), config.clone());
    let past = past_reader(location, config);
    tokio::runtime::Runtime::new()?.block_on(web::serve(
        listener,
        sign_in.clone(),
        projects,
        web::LedgerAccess {
            read: reader,
            tick,
            tick_as_viewer,
            answers,
            mark: Some(mark),
            story,
        },
        past,
        backup,
        reads,
    ))?;
    Ok(json!({"stopped": true}).to_string())
}

/// `rally init`: no ledger, service or credential involved.
fn init(
    files: &[PathBuf],
    dir: Option<&std::path::Path>,
    harness: Option<&str>,
) -> Result<String, Box<dyn std::error::Error>> {
    let start = match dir {
        Some(dir) => dir.to_path_buf(),
        None => std::env::current_dir()?,
    };
    let hint = if dir.is_some() { "" } else { "; pass --dir" };
    let root = rally::init::repo_root(&start)
        .ok_or_else(|| format!("{} isn't in a git repository{hint}", start.display()))?;
    let harness = rally::session::Harness::parse(harness);
    let done = rally::init::run_for(&root, files, harness)?;
    let files: Vec<_> = done
        .iter()
        .map(|(path, outcome)| json!({"file": path.display().to_string(), "outcome": outcome.label()}))
        .collect();
    Ok(json!({"init": files}).to_string())
}

fn run(cli: Cli, command: Command) -> Result<String, Box<dyn std::error::Error>> {
    if let Command::Init {
        files,
        dir,
        harness,
    } = &command
    {
        return init(files, dir.as_deref(), harness.as_deref());
    }
    // These never touch the database, so a stray password file setting mustn't block them.
    let uses_database = !matches!(
        command,
        Command::AddMachine { .. } | Command::Revoke { .. } | Command::Pair
    );
    let location = cli.ledger.location(uses_database)?;
    let ci_wait = match &command {
        Command::Merge { ci_wait, .. } => Duration::from_secs(*ci_wait),
        _ => Duration::ZERO,
    };
    let mut merge_found: Option<rally::merge_check::Reach> = None;
    // What a write on a verified story did, said beside its record's number (RAL-287).
    let mut also_said: Option<String> = None;
    // A submission's diff against the default branch, read here (RAL-226).
    let mut submit_diff: Option<Result<rally::ledger::SubmitDiff, String>> = None;
    let mut submit_local = false;
    let mut submit_evidence = String::new();
    let (kind, body) = match command {
        Command::Setup { .. }
        | Command::Key { .. }
        | Command::WithKey { .. }
        | Command::ReadKey { .. }
        | Command::SawPrompt
        | Command::SawSession
        | Command::MarshalShim { .. }
        | Command::Attach { .. }
        | Command::Status { .. }
        | Command::Stop { .. }
        | Command::Restart { .. }
        | Command::KeepBackups
        | Command::KeepChecks
        | Command::Begin { .. } => return Err("handled before the ledger is read".into()),
        Command::Serve(args) => return rally::serve::run(location, args),
        Command::AddMachine {
            name,
            address,
            state_dir,
            out,
            read_only,
            viewer,
        } => {
            // Claim the file first, so a failure can't leave a machine whose token nobody has.
            create_new_private(&out)?;
            let state = StateDir::open(&state_dir)?;
            let paired = if viewer {
                state.add_viewer(&name, &address)
            } else {
                state.add_machine(&name, &address, read_only)
            };
            let pairing = match paired {
                Ok(pairing) => pairing,
                Err(error) => {
                    let _ = std::fs::remove_file(&out);
                    return Err(error.into());
                }
            };
            if let Err(error) = write_private(&out, pairing.code().as_bytes()) {
                if let Err(revoke) = state.revoke(&name) {
                    eprintln!(
                        "rally: warning: {name} is still paired and its token exists only on this \
                         machine's state, so revoke it by hand: {revoke}"
                    );
                }
                return Err(error.into());
            }
            return Ok(json!({"machine": name, "pair_code_file": out}).to_string());
        }
        Command::Revoke { name, state_dir } => {
            StateDir::open(&state_dir)?.revoke(&name)?;
            return Ok(json!({"revoked": name}).to_string());
        }
        Command::Init { .. } => unreachable!("handled before the ledger is opened"),
        Command::SessionStart { .. }
        | Command::Levi { .. }
        | Command::Roster
        | Command::ReplayCheck { .. }
        | Command::CheckGithubToken { .. }
        | Command::Head { .. }
        | Command::WaitGreen { .. } => {
            unreachable!("handled in main")
        }
        Command::Pair => {
            let mut code = String::new();
            std::io::stdin().read_line(&mut code)?;
            let pairing = Pairing::parse(&code)?;
            let path = config_path(cli.config)?;
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            write_private(&path, serde_json::to_string(&pairing)?.as_bytes())?;
            return Ok(json!({"paired": pairing.address, "config": path}).to_string());
        }
        Command::Web {
            bind,
            projects,
            backup_dir,
            backup_max_age_hours,
            summaries,
            watchman_summaries,
            key_file,
            login,
            new_key,
            code_seconds,
            roster_from,
            home,
        } => {
            let config = config_path(cli.config)?;
            let key_file = key_file.unwrap_or_else(|| config.with_file_name("web-key"));
            if new_key {
                let key = web::new_key()?;
                if let Some(parent) = key_file.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                rally::access::write_private(&key_file, key.as_bytes())?;
                // The kept sessions were made under the old key, so they're of no more use
                // (RAL-80). A viewer already running refuses them anyway.
                let sessions = web::sessions_file(&key_file);
                if let Err(error) = std::fs::remove_file(&sessions)
                    && error.kind() != std::io::ErrorKind::NotFound
                {
                    return Err(format!("can't remove {}: {error}", sessions.display()).into());
                }
                return Ok(json!({"new_key": key_file,
                                 "signed_out": "every browser signed in to a viewer using this file"})
                .to_string());
            }
            if login {
                return web_login(&bind, &key_file, false);
            }
            let backup = backup_dir.map(|dir| BackupWatch {
                dir,
                max_age_hours: backup_max_age_hours,
            });
            let mut local = LocalSummaries {
                watchman: watchman_summaries.map(|path| expand_home(&path)),
                ..LocalSummaries::default()
            };
            for pair in summaries {
                let (prefix, folder) = pair
                    .split_once('=')
                    .ok_or_else(|| format!("--summaries takes PREFIX=FOLDER, not {pair:?}"))?;
                local
                    .by_prefix
                    .insert(prefix.to_owned(), expand_home(std::path::Path::new(folder)));
            }
            // RAL-74: the operator's own list beside the pairing, if there is one, then the built-in.
            let projects = match projects {
                Some(path) => Some(path),
                None => default_projects_file(&config)?,
            };
            return run_viewer(
                &bind,
                projects.clone(),
                ViewerLedger {
                    location,
                    config,
                    credential: cli.credential,
                },
                backup,
                web::LocalReads {
                    local,
                    home: home.map(rally::home::Home::at),
                    roster_from,
                    projects_file: projects,
                },
                web::SignIn {
                    key_file,
                    code_ttl: std::time::Duration::from_secs(code_seconds),
                },
            );
        }
        Command::View {
            restart,
            stop,
            no_open,
            bind,
            projects,
            backup_dir,
            summaries,
            watchman_summaries,
            key_file,
            browser,
            window,
            at,
        } => {
            if let Some(route) = &at
                && !window::valid_route(route)
            {
                return Err(format!(
                    "--at takes a viewer route such as inbox/5846, team/<name> or story/YGG-43, \
                     not {route:?}"
                )
                .into());
            }
            if location.is_some() {
                return Err(
                    "rally view reads through the pairing; on the host, use rally web --db".into(),
                );
            }
            let named = cli.config.is_some();
            let config = config_path(cli.config)?;
            let launched = match rally::parts::home_of(&config) {
                None if !named && !stop && nothing_to_view(&config, bind.as_deref())? => {
                    Some(rally::home::Home::from_env()?)
                }
                launched => launched,
            };
            let absolute = |path: Option<PathBuf>| -> Option<PathBuf> {
                path.map(|p| {
                    let p = expand_home(&p);
                    std::path::absolute(&p).unwrap_or(p)
                })
            };
            let given = view::Settings {
                bind,
                projects: absolute(projects),
                backup_dir: absolute(backup_dir),
                summaries: summaries
                    .into_iter()
                    .map(|pair| match pair.split_once('=') {
                        Some((prefix, folder)) => format!(
                            "{prefix}={}",
                            absolute(Some(folder.into())).unwrap_or_default().display()
                        ),
                        None => pair,
                    })
                    .collect(),
                watchman_summaries: absolute(watchman_summaries),
                key_file: absolute(key_file),
                home: None,
            };
            let open = if window {
                Open::Window(at)
            } else {
                Open::Browser(browser)
            };
            let done = view_command(
                &config,
                launched.as_ref(),
                &given,
                restart,
                stop,
                no_open,
                open,
            )?;
            // A program reads it as it always has.
            return Ok(if std::io::IsTerminal::is_terminal(&std::io::stdout()) {
                view_words(&serde_json::from_str(&done)?)
            } else {
                done
            });
        }
        Command::ViewWindow => {
            let config = config_path(cli.config)?;
            window::run(&window::Files::beside(&config))?;
            return Ok(json!({"window": "closed"}).to_string());
        }
        Command::Backup { to, max_age_hours } => {
            if location.is_some() {
                return Err(
                    "backup reads through the service, from another machine; drop --db".into(),
                );
            }
            let Backend::Service(pairing) =
                Backend::choose(None, &config_path(cli.config)?, false)?
            else {
                unreachable!("without --db, the backend is the service");
            };
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_millis() as i64);
            let fetch = |after: u64| -> Result<rally::backup::Page, String> {
                let path = format!("/v1/export?after={after}");
                let reply = client::request(&pairing, "GET", &path, None, &[])
                    .map_err(|e| e.to_string())?;
                let value = reply_value(&reply).map_err(|e| e.to_string())?;
                serde_json::from_value(value).map_err(|_| "the export can't be read".to_owned())
            };
            return match rally::backup::pull(&to, now, fetch) {
                Ok(pulled) => Ok(json!({
                    "backed_up_to": pulled.head.seq,
                    "added": pulled.added,
                    "expect": format!("{}:{}", pulled.head.seq, pulled.head.hash),
                })
                .to_string()),
                Err(error) => {
                    let age = rally::backup::saved(&to)
                        .ok()
                        .flatten()
                        .map(|saved| (now - saved.at_ms) as f64 / 3_600_000.0);
                    let when = match age {
                        Some(hours) if hours > max_age_hours => {
                            format!("; the last backup was {hours:.1} hours ago, which is overdue")
                        }
                        Some(hours) => format!("; the last backup was {hours:.1} hours ago"),
                        None => "; there's no backup yet".to_owned(),
                    };
                    Err(format!("{error}{when}").into())
                }
            };
        }
        Command::Restore { from } => {
            let location =
                location.ok_or("restore needs --db and --head-file for the new ledger")?;
            let from = from.ok_or("restore with --db needs --from and a backup directory")?;
            let (records, head) = rally::backup::read(&from)?;
            let saved = rally::backup::saved(&from)?;
            let restored = Store::restore(&location, &records)?;
            debug_assert_eq!(restored, head);
            return Ok(json!({
                "restored_to": restored.seq,
                "expect": format!("{}:{}", restored.seq, restored.hash),
                // Behind only if the last backup stopped before saving its head; the records are
                // what was restored.
                "backup_head_file": saved.map(|saved| format!("{}:{}", saved.seq, saved.hash)),
            })
            .to_string());
        }
        Command::AdoptHead => {
            let location = location.ok_or("adopt-head needs --db, on the service's host")?;
            // Under the writer lock, so it can't race the service and wind the head back.
            let head = Store::adopt_head_at(&location)?;
            return Ok(json!({"adopted": head}).to_string());
        }
        Command::Check { expect } => {
            let backend = Backend::choose(location.as_ref(), &config_path(cli.config)?, false)?;
            let result: Value = match &backend {
                Backend::File(store) => {
                    let mut value = json!(store.verify(expect.as_ref())?);
                    value["untrusted_text"] = json!(rally::views::UNTRUSTED_TEXT);
                    value
                }
                Backend::Service(pairing) => {
                    let path = match &expect {
                        Some(head) => format!("/v1/check?seq={}&hash={}", head.seq, head.hash),
                        None => "/v1/check".to_owned(),
                    };
                    reply_value(&client::request(pairing, "GET", &path, None, &[])?)?
                }
            };
            let text = serde_json::to_string_pretty(&result)?;
            if result["ok"] == json!(true) {
                return Ok(text);
            }
            return Err(format!("the ledger failed its check:\n{text}").into());
        }
        Command::Rebased {
            story,
            head,
            checkout,
            base,
            part,
            verified,
        } => {
            if !rally::ledger::is_full_commit(&head) {
                return Err("--head takes a full commit".into());
            }
            let backend = Backend::choose(location.as_ref(), &config_path(cli.config)?, false)?;
            let page = Page {
                after: None,
                before: None,
            };
            let value = backend.read_value(
                &format!("/v1/stories/{}", encode(&story)),
                None,
                &page,
                |ledger, page| views::stories(ledger, Some(&story), page),
            )?;
            let mut out = rebased_value(
                &value["detail"],
                part,
                verified.as_deref(),
                &head,
                &checkout,
                &base,
            );
            out["story"] = json!(story);
            if let Some(k) = part {
                out["part"] = json!(k);
            }
            return Ok(serde_json::to_string_pretty(&out)?);
        }
        Command::Gate { range, repo, allow } => {
            let commits = rally::gate::commits(&repo, &range)?;
            // RAL-103: the base's tip and the head, to check the head contains it.
            let tips = match rally::gate::ends(&range) {
                Some((base, head)) => Some((
                    rally::gate::resolve(&repo, base)?,
                    rally::gate::resolve(&repo, head)?,
                )),
                None => None,
            };
            let backend = Backend::choose(location.as_ref(), &config_path(cli.config)?, false)?;
            let (read, more) =
                backend.read_all("/v1/stories", "stories", GATE_PAGES, |ledger, page| {
                    views::stories(ledger, None, page)
                })?;
            if more {
                return Err("the ledger has more stories than the gate reads: refused".into());
            }
            let stories = read["stories"].as_object().cloned().unwrap_or_default();
            let ancestor = |a: &str, b: &str| rally::gate::is_ancestor(&repo, a, b);
            let mut found = rally::gate::judge_with(
                &range,
                &commits,
                &stories,
                &allow.into_iter().collect(),
                &ancestor,
            );
            if let Some((base, head)) = &tips {
                rally::gate::refuse_stale(&mut found, base, head, &ancestor);
            }
            let text = serde_json::to_string_pretty(&found)?;
            if found["ok"] == json!(true) {
                return Ok(text);
            }
            if let Some((base, head)) = tips.filter(|_| found.get("stale").is_some()) {
                return Err(format!(
                    "the gate refused {range}: its head {head} doesn't contain the base's tip \
                     {base}, so moving or merging it would drop the base's newer commits. Bring the \
                     branch up to date with its base first.\n{text}"
                )
                .into());
            }
            return Err(format!("the gate refused {range}:\n{text}").into());
        }
        Command::Show {
            story,
            as_of,
            after,
            before,
            brief,
            field,
        } => {
            let backend = Backend::choose(location.as_ref(), &config_path(cli.config)?, false)?;
            let path = match &story {
                Some(id) => format!("/v1/stories/{}", encode(id)),
                None => "/v1/stories".to_owned(),
            };
            let page = Page { after, before };
            let value = backend.read_value(&path, as_of, &page, |ledger, page| {
                views::stories(ledger, story.as_deref(), page)
            })?;
            if let Some(name) = field {
                return Ok(views::field(&value, &name)?);
            }
            let value = if brief { views::brief(&value) } else { value };
            return Ok(serde_json::to_string_pretty(&value)?);
        }
        Command::Teams {
            team,
            as_of,
            after,
            before,
        } => {
            let backend = Backend::choose(location.as_ref(), &config_path(cli.config)?, false)?;
            let path = match &team {
                Some(name) => format!("/v1/teams/{}", encode(name)),
                None => "/v1/teams".to_owned(),
            };
            let page = Page { after, before };
            return backend.read(&path, as_of, &page, |ledger, page| {
                views::teams(ledger, team.as_deref(), page)
            });
        }
        Command::Records {
            after,
            change,
            since,
        } => {
            for name in &change {
                rally::records::known_change(name)?;
            }
            let since_ms = match since.as_deref() {
                Some(text) => Some(rally::records::parse_since(text, now_ms()?)?),
                None => None,
            };
            let filter = rally::records::Filter {
                changes: change,
                since_ms,
            };
            let backend = Backend::choose(location.as_ref(), &config_path(cli.config)?, false)?;
            let fetch = |after: u64| -> Result<Value, Box<dyn std::error::Error>> {
                match &backend {
                    Backend::Service(pairing) => reply_value(&client::request(
                        pairing,
                        "GET",
                        &format!("/v1/export?after={after}"),
                        None,
                        &[],
                    )?),
                    Backend::File(store) => {
                        let (records, head) = store.export(after)?;
                        Ok(json!({"records": records, "head": head}))
                    }
                }
            };
            let mut lines = Vec::new();
            rally::records::sweep(after, &filter, fetch, |record| {
                lines.push(record.to_string());
            })?;
            eprintln!("rally records: {}", views::UNTRUSTED_TEXT);
            return Ok(lines.join("\n"));
        }
        Command::Record { team, as_of, after } => {
            let backend = Backend::choose(location.as_ref(), &config_path(cli.config)?, false)?;
            let path = format!("/v1/teams/{}/record", encode(&team));
            let page = Page {
                after,
                before: None,
            };
            return backend.read(&path, as_of, &page, |ledger, page| {
                views::team_record(ledger, &team, page)
            });
        }
        Command::TrackRecord { team, as_of, after } => {
            let backend = Backend::choose(location.as_ref(), &config_path(cli.config)?, false)?;
            let path = match &team {
                Some(name) => format!("/v1/track-records/{}", encode(name)),
                None => "/v1/track-records".to_owned(),
            };
            let page = Page {
                after,
                before: None,
            };
            return backend.read(&path, as_of, &page, |ledger, page| {
                views::track_records(ledger, team.as_deref(), page)
            });
        }
        Command::Broadcast { text } => {
            let backend = Backend::choose(location.as_ref(), &config_path(cli.config)?, false)?;
            let Backend::Service(pairing) = backend else {
                return Err(
                    "rally broadcast goes through the service, which keeps the rally's \
                            room: pair with it rather than use --db"
                        .into(),
                );
            };
            let request = json!({"text": text}).to_string();
            return Ok(reply_value(&client::request(
                &pairing,
                "POST",
                "/v1/rally/broadcast",
                Some(&request),
                &[],
            )?)?
            .to_string());
        }
        Command::Rallies { as_of } => {
            let backend = Backend::choose(location.as_ref(), &config_path(cli.config)?, false)?;
            return backend.read("/v1/rallies", as_of, &Page::default(), views::rallies);
        }
        Command::Blockers { all, as_of, after } => {
            let backend = Backend::choose(location.as_ref(), &config_path(cli.config)?, false)?;
            let path = if all {
                "/v1/blockers/all"
            } else {
                "/v1/blockers"
            };
            let page = Page {
                after,
                before: None,
            };
            return backend.read(path, as_of, &page, |ledger, page| {
                views::blockers(ledger, all, page)
            });
        }
        Command::Block {
            team,
            story,
            on_story,
            on_team,
            note,
        } => {
            let mut body = json!({"change": "block", "team": team, "note": note});
            for (field, value) in [
                ("story", story),
                ("on_story", on_story),
                ("on_team", on_team),
            ] {
                if let Some(value) = value {
                    body[field] = json!(value);
                }
            }
            (Kind::Declared, body)
        }
        Command::Hold {
            team,
            story,
            note,
            releases,
        } => {
            let mut body = json!({"change": "standing", "standing": "hold", "team": team,
                                  "note": note, "releases": releases});
            if let Some(story) = story {
                body["story"] = json!(story);
            }
            (Kind::Declared, body)
        }
        Command::Condition { team, story, note } => {
            let mut body =
                json!({"change": "standing", "standing": "condition", "team": team, "note": note});
            if let Some(story) = story {
                body["story"] = json!(story);
            }
            (Kind::Declared, body)
        }
        Command::Grant {
            team,
            story,
            scope,
            note,
            direct,
            relayed_by,
        } => {
            let given = match (direct, relayed_by) {
                (true, _) => json!({"from": "direct"}),
                (false, Some(by)) => json!({"from": "relayed", "by": by}),
                (false, None) => return Err("say --direct or --relayed-by".into()),
            };
            let mut body = json!({"change": "standing", "standing": "grant", "team": team,
                                  "scope": scope, "note": note, "given": given});
            if let Some(story) = story {
                body["story"] = json!(story);
            }
            (Kind::Declared, body)
        }
        Command::OpenRally {
            name,
            projects,
            teams,
            legs,
        } => {
            let projects: Vec<String> = projects.iter().map(|p| p.trim().to_uppercase()).collect();
            let mut body = json!({"change": "open_rally", "name": name, "projects": projects});
            if !teams.is_empty() {
                body["teams"] = json!(teams);
            }
            if legs.is_empty() {
                (Kind::Declared, body)
            } else {
                // The rally, then each leg as its own record (RAL-212), each checked first so a
                // bad one opens nothing.
                let legs = legs
                    .iter()
                    .map(|pair| match pair.split_once('=') {
                        Some((leg, title))
                            if rally::ledger::is_leg_id(leg.trim()) && !title.trim().is_empty() =>
                        {
                            Ok((leg.trim().to_owned(), title.trim().to_owned()))
                        }
                        _ => Err(format!("--leg takes ID=TITLE, such as 2=Why, not {pair:?}")),
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                let config = config_path(cli.config)?;
                let writer = cli.name.ok_or("--as or RALLY_NAME is needed to write")?;
                let credential = cli.credential.as_deref();
                let mut out =
                    write_declared(location.as_ref(), &config, &writer, credential, body)?;
                let mut recorded = Vec::new();
                for (leg, title) in legs {
                    let body = json!({"change": "rally_leg", "leg": leg, "title": title,
                                      "note": "opened with the rally"});
                    recorded.push(write_declared(
                        location.as_ref(),
                        &config,
                        &writer,
                        credential,
                        body,
                    )?);
                }
                out["legs"] = json!(recorded);
                return Ok(out.to_string());
            }
        }
        Command::RallyLeg {
            action,
            leg,
            title,
            note,
        } => {
            let remove = match action.trim() {
                "add" => false,
                "remove" => true,
                other => return Err(format!("rally-leg takes add or remove, not {other:?}").into()),
            };
            let mut body = json!({"change": "rally_leg", "leg": leg.trim(), "note": note});
            match (remove, title) {
                (true, Some(_)) => {
                    return Err("a leg is removed by its id alone: drop --title".into());
                }
                (false, None) => return Err("rally-leg add needs --title".into()),
                (true, None) => body["remove"] = json!(true),
                (false, Some(title)) => body["title"] = json!(title),
            }
            (Kind::Declared, body)
        }
        Command::Leg {
            story,
            leg,
            team,
            note,
            clear: _,
        } => {
            let mut body = json!({"change": "story_leg", "story": story,
                                  "leg": leg.unwrap_or_default().trim(), "team": team});
            if let Some(note) = note {
                body["note"] = json!(note);
            }
            (Kind::Declared, body)
        }
        Command::RallySession {
            action,
            nickname,
            succeeds,
            note,
        } => {
            let remove = match action.trim() {
                "add" => false,
                "remove" => true,
                other => {
                    return Err(format!("rally-session takes add or remove, not {other:?}").into());
                }
            };
            let mut body = json!({"change": "rally_session", "session": nickname, "note": note});
            if remove {
                body["remove"] = json!(true);
            }
            if let Some(succeeds) = succeeds {
                body["succeeds"] = json!(succeeds);
            }
            (Kind::Declared, body)
        }
        Command::CloseRally { note } => (
            Kind::Declared,
            json!({"change": "close_rally", "note": note}),
        ),
        Command::Event {
            headline,
            severity,
            backing,
        } => {
            let mut body = json!({"change": "event", "headline": headline, "severity": severity});
            if !backing.is_empty() {
                body["backing"] = json!(backing);
            }
            (Kind::Declared, body)
        }
        Command::Inbox { all, action: None } => {
            let backend = Backend::choose(location.as_ref(), &config_path(cli.config)?, false)?;
            let path = if all { "/v1/inbox/all" } else { "/v1/inbox" };
            let now = now_ms()?;
            return backend.read(path, None, &Page::default(), move |ledger, _| {
                Ok(rally::inbox::inbox(ledger, all, now))
            });
        }
        Command::Inbox {
            action:
                Some(InboxAction::Add {
                    team,
                    note,
                    action: _,
                    notice,
                    urgent,
                    ask,
                    story,
                    holds_up_team,
                    holds_up_service,
                }),
            ..
        } => {
            let item = if notice { "notice" } else { "action" };
            let mut body =
                json!({"change": "operator_item", "item": item, "team": team, "note": note});
            if urgent {
                body["urgent"] = json!(true);
            }
            if let Some(ask) = ask {
                body["ask"] = json!(ask);
            }
            if let Some(story) = story {
                body["holds_up"] = json!({"story": story});
            } else if let Some(held) = holds_up_team {
                body["holds_up"] = json!({"team": held});
            } else if holds_up_service {
                body["holds_up"] = json!("service");
            }
            (Kind::Declared, body)
        }
        Command::Inbox {
            action: Some(InboxAction::Done { item, note }),
            ..
        } => {
            let backend =
                Backend::choose(location.as_ref(), &config_path(cli.config.clone())?, false)?;
            (
                Kind::Declared,
                inbox_close(&backend, item, &note, "terminal")?,
            )
        }
        Command::EndStanding { standing, note } => (
            Kind::Declared,
            json!({"change": "end_standing", "standing": standing, "note": note}),
        ),
        Command::Unblock {
            blocker,
            note,
            direct,
            relayed_by,
        } => {
            let mut body = json!({"change": "unblock", "blocker": blocker, "note": note});
            if direct {
                body["answer"] = json!({"from": "direct"});
            } else if let Some(by) = relayed_by {
                body["answer"] = json!({"from": "relayed", "by": by});
            }
            (Kind::Declared, body)
        }
        Command::Shelve { blocker, team } => {
            if location.is_some() {
                return Err(
                    "a shelve goes through the service, whose clock and agreed window decide it; \
                     don't use --db"
                        .into(),
                );
            }
            (
                Kind::Declared,
                json!({"change": "shelve", "blocker": blocker, "team": team}),
            )
        }
        Command::TeamState {
            team,
            status,
            story,
            note,
        } => {
            let mut body = json!({"change": "team_state", "team": team, "status": status});
            if let Some(story) = story {
                body["story"] = json!(story);
            }
            if let Some(note) = note {
                body["note"] = json!(note);
            }
            (Kind::Declared, body)
        }
        Command::Ready { story } => (Kind::Declared, json!({"change": "ready", "story": story})),
        Command::Claim { story, team } => (
            Kind::Declared,
            json!({"change": "claim", "story": story, "team": team}),
        ),
        Command::Release { story, team } => (
            Kind::Declared,
            json!({"change": "release", "story": story, "team": team}),
        ),
        Command::Submit {
            story,
            team,
            evidence,
            untested,
            projects,
            not_checkable,
            part,
            of,
        } => {
            if !not_checkable {
                check_evidence(
                    &story,
                    &evidence,
                    projects.as_deref(),
                    &config_path(cli.config.clone())?,
                )?;
            }
            submit_diff = read_submit_diff(&evidence);
            submit_evidence.clone_from(&evidence);
            submit_local = rally::evidence::parse_local(&evidence).is_some()
                || !rally::merge_check::on_github(&std::env::current_dir()?);
            submission(&story, &team, &evidence, untested, false, part, of)
        }
        Command::Amend {
            story,
            team,
            evidence,
            untested,
            projects,
            not_checkable,
            part,
            of,
        } => {
            if !not_checkable {
                check_evidence(
                    &story,
                    &evidence,
                    projects.as_deref(),
                    &config_path(cli.config.clone())?,
                )?;
            }
            submit_diff = read_submit_diff(&evidence);
            submit_evidence.clone_from(&evidence);
            submit_local = rally::evidence::parse_local(&evidence).is_some()
                || !rally::merge_check::on_github(&std::env::current_dir()?);
            submission(&story, &team, &evidence, untested, true, part, of)
        }
        Command::Verify {
            story,
            note,
            commit,
            team,
            part,
        } => {
            // Nobody else can say whether a local commit is real, so it's looked for here
            // (RAL-278). Evidence that can't be read leaves the refusing to the service.
            let backend = config_path(cli.config.clone())
                .and_then(|config| Backend::choose(location.as_ref(), &config, false));
            let submission = newest_submission(&backend, &story, part).unwrap_or_default();
            let evidence = submission["evidence"].as_str().unwrap_or_default();
            if rally::evidence::parse_local(evidence).is_some()
                && let Some(problem) = local_commit_problem(&commit)
            {
                return Err(problem.into());
            }
            // A verified story takes no second verdict, so its verifier adds to the first one,
            // unless this is history being entered (RAL-287).
            let settled = if cli.entered_at_ms.is_none() {
                settled(&backend, &story, part)?
            } else {
                None
            };
            if let Some(settled) = settled {
                let reader = team.or_else(|| cli.name.clone());
                let (body, said) = also_read(&settled, &story, part, &commit, &note, reader)?;
                also_said = Some(said);
                (Kind::Declared, body)
            } else {
                // History being entered is of work whose branches may be gone. Once a submission is amended, the
                // service takes only its own commit, and its refusal names the amendment.
                if cli.entered_at_ms.is_none()
                    && submission["amend"] != true
                    && let Some(problem) = not_submitted(evidence, &commit)
                {
                    return Err(problem.into());
                }
                let mut body =
                    json!({"change": "verify", "story": story, "note": note, "commit": commit});
                if let Some(team) = team {
                    body["team"] = json!(team);
                }
                if let Some(part) = part {
                    body["part"] = json!(part);
                }
                (Kind::Verified, body)
            }
        }
        Command::SendBack {
            story,
            note,
            commit,
            team,
            part,
        } => {
            let backend = config_path(cli.config.clone())
                .and_then(|config| Backend::choose(location.as_ref(), &config, false));
            let settled = if cli.entered_at_ms.is_none() {
                settled(&backend, &story, part)?
            } else {
                None
            };
            if let Some(settled) = settled {
                let (body, said) =
                    return_verified(&settled, &story, part, commit.as_deref(), &note)?;
                also_said = Some(said);
                (Kind::Verified, body)
            } else {
                let mut body = json!({"change": "send_back", "story": story, "note": note});
                if let Some(commit) = commit {
                    body["commit"] = json!(commit);
                }
                if let Some(team) = team {
                    body["team"] = json!(team);
                }
                if let Some(part) = part {
                    body["part"] = json!(part);
                }
                (Kind::Verified, body)
            }
        }
        Command::RequestRead {
            story,
            commit,
            note,
        } => (
            Kind::Declared,
            json!({"change": "request_read", "story": story, "commit": commit, "note": note}),
        ),
        Command::WithdrawRead {
            story,
            request,
            note,
            as_verifier,
        } => {
            let kind = if as_verifier {
                Kind::Verified
            } else {
                Kind::Declared
            };
            (
                kind,
                json!({"change": "withdraw_read", "story": story, "request": request, "note": note}),
            )
        }
        Command::Designation | Command::Verifications | Command::Handover => {
            if let Some(location) = &location {
                // On the host, without the service's key: nothing counts as designated.
                let store = Store::open_read_only(location)?;
                let report = match command {
                    Command::Verifications => store.verifications_report(None)?,
                    Command::Handover => store.handover_report(None)?,
                    _ => store.designation_report(None)?,
                };
                return Ok(report.to_string());
            }
            let pairing = read_pairing(&config_path(cli.config.clone())?)?;
            let path = match command {
                Command::Verifications => "/v1/verifications",
                Command::Handover => "/v1/handover",
                _ => "/v1/designation",
            };
            let reply = client::request(&pairing, "GET", path, None, &[])?;
            return Ok(reply_value(&reply)?.to_string());
        }
        Command::Stalls {
            projects,
            quiet_after,
            lock,
            hung_after,
            cpu_sample,
            queue,
            queue_wait_after,
            prompts_only,
            digest,
        } => {
            let config = config_path(cli.config)?;
            let hung = hung_after.map(|after_ms| rally::lock_holder::Hung {
                after_ms,
                sample_ms: cpu_sample,
            });
            return stalls_pass(
                projects.as_deref(),
                location.as_ref(),
                &config,
                StallOptions {
                    quiet_after,
                    locks: &lock,
                    hung,
                    cpu_sample,
                    queue: queue.as_deref(),
                    queue_wait_after,
                    prompts_only,
                },
                &digest,
            );
        }
        Command::Wake {
            projects,
            quiet_after,
            interval,
            every,
            state_file,
            report_only,
        } => {
            let config = config_path(cli.config)?;
            let state_file = match state_file {
                Some(path) => path,
                None => config.with_file_name("wake.json"),
            };
            let times = rally::wake::Times {
                quiet_after_ms: quiet_after,
                interval_ms: interval,
            };
            let pass = || {
                wake_pass(
                    projects.as_deref(),
                    location.as_ref(),
                    &config,
                    &state_file,
                    times,
                    report_only,
                )
            };
            let Some(every) = every else {
                return pass();
            };
            // What must hold for a pass to be worth trying: a readable projects list and a
            // pairing or database (RAL-86). Anything else that fails is waited out.
            let preflight = || -> Result<(), Box<dyn std::error::Error>> {
                if let Some(path) = projects.as_deref() {
                    let text = std::fs::read_to_string(path)
                        .map_err(|e| format!("can't read {}: {e}", path.display()))?;
                    projects_from(&text)
                        .map_err(|e| format!("{} isn't a projects list: {e}", path.display()))?;
                }
                Backend::choose(location.as_ref(), &config, false)?;
                Ok(())
            };
            return Err(run_every(every, preflight, pass, |_| true));
        }
        Command::Digest {
            quiet,
            max,
            every,
            watchman,
            state_file,
            report_only,
            pid_file,
            background,
            stop,
            restart,
            gates,
            alarm_after,
        } => {
            let config = config_path(cli.config)?;
            // Read now, so a wrong --gate fails before anything starts.
            let gate_list = gates
                .iter()
                .map(|g| rally::gate_check::Gate::parse(g))
                .collect::<Result<Vec<_>, _>>()?;
            let state_file = state_file.unwrap_or_else(|| config.with_file_name("digest.json"));
            let pid_file = pid_file.unwrap_or_else(|| config.with_file_name("digest.pid"));
            // RAL-154: stop, start and restart the loop by its pid file.
            if stop || restart || background {
                if location.is_some() {
                    return Err(
                        "--stop, --restart and --background run the digest through the \
                                paired service, not --db"
                            .into(),
                    );
                }
                let given = match (every, quiet, max) {
                    (Some(every_ms), Some(quiet_ms), Some(max_ms)) => {
                        Some(rally::digest_loop::Settings {
                            quiet_ms,
                            max_ms,
                            every_ms,
                            watchman: watchman.clone(),
                            state_file: state_file.clone(),
                            config: config.clone(),
                            gates: gates.clone(),
                            alarm_after_ms: Some(alarm_after),
                        })
                    }
                    (Some(_), _, _) => return Err("--every needs --quiet and --max".into()),
                    _ => None,
                };
                // `--restart --gate …` alone keeps the remembered settings with these gates.
                let gates_only = (given.is_none() && !gates.is_empty()).then(|| gates.clone());
                return digest_control(&pid_file, given, gates_only, stop, restart);
            }
            let (Some(quiet), Some(max)) = (quiet, max) else {
                return Err("a digest needs --quiet and --max".into());
            };
            let times = rally::digest::Times {
                quiet_ms: quiet,
                max_ms: max,
            };
            let pass = || {
                digest_pass(
                    location.as_ref(),
                    &config,
                    &state_file,
                    times,
                    watchman.as_deref(),
                    report_only,
                    &gate_list,
                    DigestAlarm {
                        after_ms: alarm_after,
                        credential: cli.credential.as_deref(),
                    },
                )
            };
            let Some(every) = every else {
                return pass();
            };
            let preflight = || -> Result<(), Box<dyn std::error::Error>> {
                Backend::choose(location.as_ref(), &config, false)?;
                Ok(())
            };
            // RAL-154: the loop holds its pid file while it runs, and records how it ended.
            let settings = rally::digest_loop::Settings {
                quiet_ms: quiet,
                max_ms: max,
                every_ms: every,
                watchman: watchman.clone(),
                state_file: state_file.clone(),
                config: config.clone(),
                gates: gates.clone(),
                alarm_after_ms: Some(alarm_after),
            };
            rally::digest_loop::hold(&pid_file, &settings)?;
            let mut said = rally::digest_loop::Said::default();
            let error = run_every(every, preflight, pass, |line| said.is_news(line));
            rally::digest_loop::ended(&pid_file, 1, &error.to_string());
            return Err(error);
        }
        Command::NewStory {
            prefix,
            title,
            roadmap,
            repo,
            projects,
            leg,
        } => {
            if let Some(leg) = &leg
                && !rally::ledger::is_leg_id(leg)
            {
                return Err(format!("--leg is a leg's id, such as 2, not {leg:?}").into());
            }
            let config = config_path(cli.config)?;
            let (roadmap, _) = roadmap_path(
                roadmap,
                Some(&prefix),
                projects.as_deref(),
                &config,
                origin_repo,
            )?;
            let made = new_story(
                &prefix,
                &title,
                (&roadmap, repo.as_deref()),
                location.as_ref(),
                &config,
                cli.name.as_deref(),
                cli.credential.as_deref(),
            )?;
            let Some(leg) = leg else { return Ok(made) };
            // The story is numbered; now the leg it serves, as its own record (RAL-212).
            let mut made: Value = serde_json::from_str(&made)?;
            let story = made["story"].as_str().unwrap_or_default().to_owned();
            let name = cli.name.as_deref().unwrap_or_default();
            let body = json!({"change": "story_leg", "story": story, "leg": leg, "team": name});
            made["leg"] = match write_declared(
                location.as_ref(),
                &config,
                name,
                cli.credential.as_deref(),
                body,
            ) {
                Ok(recorded) => recorded,
                Err(error) => {
                    json!({"error": format!("{story} is numbered, but its leg wasn't recorded: {error}; \
                                                       rally leg {story} {leg} --team <team>")})
                }
            };
            return Ok(made.to_string());
        }
        Command::Next {
            team,
            roadmap,
            prefix,
            projects,
        } => {
            let config = config_path(cli.config)?;
            let roadmap = roadmap_path(
                roadmap,
                prefix.as_deref(),
                projects.as_deref(),
                &config,
                origin_repo,
            )?;
            return next(&team, &roadmap, prefix, location.as_ref(), &config);
        }
        Command::Past { as_of } => {
            let backend = Backend::choose(location.as_ref(), &config_path(cli.config)?, false)?;
            return Ok(serde_json::to_string_pretty(&read_past(&backend, as_of)?)?);
        }
        Command::Brief { digest, watchman } => {
            if watchman {
                let report = if let Some(location) = &location {
                    Store::open_read_only(location)?.watchman_brief_report(None, now_ms()?)?
                } else {
                    let pairing = read_pairing(&config_path(cli.config.clone())?)?;
                    let reply =
                        client::request(&pairing, "GET", "/v1/brief?watchman=true", None, &[])?;
                    // An older service ignores the query: say so (RAL-166).
                    rally::watchman_brief::from_service(reply_value(&reply)?)?
                };
                let mut report = report;
                let config = config_path(cli.config)?;
                report["builds"] = builds_section(location.as_ref(), &config);
                // What a closed window would end (RAL-191): each project's locks and queues.
                report["in_flight"] = rally::in_flight::section(lock_patterns(&config));
                return Ok(report.to_string());
            }
            let mut report = if let Some(location) = &location {
                // On the host, without the service's key: designations can't be checked.
                Store::open_read_only(location)?.brief_report(None, now_ms()?)?
            } else {
                let pairing = read_pairing(&config_path(cli.config.clone())?)?;
                let reply = client::request(&pairing, "GET", "/v1/brief", None, &[])?;
                reply_value(&reply)?
            };
            // Marshal is optional: without it, claims say their sessions couldn't be checked
            // (RAL-120).
            let (roster, roster_read) = rally::shims::roster_or_note(&rally::shims::from_env());
            rally::brief::mark_sessions(&mut report, roster.as_ref());
            report["roster_read"] = roster_read;
            // The rally the watchman starts from (RAL-78), with the projects list the viewer uses.
            let config = config_path(cli.config.clone())?;
            let rallies = Backend::choose(location.as_ref(), &config, false)
                .and_then(|backend| {
                    backend.read_value("/v1/rallies", None, &Page::default(), views::rallies)
                })
                .ok();
            // The brief degrades and never fails (RAL-22a): a bad projects list is noted, not fatal.
            let file = match default_projects_file(&config) {
                Ok(None) => None,
                Ok(Some(path)) => Some(
                    std::fs::read_to_string(&path)
                        .map_err(|error| format!("can't read {}: {error}", path.display())),
                ),
                Err(error) => Some(Err(error.to_string())),
            };
            let (projects, note) = rally::brief::brief_projects(file);
            report["rally"] =
                rally::brief::rally_section(rallies.as_ref(), roster.as_ref(), &projects);
            if let Some(note) = note {
                report["rally"]["projects_note"] = json!(note);
            }
            let listed = projects;
            // Each of the open rally's projects' roadmaps, so the watchman sees which wait for
            // clearance (RAL-129).
            if let Some(projects) = rallies.as_ref().and_then(open_rally_projects)
                && let Ok(backend) = Backend::choose(location.as_ref(), &config, false)
            {
                let mut rows = read_roadmaps(&backend, &projects);
                // RAL-157: say where a roadmap not put forward is kept.
                for row in &mut rows {
                    rally::roadmaps::locate(row, &listed);
                }
                report["roadmaps"] = json!(rows);
            }
            let now = report["now_ms"].as_i64().unwrap_or_default();
            report["digest"] =
                digest_check(&digest, &report["watchmen"], &config_path(cli.config)?, now);
            return Ok(report.to_string());
        }
        Command::Roadmap { prefixes } => {
            let config = config_path(cli.config)?;
            let backend = Backend::choose(location.as_ref(), &config, false)?;
            let prefixes = if prefixes.is_empty() {
                let rallies =
                    backend.read_value("/v1/rallies", None, &Page::default(), views::rallies)?;
                open_rally_projects(&rallies)
                    .ok_or("no rally is open, so name the projects: rally roadmap <PREFIX>...")?
            } else {
                prefixes
            };
            let report = rally::roadmaps::report(read_roadmaps(&backend, &prefixes));
            return Ok(serde_json::to_string_pretty(&report)?);
        }
        Command::Waiting { all } => {
            let backend = Backend::choose(location.as_ref(), &config_path(cli.config)?, false)?;
            let page = Page {
                after: None,
                before: None,
            };
            let path = if all {
                "/v1/waiting?all=true"
            } else {
                "/v1/waiting"
            };
            return backend.read(path, None, &page, |ledger, _| {
                Ok(views::waiting_scoped(
                    ledger,
                    &views::Readers::Unchecked,
                    all,
                ))
            });
        }
        Command::Designate {
            watchman,
            end,
            credential,
            scope,
            key,
        } => {
            // v3 (RAL-63): adding one watchman with a scope, or ending one by name. Otherwise v1 or
            // v2, which replace every watchman in force, or end them all.
            let action = match (end, &watchman, &scope) {
                (false, _, Some(_)) => Some(rally::ledger::DesignateAction::Add),
                (true, Some(_), _) => Some(rally::ledger::DesignateAction::End),
                _ => None,
            };
            // Ending every watchman names none.
            let watchman = if end && action.is_none() {
                None
            } else {
                watchman
            };
            if let Some(scope) = &scope
                && !rally::ledger::is_scope(scope)
            {
                return Err(format!(
                    "--scope must be all, team:<team> or machine:<credential>, not {scope:?}"
                )
                .into());
            }
            if location.is_some() {
                return Err(
                    "designations go through the service, which holds the operator's key; \
                            don't use --db"
                        .into(),
                );
            }
            let pairing = read_pairing(&config_path(cli.config.clone())?)?;
            let check = reply_value(&client::request(&pairing, "GET", "/v1/check", None, &[])?)?;
            let (Some(after_seq), Some(after_hash)) = (
                check["head"]["seq"].as_u64(),
                check["head"]["hash"].as_str(),
            ) else {
                return Err("the service didn't say where the ledger's head is".into());
            };
            let terms = rally::ledger::Terms {
                watchman: watchman.as_deref(),
                credential: credential.as_deref(),
                action,
                scope: scope.as_deref(),
            };
            // A v1 or v2 designation replaces every watchman in force. With more than one in force,
            // that's probably not meant, since adding one takes --scope.
            if action.is_none() && watchman.is_some() {
                let current = client::request(&pairing, "GET", "/v1/designation", None, &[])
                    .ok()
                    .and_then(|reply| reply_value(&reply).ok());
                let names: Vec<String> = current
                    .as_ref()
                    .and_then(|report| report["watchmen"].as_array())
                    .map(|list| {
                        list.iter()
                            .filter_map(|w| w["name"].as_str().map(str::to_owned))
                            .collect()
                    })
                    .unwrap_or_default();
                if names.len() > 1 {
                    eprintln!(
                        "Warning: {} watchmen are in force ({}). Without --scope this designation \
                         replaces all of them with one. To add a watchman beside them, give \
                         --scope; to end one, use --end with its name.",
                        names.len(),
                        names.join(", ")
                    );
                }
            }
            let statement = terms.statement(after_seq, after_hash);
            let public = if key.extension().is_some_and(|e| e == "pub") {
                key.clone()
            } else {
                PathBuf::from(format!("{}.pub", key.display()))
            };
            let fingerprint = rally::designation::OperatorKey::read(&public)?.fingerprint();
            eprintln!(
                "Signing this with {} ({fingerprint}). Read it before you touch:\n{statement}",
                key.display()
            );
            let signature = ssh_sign(&key, &statement)?;
            (Kind::Declared, {
                let mut body = json!({
                    "change": "designate", "watchman": watchman, "after_seq": after_seq,
                    "after_hash": after_hash, "key_fingerprint": fingerprint,
                    "signature": signature,
                });
                if let Some(credential) = &credential {
                    body["credential"] = json!(credential);
                }
                if let Some(action) = action {
                    body["action"] = json!(action);
                }
                if let Some(scope) = &scope {
                    body["scope"] = json!(scope);
                }
                body
            })
        }
        Command::Annotate {
            corrects,
            team,
            note,
            also_read,
        } => {
            let mut body =
                json!({"change": "annotate", "corrects": corrects, "team": team, "note": note});
            if !also_read.is_empty() {
                body["also_read"] = json!(also_read);
            }
            (Kind::Declared, body)
        }
        Command::Withdraw { story, note, ready } => (
            Kind::Declared,
            json!({"change": "withdraw", "story": story, "note": note,
                   "to": if ready { "ready" } else { "dropped" }}),
        ),
        Command::Assign {
            story,
            team,
            note,
            end,
        } => (
            Kind::Declared,
            json!({"change": "assign", "story": story, "team": team, "note": note, "end": end}),
        ),
        Command::Batch {
            action,
            project,
            cars,
            base,
            tip,
            on_batch,
            expect,
            log,
            batch,
            landed,
            failed,
            abandoned,
            gate_log,
            note,
        } => match action.as_str() {
            "start" => {
                let need = |value: Option<String>, flag: &str| {
                    value.ok_or_else(|| format!("a batch start needs --{flag}"))
                };
                let cars = cars
                    .iter()
                    .map(|car| {
                        let mut parts = car.split('@');
                        match (parts.next(), parts.next(), parts.next(), parts.next()) {
                            (Some(story), Some(commit), picked, None) if !story.is_empty() => {
                                let mut car = json!({"story": story, "commit": commit});
                                if let Some(picked) = picked {
                                    car["picked"] = json!(picked);
                                }
                                Ok(car)
                            }
                            _ => Err(format!(
                                "{car:?} isn't a car: give STORY@COMMIT or STORY@COMMIT@PICKED"
                            )),
                        }
                    })
                    .collect::<Result<Vec<Value>, String>>()?;
                let mut body = json!({
                    "change": "batch_start",
                    "project": need(project, "project")?.trim().to_uppercase(),
                    "cars": cars, "base": need(base, "base")?, "tip": need(tip, "tip")?,
                    "note": note,
                });
                if let Some(on) = on_batch {
                    body["on_batch"] = json!(on);
                }
                if let Some(ms) = expect {
                    body["expect_minutes"] = json!(ms.div_ceil(60_000));
                }
                if let Some(log) = log {
                    body["log"] = json!(log);
                }
                (Kind::Declared, body)
            }
            "end" => {
                let batch = batch.ok_or("a batch end needs --batch, the start's record number")?;
                let outcome = match (&landed, failed, abandoned) {
                    (Some(_), false, false) => "landed",
                    (None, true, false) => "failed",
                    (None, false, true) => "abandoned",
                    _ => {
                        return Err(
                            "say how it ended: --landed <sha>, --failed or --abandoned".into()
                        );
                    }
                };
                let mut body = json!({"change": "batch_end", "batch": batch,
                                      "outcome": outcome, "note": note});
                if let Some(sha) = landed {
                    body["landed"] = json!(sha);
                }
                if let Some(path) = gate_log {
                    body["gate_log"] = json!(rally::gate_log::read(&path)?);
                }
                (Kind::Declared, body)
            }
            other => return Err(format!("say start or end, not {other:?}").into()),
        },
        Command::RallyProject {
            action,
            prefix,
            note,
        } => {
            let remove = match action.as_str() {
                "add" => false,
                "remove" => true,
                other => return Err(format!("say add or remove, not {other:?}").into()),
            };
            (
                Kind::Declared,
                json!({"change": "rally_project", "project": prefix.trim().to_uppercase(),
                       "remove": remove, "note": note}),
            )
        }
        Command::Merge {
            story,
            commit,
            unconfirmed,
            ..
        } => {
            // RAL-220: only a commit on the repository's default branch is recorded as merged,
            // unless the writer says it's unconfirmed, which skips the check.
            let mut body = json!({"change": "merge", "story": story, "commit": commit});
            let here = std::env::current_dir()?;
            if unconfirmed {
                body["unconfirmed"] = json!(true);
                // In a project that isn't on GitHub there's always somewhere to look (RAL-366).
                merge_found = rally::merge_check::local_project(&here, &commit)
                    .map(|found| found.unwrap_or_else(rally::merge_check::Reach::Unknown));
            } else {
                let config = config_path(cli.config.clone())?;
                let found = merge_reach(location.as_ref(), &config, &story, &commit);
                // Each refusal ends with what to do. An agent takes a way round that it's offered
                // (RAL-366); `--help` has it.
                match &found {
                    rally::merge_check::Reach::OnDefault { .. } => {}
                    rally::merge_check::Reach::NotOnDefault { branch, .. }
                        if !rally::merge_check::on_github(&here) =>
                    {
                        return Err(format!(
                            "{commit} isn't on {branch}, this project's default branch: merge it \
                             there first, then record it"
                        )
                        .into());
                    }
                    rally::merge_check::Reach::NotOnDefault { branch, how } => {
                        return Err(format!(
                            "{commit} isn't on {branch}, the repository's default branch \
                             ({how}): push or merge it first, then record the commit on \
                             {branch}"
                        )
                        .into());
                    }
                    rally::merge_check::Reach::Unknown(why) => {
                        return Err(format!(
                            "couldn't confirm {commit} is on the repository's default branch: \
                             {why}. Merge it there first if it isn't, then record it in a \
                             checkout of the repository that has it"
                        )
                        .into());
                    }
                }
                merge_found = Some(found);
            }
            (Kind::Declared, body)
        }
        Command::ReadMerged {
            story,
            commit,
            note,
            team,
        } => {
            // W2: an abbreviation is expanded here, by git, so the ledger keeps full hashes.
            let commit = rally::gate::expand_commit(&std::env::current_dir()?, &commit)?;
            let mut body =
                json!({"change": "read_merged", "story": story, "commit": commit, "note": note});
            if let Some(team) = team {
                body["team"] = json!(team);
            }
            (Kind::Verified, body)
        }
        Command::Correct {
            story,
            corrects,
            note,
            state,
            team,
            as_verifier,
            commit,
        } => {
            let mut body = json!({
                "change": "correct", "story": story, "corrects": corrects, "note": note
            });
            if let Some(state) = state {
                body["state"] = json!(state);
            }
            if let Some(team) = team {
                body["team"] = json!(team);
            }
            if let Some(commit) = commit {
                body["commit"] = json!(commit);
            }
            let kind = if as_verifier {
                Kind::Verified
            } else {
                Kind::Declared
            };
            (kind, body)
        }
    };

    let name = cli.name.ok_or("--as or RALLY_NAME is needed to write")?;
    let request_key = cli.request_key;
    let mut body = body;
    if cli.on_behalf {
        let change = body["change"].as_str().unwrap_or_default();
        if !matches!(
            change,
            "claim" | "release" | "submit" | "shelve" | "team_state" | "merge"
        ) {
            return Err(
                "--on-behalf is for claim, release, submit, amend, shelve, team-state and merge"
                    .into(),
            );
        }
        body["on_behalf"] = json!(true);
    }
    let body = match (cli.entered_at_ms, cli.entered_by) {
        (Some(entered_at_ms), Some(entered_by)) => json!({
            "change": "backfill", "entered_at_ms": entered_at_ms, "entered_by": entered_by,
            "entry": body
        }),
        _ => body,
    };
    let config = config_path(cli.config)?;
    let merged = (body["change"] == "merge").then(|| {
        (
            body["story"].as_str().unwrap_or_default().to_owned(),
            body["commit"].as_str().unwrap_or_default().to_owned(),
        )
    });
    let backend = Backend::choose(location.as_ref(), &config, true)?;
    // Said before the rally closes, and again with what it prints (RAL-366).
    let not_merged = (body["change"] == "close_rally")
        .then(|| recorded_not_merged(&backend))
        .flatten();
    if let Some(warning) = &not_merged {
        eprintln!("rally: {}", escape_for_terminal(warning));
    }
    let mut merge_marked = false;
    let mut out = match backend {
        Backend::File(store) => {
            let credential = cli
                .credential
                .ok_or("--credential or RALLY_CREDENTIAL is needed to write with --db")?;
            let source = Source {
                credential,
                declared_name: Some(name),
                request: None,
            };
            let record = Record::new(kind, source, now_ms()?, body)?;
            let seq = store.append(&record)?;
            json!({"recorded": seq})
        }
        Backend::Service(pairing) => {
            // The diff goes in the record only where the service takes it (RAL-226).
            let mut body = body;
            if let Some(Ok(diff)) = &submit_diff
                && body["change"] == "submit"
                && whoami_says(&pairing, "submit_diffs")
            {
                body["diff"] = json!(diff);
            }
            // So does what a merge's commit was missing from (RAL-366).
            if let Some(rally::merge_check::Reach::NotOnDefault { branch, .. }) = &merge_found
                && body["change"] == "merge"
                && whoami_says(&pairing, "merge_checks")
            {
                body["not_on"] = json!(branch);
            }
            let request = json!({"kind": kind, "declared_name": name, "body": body}).to_string();
            let mut out = post_record(&pairing, &request, &body, request_key.as_deref())?;
            merge_marked = body.get("not_on").is_some();
            // Said for a submission only, which is the write that may carry one (RAL-226).
            if submit_diff.is_some() {
                out["diff_recorded"] = json!(body.get("diff").is_some());
            }
            out
        }
    };
    if let Some(said) = also_said {
        out["did"] = json!(said);
    }
    if let Some(diff) = &submit_diff {
        out["diff"] = submit_diff_note(
            diff,
            &submit_evidence,
            submit_local,
            out["diff_recorded"] == true,
        );
    }
    // RAL-171: at a merge, the conditions in force that name the story, and what the merged
    // commit's CI says, read now and printed, recorded nowhere.
    if let Some(found) = merge_found {
        out["on_default_branch"] = found.note();
        if let rally::merge_check::Reach::NotOnDefault { branch, .. } = &found {
            let marked = if merge_marked {
                format!(", marked as not on {branch}")
            } else {
                String::new()
            };
            out["warning"] = json!(format!(
                "this commit isn't on {branch}, so the work isn't merged. It's recorded{marked}. \
                 Merge it, then run `rally merge` again"
            ));
        }
    }
    if let Some(warning) = not_merged {
        out["warning"] = json!(warning);
    }
    if let Some((story, commit)) = merged {
        merge_notes(
            &mut out,
            location.as_ref(),
            &config,
            (&story, &commit),
            ci_wait,
        );
    }
    Ok(out.to_string())
}

/// Writes one declared record, as `name`, to the service or the store, and gives what it said.
fn write_declared(
    location: Option<&Location>,
    config: &Path,
    name: &str,
    credential: Option<&str>,
    body: Value,
) -> Result<Value, Box<dyn std::error::Error>> {
    match Backend::choose(location, config, true)? {
        Backend::File(store) => {
            let credential = credential
                .ok_or("--credential or RALLY_CREDENTIAL is needed to write with --db")?;
            let source = Source {
                credential: credential.to_owned(),
                declared_name: Some(name.to_owned()),
                request: None,
            };
            let record = Record::new(Kind::Declared, source, now_ms()?, body)?;
            Ok(json!({"recorded": store.append(&record)?}))
        }
        Backend::Service(pairing) => {
            let request =
                json!({"kind": Kind::Declared, "declared_name": name, "body": body}).to_string();
            post_record(&pairing, &request, &body, None)
        }
    }
}

/// Sends one record to the service. A write cut off after it was sent says its outcome is unknown
/// and names what to read before retrying (RAL-223), rather than the transport's error alone.
fn post_record(
    pairing: &Pairing,
    request: &str,
    body: &Value,
    key: Option<&str>,
) -> Result<Value, Box<dyn std::error::Error>> {
    // Every write carries an idempotency key (RAL-224): the one given, or a new random one.
    let key = key.map_or_else(|| uuid::Uuid::new_v4().simple().to_string(), str::to_owned);
    send_with_retries(
        || {
            client::request(
                pairing,
                "POST",
                "/v1/records",
                Some(request),
                &[("Idempotency-Key", &key)],
            )
        },
        || keys_kept(pairing),
        std::thread::sleep,
        body,
        &key,
    )
}

/// A `--request-key`: 16 to 64 letters, digits, `-` or `_` (RAL-224).
fn parse_request_key(key: &str) -> Result<String, String> {
    if rally::ledger::is_request_key(key) {
        Ok(key.to_owned())
    } else {
        Err("an idempotency key is 16 to 64 letters, digits, - or _".into())
    }
}

/// The pauses before each resend of a write whose outcome is unknown (RAL-224): about 10 s in all.
const RESEND_PAUSES: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(3),
    Duration::from_secs(6),
];

/// Sends a write, and when its outcome is unknown resends it with the same key, but only to a
/// service that keeps keys, which answers a repeat with the first record (RAL-224). Anything else
/// is returned as it came.
fn send_with_retries(
    mut send: impl FnMut() -> Result<client::Reply, Box<dyn std::error::Error>>,
    mut keys_kept: impl FnMut() -> bool,
    mut pause: impl FnMut(Duration),
    body: &Value,
    key: &str,
) -> Result<Value, Box<dyn std::error::Error>> {
    let mut kept = None;
    let mut resent = 0;
    loop {
        let error = match send() {
            Ok(reply) => return reply_value(&reply),
            Err(error) => error,
        };
        let Some(unknown) = error.downcast_ref::<client::OutcomeUnknown>() else {
            return Err(error);
        };
        let kept = *kept.get_or_insert_with(&mut keys_kept);
        if kept && resent < RESEND_PAUSES.len() {
            pause(RESEND_PAUSES[resent]);
            resent += 1;
            continue;
        }
        let hint = check_hint(body);
        return Err(if kept {
            format!(
                "{unknown}: sent {} times with idempotency key {key}; {hint}, or run the same \
                 command again with --request-key {key}, which records it once at most",
                resent + 1
            )
        } else {
            format!(
                "{unknown}: {hint}. This service doesn't keep idempotency keys, so a retry could \
                 record it twice"
            )
        }
        .into());
    }
}

/// Whether the service keeps idempotency keys (RAL-224), as `/v1/whoami` says. Unread means no.
fn keys_kept(pairing: &Pairing) -> bool {
    whoami_says(pairing, "request_keys")
}

/// Whether `/v1/whoami` says `setting` is on. Unread means no.
fn whoami_says(pairing: &Pairing, setting: &str) -> bool {
    client::request_for(pairing, "GET", "/v1/whoami", Duration::from_secs(5))
        .ok()
        .and_then(|reply| serde_json::from_str::<Value>(&reply.body).ok())
        .is_some_and(|whoami| whoami[setting] == true)
}

/// The evidence commit's diff against its repository's default branch, read in this folder's
/// checkout (RAL-226, RAL-365); none for evidence that names no commit.
fn read_submit_diff(evidence: &str) -> Option<Result<rally::ledger::SubmitDiff, String>> {
    let here = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let home = rally::home::Home::from_env().ok();
    let worktrees = home.map(|home| home.root().join("worktrees"));
    rally::merge_check::submission_diff(&here, evidence, worktrees.as_deref())
}

/// The warning for a submission that changes no file (RAL-365), with how many files in the folder
/// aren't committed: a commit that failed leaves them.
fn nothing_new_warning(name: &str, said: &str, kept: bool, uncommitted: usize) -> String {
    // The Watchman is told from the record's diff, which not every service takes.
    let seen = if kept {
        ", and the Watchman will see this"
    } else {
        ""
    };
    let left = match uncommitted {
        0 => String::new(),
        1 => " 1 file in this folder isn't committed.".to_owned(),
        n => format!(" {n} files in this folder aren't committed."),
    };
    let (what, when) = if name == "already_on" {
        (said.to_owned(), "your work isn't in it")
    } else {
        let it = said.replacen("this commit", "it", 1);
        (
            format!("this commit has no work in it: {it}"),
            "your commit failed",
        )
    };
    format!("{what}. It's recorded{seen}. If {when}, commit your work and run `rally amend`.{left}")
}

/// What `rally submit` prints about its diff (RAL-226): the totals, and a warning naming each file
/// that mostly deletes what the default branch added lately, or that there's no work in it, or why
/// it couldn't be read.
fn submit_diff_note(
    diff: &Result<rally::ledger::SubmitDiff, String>,
    evidence: &str,
    local: bool,
    kept: bool,
) -> Value {
    let read_with = if local {
        "git, in this local repository"
    } else {
        "git, after a fetch"
    };
    match diff {
        Ok(diff) => {
            let mut note = json!({"kind": "observed", "read_with": read_with,
                "against": diff.branch, "base": diff.base,
                "files": diff.files.len() as u64 + diff.more_files,
                "added": diff.added, "deleted": diff.deleted});
            let flagged: Vec<String> = diff
                .flagged()
                .map(|f| format!("{} (from {})", f.path, f.reverts.join(", ")))
                .collect();
            if !flagged.is_empty() {
                note["warning"] = json!(format!(
                    "this mostly deletes lines {} gained lately, in {}: is it reverting someone's \
                     merge, such as after a reset onto a newer {}? Check `git diff {}...<commit>`",
                    diff.branch,
                    flagged.join("; "),
                    diff.branch,
                    &diff.base[..12.min(diff.base.len())]
                ));
            }
            if let Some((name, said)) = diff.nothing_new(evidence) {
                let here = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
                let left = rally::merge_check::uncommitted(&here);
                note["warning"] = json!(nothing_new_warning(name, &said, kept, left));
            }
            note
        }
        Err(why) => json!({"kind": "observed", "unread": why}),
    }
}

/// The body inside a request to `/v1/records`.
fn body_of(request: &str) -> Value {
    serde_json::from_str::<Value>(request).map_or(Value::Null, |r| r["body"].clone())
}

/// What to read to learn whether a cut-off write was recorded (RAL-223): its story's history, or
/// its team's, and otherwise the ledger's newest records.
fn check_hint(body: &Value) -> String {
    let mut entry = body;
    while entry["change"] == "backfill" {
        entry = &entry["entry"];
    }
    if let Some(story) = entry["story"].as_str().filter(|s| !s.is_empty()) {
        format!("run `rally show {story}` and look for it in the history")
    } else if let Some(team) = entry["team"].as_str().filter(|t| !t.is_empty()) {
        format!("run `rally teams {team}` and look for it in the history")
    } else {
        "run `rally check`, whose head is the newest record, and read back from it".into()
    }
}

/// What `rally merge` says beside its record (RAL-171): the conditions in force naming the story,
/// and those naming no story (RAL-175), and the merged commit's CI through `gh`, observed. Each says so when it can't be read; neither
/// changes the merge.
fn merge_notes(
    out: &mut Value,
    location: Option<&Location>,
    config: &Path,
    (story, commit): (&str, &str),
    ci_wait: Duration,
) {
    let backend = Backend::choose(location, config, false);
    let read = |path: &str, local: fn(&rally::ledger::Ledger, &Page) -> Result<Value, String>| {
        backend.as_ref().map_err(|e| e.to_string()).and_then(|b| {
            b.read_value(path, None, &Page::default(), local)
                .map_err(|e| e.to_string())
        })
    };
    out["conditions"] = match read("/v1/standings", views::standings) {
        Ok(standings) => json!(rally::merge_notes::conditions_at_merge(&standings, story)),
        Err(error) => json!({"unread": error}),
    };
    let repo = story_evidence(&backend, story, None).and_then(|evidence| {
        rally::evidence::parse(&evidence)
            .map(|(repo, _)| repo)
            .map_err(|_| "the story's evidence names no GitHub repository".to_owned())
    });
    out["ci"] = rally::merge_notes::ci_note(repo.and_then(|repo| {
        rally::merge_notes::ci_waiting(
            || web::ci_state(&repo, commit),
            ci_wait,
            rally::merge_notes::CI_POLL,
            std::thread::sleep,
        )
    }));
}

/// The verification in force on a story, or on its part (RAL-287).
struct Settled {
    /// The record it was made in.
    seq: u64,
    /// Every commit it covers.
    commits: Vec<String>,
    /// How many of the story's parts were submitted.
    parts: usize,
}

/// The verification in force on `story`, or on its part `part`; `None` when it isn't verified or
/// can't be read, which leaves the answer to the ledger. `Err` once the story is merged.
fn settled(
    backend: &Result<Backend, Box<dyn std::error::Error>>,
    story: &str,
    part: Option<u32>,
) -> Result<Option<Settled>, String> {
    let Ok(backend) = backend else {
        return Ok(None);
    };
    let id = story.to_owned();
    let Ok(shown) = backend.read_value(
        &format!("/v1/stories/{}", encode(story)),
        None,
        &Page::default(),
        move |ledger, page| views::stories(ledger, Some(&id), page),
    ) else {
        return Ok(None);
    };
    let detail = &shown["detail"];
    let history = detail["history"].as_array().cloned().unwrap_or_default();
    let of_part = |entry: &Value| entry["change"]["part"].as_u64() == part.map(u64::from);
    let is = |entry: &Value, change: &str| entry["change"]["change"] == change;
    let found = if part.is_some() {
        // The part's newest record says where it stands.
        let newest = history.iter().rev().find(|entry| {
            of_part(entry)
                && ["submit", "verify", "send_back"]
                    .iter()
                    .any(|c| is(entry, c))
        });
        newest.filter(|entry| is(entry, "verify"))
    } else if detail["state"] == "verified" {
        history.iter().rev().find(|entry| {
            (is(entry, "verify") && of_part(entry))
                || (is(entry, "correct") && entry["change"]["state"] == "verified")
        })
    } else {
        None
    };
    let Some((entry, seq)) = found.and_then(|entry| Some((entry, entry["seq"].as_u64()?))) else {
        return Ok(None);
    };
    if let Some(merged) = detail["merged_commit"].as_str() {
        return Err(format!(
            "{story} is already merged, at {merged}: file a new story for what's wrong"
        ));
    }
    let also = match part {
        Some(part) => &detail["part_list"][part.to_string()]["also_read"],
        None => &detail["also_read"],
    };
    let commits = std::iter::once(&entry["change"]["commit"])
        .chain(also.as_array().into_iter().flatten())
        .filter_map(|commit| commit.as_str().map(str::to_owned))
        .collect();
    let parts: std::collections::BTreeSet<u64> = history
        .iter()
        .filter_map(|entry| entry["change"]["part"].as_u64())
        .collect();
    Ok(Some(Settled {
        seq,
        commits,
        parts: parts.len(),
    }))
}

/// The record that adds `commit` to a verification (RAL-287): the annotation RAL-67 made for it,
/// which the ledger takes only from the verification's own credential and name.
fn also_read(
    settled: &Settled,
    story: &str,
    part: Option<u32>,
    commit: &str,
    note: &str,
    reader: Option<String>,
) -> Result<(Value, String), String> {
    let seq = settled.seq;
    let reader = reader.ok_or("--as or RALLY_NAME is needed to write")?;
    if part.is_none() && settled.parts > 0 {
        return Err(format!(
            "{story} is in parts, so say which one you read again with --part <number>. For its \
             close, use rally annotate --corrects {seq} --team {reader} --also-read {commit} \
             --note \"...\""
        ));
    }
    if settled
        .commits
        .iter()
        .any(|had| had.eq_ignore_ascii_case(commit))
    {
        return Err(format!(
            "record {seq} already covers {commit}, so there's nothing to add"
        ));
    }
    let what = part.map_or_else(|| story.to_owned(), |part| format!("{story} part {part}"));
    Ok((
        json!({"change": "annotate", "corrects": seq, "team": reader, "note": note,
               "also_read": [commit]}),
        format!("{what} stays verified, and record {seq}'s verification now covers {commit} too"),
    ))
}

/// The record that returns a verified story (RAL-287): the correction a verifier could already
/// make, which the ledger refuses from anyone who claimed or submitted the story.
fn return_verified(
    settled: &Settled,
    story: &str,
    part: Option<u32>,
    commit: Option<&str>,
    note: &str,
) -> Result<(Value, String), String> {
    if let Some(part) = part {
        return Err(format!(
            "{story} part {part} is verified, and a verified part can't be returned alone. Tell \
             the team what's wrong: its fix goes in another part or in the story's close. Once \
             the whole story is verified, rally send-back {story} without --part returns it"
        ));
    }
    // A correction's commit is only for one that verifies, so the note says what was read.
    let note = commit.map_or_else(
        || note.to_owned(),
        |commit| format!("{note} (read at {commit})"),
    );
    let whole = if settled.parts > 0 {
        ", as a whole and not one part of it"
    } else {
        ""
    };
    Ok((
        json!({"change": "correct", "story": story, "corrects": settled.seq,
               "state": "sent_back", "note": note}),
        format!(
            "{story} was verified and is now sent back{whole}: its team claims it again, then \
             submits"
        ),
    ))
}

/// A story's newest submission's evidence, or its part `part`'s; empty if there's none.
fn story_evidence(
    backend: &Result<Backend, Box<dyn std::error::Error>>,
    story: &str,
    part: Option<u32>,
) -> Result<String, String> {
    let submission = newest_submission(backend, story, part)?;
    Ok(submission["evidence"]
        .as_str()
        .unwrap_or_default()
        .to_owned())
}

/// A story's newest submission, or its part `part`'s, as it was recorded; null if there's none.
fn newest_submission(
    backend: &Result<Backend, Box<dyn std::error::Error>>,
    story: &str,
    part: Option<u32>,
) -> Result<Value, String> {
    let detail = backend.as_ref().map_err(|e| e.to_string()).and_then(|b| {
        let id = story.to_owned();
        b.read_value(
            &format!("/v1/stories/{}", encode(story)),
            None,
            &Page::default(),
            move |ledger, page| views::stories(ledger, Some(&id), page),
        )
        .map_err(|e| e.to_string())
    })?;
    Ok(detail["detail"]["history"]
        .as_array()
        .into_iter()
        .flatten()
        .rev()
        .find(|entry| {
            entry["change"]["change"] == "submit"
                && part.is_none_or(|part| entry["change"]["part"] == part)
        })
        .map(|entry| entry["change"].clone())
        .unwrap_or_default())
}

/// The merges recorded in the open rally whose commits weren't on the default branch then, and
/// aren't now by this folder's checkout (RAL-366). Where it can't say, what the record says stands.
/// Nothing that can't be read keeps a rally open.
fn recorded_not_merged(backend: &Backend) -> Option<String> {
    let rallies = backend
        .read_value("/v1/rallies", None, &Page::default(), views::rallies)
        .ok()?;
    let opened = rallies["open"]["seq"].as_u64()?;
    let (stories, _) = backend
        .read_all("/v1/stories", "stories", NEXT_PAGES, |ledger, page| {
            views::stories(ledger, None, page)
        })
        .ok()?;
    let here = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let missing: Vec<(String, String)> = stories["stories"]
        .as_object()?
        .iter()
        .filter_map(|(id, story)| {
            let mark = &story["not_on_default"];
            let commit = mark["commit"].as_str()?;
            if mark["seq"].as_u64()? < opened
                || matches!(
                    rally::merge_check::local_project(&here, commit),
                    Some(Ok(rally::merge_check::Reach::OnDefault { .. }))
                )
            {
                return None;
            }
            let said = mark["said"].as_str()?;
            let branch = said
                .strip_prefix("this commit wasn't on ")?
                .strip_suffix(" when the merge was recorded")?;
            let short = &commit[..commit.len().min(7)];
            Some((branch.to_owned(), format!("{id} ({short})")))
        })
        .collect();
    let branch = &missing.first()?.0;
    let named: Vec<&str> = missing.iter().map(|(_, story)| story.as_str()).collect();
    Some(format!(
        "recorded as merged, but not on {branch}: {}. Closing the rally anyway.",
        named.join(", ")
    ))
}

/// Whether `commit` is on the default branch of the story's repository (RAL-220): this folder's
/// checkout first, when it is that repository (or the story names none), then GitHub.
fn merge_reach(
    location: Option<&Location>,
    config: &Path,
    story: &str,
    commit: &str,
) -> rally::merge_check::Reach {
    let backend = Backend::choose(location, config, false);
    let evidence = story_evidence(&backend, story, None).unwrap_or_default();
    let repo = rally::evidence::parse(&evidence).ok().map(|(repo, _)| repo);
    let here = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    // Work named by a local commit lands on the local default branch (RAL-278).
    if rally::evidence::parse_local(&evidence).is_some() {
        return rally::merge_check::local_only(&here, commit)
            .unwrap_or_else(rally::merge_check::Reach::Unknown);
    }
    rally::merge_check::reach(
        || {
            rally::merge_check::local_project(&here, commit)
                .unwrap_or_else(|| rally::merge_check::local(&here, repo.as_deref(), commit))
        },
        || match &repo {
            Some(repo) => rally::merge_check::github(repo, commit),
            None => Err("the story's evidence names no repository to ask".into()),
        },
    )
}

/// A leading `~/` as the home folder, since a shell doesn't expand it after `=`.
fn expand_home(path: &std::path::Path) -> PathBuf {
    match (path.strip_prefix("~"), std::env::var_os("HOME")) {
        (Ok(rest), Some(home)) => PathBuf::from(home).join(rest),
        _ => path.to_owned(),
    }
}

fn now_ms() -> Result<i64, Box<dyn std::error::Error>> {
    Ok(i64::try_from(
        SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis(),
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A command renamed here would quietly go back to asking.
    #[test]
    fn every_command_agents_may_run_unasked_exists() {
        // All of Rally's commands, built unoptimized, need more stack than a test's thread has.
        let test = std::thread::Builder::new().stack_size(16 << 20).spawn(|| {
            let rally = Cli::command();
            for who in ["watchman", "lamplighter", "team-1"] {
                for allowed in rally::settings::allowed_commands(who) {
                    let found = allowed
                        .split(' ')
                        .try_fold(&rally, |command, word| command.find_subcommand(word));
                    assert!(found.is_some(), "there's no `rally {allowed}`");
                }
            }
        });
        test.unwrap().join().unwrap();
    }

    /// RAL-244: a 429 after the client's one wait is said as the rate limit, with when to retry;
    /// any other refusal isn't.
    #[test]
    fn a_rate_limited_error_says_when_to_retry() {
        let refused = |status, retry_after_ms| rally::retry::Refused {
            status,
            reason: "too many requests".into(),
            retry_after_ms,
            older_service: false,
        };
        let said = rate_limited(&refused(429, Some(4_200))).unwrap();
        assert!(
            said.starts_with("the service is rate-limiting this credential (too many requests)"),
            "{said}"
        );
        assert!(said.ends_with("retry in 5 s"), "{said}");
        assert!(
            rate_limited(&refused(429, None))
                .unwrap()
                .ends_with("retry in a few seconds")
        );
        assert_eq!(rate_limited(&refused(409, None)), None);
        let other: Box<dyn std::error::Error> = "no pairing".into();
        assert_eq!(rate_limited(other.as_ref()), None);
        assert_eq!(EXIT_RATE_LIMITED, 75);
    }

    /// RAL-224: a write whose outcome is unknown is resent with its key only to a service that
    /// keeps keys, up to three times; otherwise, or after those, it says what to check and the key.
    #[test]
    fn a_cut_off_write_is_resent_with_its_key_only_where_keys_are_kept() {
        let body = json!({"change": "claim", "story": "RAL-3", "team": "rally"});
        let cut = || -> Result<client::Reply, Box<dyn std::error::Error>> {
            Err(Box::new(client::OutcomeUnknown {
                cause: "reset".into(),
            }))
        };
        let ok = || -> Result<client::Reply, Box<dyn std::error::Error>> {
            Ok(client::Reply {
                status: 200,
                body: r#"{"recorded":7,"repeat":true}"#.into(),
                retry_after_ms: None,
                older_than: None,
            })
        };
        // Cut off twice, then answered: the answer stands, after two pauses.
        let mut sends = 0;
        let mut paused = Vec::new();
        let answer = send_with_retries(
            || {
                sends += 1;
                if sends <= 2 { cut() } else { ok() }
            },
            || true,
            |pause| paused.push(pause),
            &body,
            "0123456789abcdef",
        )
        .unwrap();
        assert_eq!(answer["recorded"], 7);
        assert_eq!(paused, RESEND_PAUSES[..2]);

        // Never answered: four sends in all, and the error gives the key to retry with.
        let mut sends = 0;
        let error = send_with_retries(
            || {
                sends += 1;
                cut()
            },
            || true,
            |_| {},
            &body,
            "0123456789abcdef",
        )
        .unwrap_err()
        .to_string();
        assert_eq!(sends, 4);
        assert!(error.contains("--request-key 0123456789abcdef"), "{error}");
        assert!(error.contains("rally show RAL-3"), "{error}");

        // A service that doesn't keep keys is never resent to.
        let mut sends = 0;
        let error = send_with_retries(
            || {
                sends += 1;
                cut()
            },
            || false,
            |_| panic!("no pause"),
            &body,
            "0123456789abcdef",
        )
        .unwrap_err()
        .to_string();
        assert_eq!(sends, 1);
        assert!(error.contains("could record it twice"), "{error}");

        // Any other failure is returned as it came, without asking about keys.
        let error = send_with_retries(
            || Err("refused (409): no".into()),
            || panic!("not asked"),
            |_| {},
            &body,
            "0123456789abcdef",
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "refused (409): no");
    }

    /// RAL-223: a cut-off write names what to read: its story, its team, or the ledger's head.
    #[test]
    fn a_cut_off_write_names_what_to_check() {
        let story = json!({"change": "claim", "story": "RAL-3", "team": "rally"});
        assert!(check_hint(&story).contains("rally show RAL-3"));
        let team = json!({"change": "team_state", "team": "rally", "status": "working"});
        assert!(check_hint(&team).contains("rally teams rally"));
        let backfill = json!({"change": "backfill", "entered_at_ms": 1, "entered_by": "x",
                              "entry": story});
        assert!(check_hint(&backfill).contains("rally show RAL-3"));
        let other = json!({"change": "unblock", "blocker": 4, "note": "done"});
        assert!(check_hint(&other).contains("rally check"));
        let request = json!({"kind": "declared", "declared_name": "x", "body": team}).to_string();
        assert_eq!(body_of(&request)["team"], "rally");
    }

    #[test]
    fn a_roadmap_path_comes_from_the_flag_the_prefix_the_origin_then_the_default() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("client.json");
        let none = || -> Option<String> { panic!("the origin isn't asked for") };
        let (path, from) =
            roadmap_path(Some("mine.md".into()), Some("DSM"), None, &config, none).unwrap();
        assert_eq!(
            (path, from.as_str()),
            (PathBuf::from("mine.md"), "--roadmap")
        );

        std::fs::write(
            dir.path().join("projects.json"),
            r#"[{"name": "DiscoSim", "prefix": "DSM", "repo": "Castor-o7/DiscoSim",
                 "path": "docs/design/99-roadmap.md", "tick_meaning": "Verified"}]"#,
        )
        .unwrap();
        let (path, from) = roadmap_path(None, Some("dsm"), None, &config, none).unwrap();
        assert_eq!(path, PathBuf::from("docs/design/99-roadmap.md"));
        assert!(from.ends_with("projects.json, for DSM"), "{from}");
        let origin = || Some("castor-o7/discosim".to_owned());
        let (path, _) = roadmap_path(None, None, None, &config, origin).unwrap();
        assert_eq!(path, PathBuf::from("docs/design/99-roadmap.md"));
        let elsewhere = || Some("Castor-o7/elsewhere".to_owned());
        let (path, from) = roadmap_path(None, None, None, &config, elsewhere).unwrap();
        assert_eq!(path, PathBuf::from("docs/roadmap.md"));
        assert!(from.starts_with("the default"), "{from}");

        // Without a projects file beside the pairing, the built-in list, which is empty (RAL-280).
        let (path, from) = roadmap_path(
            None,
            Some("RAL"),
            None,
            &dir.path().join("x/client.json"),
            none,
        )
        .unwrap();
        assert_eq!(path, PathBuf::from("docs/roadmap.md"));
        assert!(from.starts_with("the default"), "{from}");

        // A projects list that won't parse is an error, not a quiet default.
        std::fs::write(dir.path().join("projects.json"), "not json").unwrap();
        assert!(roadmap_path(None, Some("DSM"), None, &config, none).is_err());
    }

    /// RAL-280: nobody but Rally's own builders can look a story number up.
    #[test]
    fn help_names_no_story_and_nothing_of_ours() {
        assert_eq!(
            without_story_numbers("Reads it (RAL-7, RAL-164a), as `x (y)` does (MAR-5)."),
            "Reads it, as `x (y)` does."
        );
        let at = rally::COMMIT.get(..12).unwrap_or("main");
        assert_eq!(
            with_doc_links(
                "See docs/wake.md and docs/wait-green.md. Not docs/roadmap.md or docs/."
            ),
            format!(
                "See https://github.com/Castor-o7/rally/blob/{at}/docs/wake.md and \
                 https://github.com/Castor-o7/rally/blob/{at}/docs/wait-green.md. Not docs/roadmap.md or docs/."
            )
        );
        fn check(command: &mut clap::Command, path: &str) {
            // Its documents are the one thing that's still there.
            let help = command.render_long_help().to_string();
            let help = help.replace("https://github.com/Castor-o7/rally/blob/", "");
            for ours in ["(RAL-", "Castor", "Murph", "muster of", "0xF"] {
                assert!(!help.contains(ours), "{path}: {ours} in {help}");
            }
            for sub in command.get_subcommands_mut() {
                let path = format!("{path} {}", sub.get_name());
                check(sub, &path);
            }
        }
        // All of Rally's commands, built unoptimized, need more stack than a test's thread has.
        let test = std::thread::Builder::new().stack_size(16 << 20).spawn(|| {
            check(
                &mut plain_help(<Cli as clap::CommandFactory>::command()),
                "rally",
            );
        });
        test.unwrap().join().unwrap();
    }
}
