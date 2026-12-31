//! Story states and deterministic replay (RAL-3, RAL-12).
//!
//! The ledger's state is a pure function of its records: this module reads no clock, file or
//! outside system, and keeps its state in ordered maps, so the same records always give identical
//! state. A record's body holds one [`Change`]. A refused change leaves the state untouched.
//!
//! Stories stay in each project's roadmap, so a story here has only its ID, state and history.
//!
//! The check that a verifier isn't the submitter compares declared names, so it catches mistakes,
//! not forgery. See `docs/threat-model.md`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::record::{Kind, Record, Source};

const MAX_TEAM_CHARS: usize = 64;
const MAX_NOTE_CHARS: usize = 4_000;
pub const MAX_ANSWER_CHARS: usize = 2_000;
const MAX_EVIDENCE_CHARS: usize = 1_000;
/// A new story's title (RAL-55), which a roadmap line repeats.
const MAX_TITLE_CHARS: usize = 200;
const MAX_STORY_ID_BYTES: usize = 32;
/// The most parts a story can have (RAL-79).
pub const MAX_PARTS: u32 = 64;

/// A story's state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Ready,
    Claimed,
    InReview,
    Verified,
    SentBack,
    /// Withdrawn by the operator or the watchman (RAL-214): the work was dropped. Terminal, until
    /// a withdraw to ready reopens it.
    Dropped,
}

impl State {
    /// Whether this state belongs to the verifier rather than the team.
    fn is_verifiers(self) -> bool {
        matches!(self, Self::Verified | Self::SentBack)
    }
}

/// What a team says about itself (RAL-2). Declared, so it's the team's account and not a fact.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TeamStatus {
    Available,
    Working,
    Blocked,
    /// Resting by choice: `rally wake` leaves it alone (RAL-54).
    Resting,
}

/// What a v3 designation does to the set of watchmen in force (RAL-63).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DesignateAction {
    /// Adds the watchman, or replaces its earlier designation, leaving the others in force.
    Add,
    /// Ends this watchman's designation, leaving the others in force.
    End,
}

impl DesignateAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Add => "add",
            Self::End => "end",
        }
    }
}

/// What a record does to a story or team. This is the `body` of a record.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "change", rename_all = "snake_case", deny_unknown_fields)]
pub enum Change {
    /// A team marks a story as ready to claim.
    Ready { story: String },
    /// A team takes the next free number for a prefix, as a new ready story with a title
    /// (RAL-55). Refused unless the number is above every one that prefix has in the ledger, so
    /// two teams can't take one number: the writer's lock puts appends in order, and the loser
    /// tries the next.
    NewStory { story: String, title: String },
    /// A team takes a ready or sent-back story.
    Claim {
        story: String,
        team: String,
        /// Recorded by someone other than the team, who says so (RAL-215).
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        on_behalf: bool,
    },
    /// The team holding a claim gives it up.
    Release {
        story: String,
        team: String,
        /// Recorded by someone other than the team, who says so (RAL-215).
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        on_behalf: bool,
    },
    /// The team holding a claim submits it, with evidence such as a commit.
    Submit {
        story: String,
        team: String,
        evidence: String,
        /// What the team didn't test, in its own field rather than mixed into the evidence
        /// (RAL-5). Declared.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        untested: Option<String>,
        /// An amendment (RAL-71): the submitter corrects the evidence of a story still in review,
        /// without a send-back. The state stays In review, and this becomes the latest submission,
        /// so Rally checks the new evidence and readers see it. The earlier submission stays in
        /// the history.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        amend: bool,
        /// The part of a multi-part story this is for (RAL-79). A part has its own submit, read
        /// and amendment, and leaves the story's own state alone. Records without it replay as
        /// before; a binary older than RAL-79 can't replay one with it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        part: Option<u32>,
        /// How many parts the story has, as the team declares it with a part (RAL-79).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        of: Option<u32>,
        /// Recorded by someone other than the team, who says so (RAL-215).
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        on_behalf: bool,
        /// The evidence commit's diff against its merge base with the default branch, as the
        /// submitter's checkout read it (RAL-226). Declared. Written only where the service takes
        /// it (`--submit-diffs`); a build before RAL-226 reads a submit with it as newer.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        diff: Option<SubmitDiff>,
    },
    /// Rally's own check of a submission's evidence against GitHub (RAL-5), observed. It's
    /// evidence, not a verdict: `ci: passed` is GitHub's word on that commit, and RAL-31 still
    /// compares the merged commit with the one read. One per submission, and it changes no state.
    EvidenceCheck {
        story: String,
        /// The submit record it checks.
        submit: u64,
        outcome: crate::evidence::Outcome,
    },
    /// Someone other than the submitter confirms the story, naming the commit they read (RAL-31).
    /// A new record must name it; records written before RAL-31 replay without one.
    Verify {
        story: String,
        note: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        commit: Option<String>,
        /// The reader's own team, declared, so reads can be spread across teams (RAL-57).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        team: Option<String>,
        /// The part of a multi-part story this is for (RAL-79). A part has its own submit, read
        /// and amendment, and leaves the story's own state alone. Records without it replay as
        /// before; a binary older than RAL-79 can't replay one with it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        part: Option<u32>,
    },
    /// Someone other than the submitter returns the story, saying what's missing, and may name the
    /// commit they read.
    SendBack {
        story: String,
        note: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        commit: Option<String>,
        /// The reader's own team, declared (RAL-57).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        team: Option<String>,
        /// The part of a multi-part story this is for (RAL-79). A part has its own submit, read
        /// and amendment, and leaves the story's own state alone. Records without it replay as
        /// before; a binary older than RAL-79 can't replay one with it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        part: Option<u32>,
    },
    /// The story's work was merged at a commit (RAL-33). Merged is independent of Verified: it's
    /// allowed in any state and changes none. It names no merger, since every session shares one
    /// GitHub account, so the record's source says only who recorded it. The team holding the
    /// story records it, or someone else says it's on that team's behalf (RAL-262).
    Merge {
        story: String,
        commit: String,
        /// Recorded with `--unconfirmed` (RAL-220): neither the local checkout nor GitHub said
        /// the commit is on the repository's default branch.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        unconfirmed: bool,
        /// The project's default branch, when the writer's checkout saw that the commit wasn't on it
        /// (RAL-366): the merge was recorded and hadn't happened. Declared. Written only where the
        /// service takes it (`--merge-checks`); a build before RAL-366 reads one as newer.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        not_on: Option<String>,
        /// Recorded by someone other than the team holding the story, who says so (RAL-262, as
        /// RAL-215).
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        on_behalf: bool,
    },
    /// A reader records that they read the commit merged for a Verified story when it differs
    /// from the commits the verification in force covers (RAL-85), such as a head that took a merge
    /// of main after the read. It's the reader's own read, beside the verification, not an addition
    /// to it, so a successor watchman can write it as well as the original verifier. Like a verify,
    /// any verifier who isn't an author writes it; `rally verifications` labels it by the
    /// designation, and nothing gates it.
    ReadMerged {
        story: String,
        commit: String,
        note: String,
        /// The reader's own team, declared (RAL-57).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        team: Option<String>,
    },
    /// An entry made on the fallback board during an outage, backfilled afterwards (RAL-30):
    /// `entry` is the change as it was made, by `entered_by` at `entered_at_ms`. The record's own
    /// source and time stay those of whoever backfilled it and when, so the gap stays visible and a
    /// backfilled record can't pass for a live one. The entry's author checks use `entered_by`.
    Backfill {
        entered_at_ms: i64,
        entered_by: String,
        entry: Box<Change>,
    },
    /// A team says what it's waiting on (RAL-20): with `story`, one of its stories is blocked, and
    /// without, the whole team is. It names what it waits on in `note`, and may name another story
    /// or team in `on_story` and `on_team`, which can be outside the ledger. The blocker is the
    /// record's number, and stays open until an unblock closes it.
    Block {
        team: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        story: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        on_story: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        on_team: Option<String>,
        note: String,
    },
    /// Anyone closes an open blocker, saying why. Who closed it is the record's source. Closing a
    /// question to the operator says where the answer came from (RAL-56); records written before
    /// that replay without it.
    Unblock {
        blocker: u64,
        note: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        answer: Option<Answer>,
    },
    /// A team shelves a story whose question to the operator has had no answer within the window
    /// agreed with the operator, so it can take its next story (RAL-56). It names the open blocker
    /// on the operator that holds the question; closing that blocker answers it, and the story
    /// comes back first. The service sets `window_ms` from its own setting and refuses any other,
    /// and the record's time, which the service stamps, must be at least that long after the
    /// question's.
    Shelve {
        blocker: u64,
        team: String,
        window_ms: u64,
        /// Recorded by someone other than the team, who says so (RAL-215).
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        on_behalf: bool,
    },
    /// Rally itself records the operator as away, when a shelve makes a run of unanswered shelves
    /// as long as the service's setting (RAL-56). Observed, and only Rally writes it.
    OperatorAway {
        entered_at_ms: i64,
        ends_at_ms: i64,
        shelves: Vec<u64>,
    },
    /// Someone asks for a read of the story at a commit before it's merged (RAL-32). Allowed in any
    /// state, since the ask can come before the submission. It stays open until a verify or
    /// send-back answers it, or it's withdrawn.
    RequestRead {
        story: String,
        commit: String,
        note: String,
    },
    /// The operator or the watchman withdraws a story whose work was dropped (RAL-214), from any
    /// state, saying why: to `dropped`, which is terminal, or to `ready`, with no team holding
    /// it. It ends the claim, the assignment and any reads asked for, and leaves the history,
    /// the merge and the leg alone. A dropped story is reopened only by another withdraw, to
    /// ready. The service takes it only from those who may open a rally.
    Withdraw {
        story: String,
        to: State,
        note: String,
    },
    /// The requester, by the same declared name, or a verifier withdraws a requested read.
    WithdrawRead {
        story: String,
        request: u64,
        note: String,
    },
    /// The operator designates a watchman, or with no watchman ends a designation (RAL-51). It
    /// carries the operator's SSH signature over [`designation_statement`], which names the record
    /// just before it. The ledger checks only its form and place; whether the signature is the
    /// operator's is checked by the service, against the operator's key, each time it reports a
    /// designation (see `designation.rs`), because the database can be written past the service.
    Designate {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        watchman: Option<String>,
        /// The credential only the watchman's session holds (RAL-53). With it, the statement is
        /// v2 and a read counts as the watchman's only when made with this credential.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        credential: Option<String>,
        /// Under v3 (RAL-63), whether this adds the watchman to the set in force or ends its
        /// designation, leaving the others. Without it, as under v1 and v2, the designation
        /// replaces the whole set.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        action: Option<DesignateAction>,
        /// Under a v3 add, whose reads a merge waits for: `all`, `team:<team>` or
        /// `machine:<credential>` (RAL-63).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scope: Option<String>,
        after_seq: u64,
        after_hash: String,
        key_fingerprint: String,
        signature: String,
    },
    /// A team annotates an earlier record that names it, to correct it or disagree (RAL-19): one of
    /// its declared states, a blocker it raised or that waits on it, or a record of a story it
    /// held. It changes nothing else, so a verification's outcome stays with the verifier, and it
    /// can't annotate another annotation, so threads stay one deep.
    Annotate {
        corrects: u64,
        team: String,
        note: String,
        /// Commits the verifier also read, added to their own verification in force (RAL-67), for
        /// a story merged in several pull requests. Only from the verification's own credential.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        also_read: Vec<String>,
    },
    /// Annotates an earlier record of the same story, which stays in the history. Can also set the
    /// state: a team can only do that for a story it holds, naming itself in `team`, and moving a
    /// story into or out of a verifier's state takes a verifier. Without a state, it's only an
    /// annotation, which anyone can add, and `team` is ignored. Teams can record a disagreement
    /// this way, and it changes nothing else. Setting the state to Verified names the commit read,
    /// as a verification does (RAL-31); `commit` is refused with any other state.
    Correct {
        story: String,
        corrects: u64,
        note: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        state: Option<State>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        team: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        commit: Option<String>,
    },
    /// A team declares its own state. Being blocked needs a note saying on what.
    TeamState {
        team: String,
        status: TeamStatus,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        story: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
        /// Recorded by someone other than the team, who says so (RAL-215).
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        on_behalf: bool,
    },
    /// A team records something standing in force (RAL-64): a hold and what releases it, a
    /// condition on the order of work, or a grant with its scope and whether it came directly from
    /// the operator or was relayed, and by whom. Declared, and only declared: a grant's record
    /// confers no authority, since approvals come from the operator directly. It stays in force
    /// until an `end_standing` ends it.
    Standing {
        standing: StandingKind,
        team: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        story: Option<String>,
        note: String,
        /// For a hold: what releases it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        releases: Option<String>,
        /// For a grant: what it allows, and where.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scope: Option<String>,
        /// For a grant: whether the operator gave it directly, or it was relayed, and by whom.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        given: Option<Answer>,
    },
    /// Anyone ends a hold, condition or grant in force, saying why (RAL-64).
    EndStanding { standing: u64, note: String },
    /// Someone opens a rally (RAL-76): its name, the projects it works on by story prefix, and the
    /// teams in it. The board the viewer shows starts clean here; nothing before it is removed
    /// from the ledger. Declared. Refused while another rally is open.
    OpenRally {
        name: String,
        projects: Vec<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        teams: Vec<String>,
    },
    /// Someone closes the open rally, saying why (RAL-76). It becomes a past rally, kept whole.
    CloseRally { note: String },
    /// Someone adds a session to the open rally by its Muster nickname, or removes one (RAL-110).
    /// An add with `succeeds` confirms the session as a restart of that one. Declared; the service
    /// takes it only from those who may open a rally.
    RallySession {
        session: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        remove: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        succeeds: Option<String>,
        note: String,
    },
    /// Someone, normally the watchman, assigns a story to a team (RAL-130), or with `end` ends the
    /// story's assignment. Declared: it informs and doesn't command, claims nothing, and confers
    /// no authority, so another team may still claim the story. A newer assignment replaces it,
    /// and the story's merge ends it.
    Assign {
        story: String,
        team: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        end: bool,
        note: String,
    },
    /// Someone adds a project to the open rally by its story prefix, or with `remove` takes one out
    /// (RAL-135), so the rally can follow a team joining or leaving it. Declared; the service takes
    /// it only from those who may open a rally. The rally's projects change from this record on,
    /// and the change is kept with the rally.
    RallyProject {
        project: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        remove: bool,
        note: String,
    },
    /// Someone adds a leg to the open rally, one of the goals its work serves, or with `remove`
    /// takes one out (RAL-212). A leg is a short id, such as `2`, and a one-line title, such as
    /// "Why". Adding an id the rally has already retitles it. Declared; the service takes it only
    /// from those who may open a rally. The rally's legs change from this record on.
    RallyLeg {
        leg: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        title: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        remove: bool,
        note: String,
    },
    /// A team, or the watchman, says which leg of the open rally a story serves (RAL-212), or with
    /// an empty `leg` that it serves none. Declared: the newest record says. It changes nothing
    /// else about the story.
    StoryLeg {
        story: String,
        #[serde(default)]
        leg: String,
        team: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        note: String,
    },
    /// The watchman starts gating a batch of commits together, a "train" (RAL-157): the cars, each
    /// a story with the commit its team sent and the sha it was picked as, the base it was built on
    /// (optionally another batch still gating), and the one sha the gate runs on. Declared; the
    /// service takes it only from those who may open a rally. It changes no story's state: each
    /// landing is still recorded with `merge`. A car's story need only exist, since a story is
    /// often submitted after it lands.
    BatchStart {
        project: String,
        cars: Vec<Car>,
        base: String,
        tip: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        on_batch: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expect_minutes: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        log: Option<String>,
        note: String,
    },
    /// The batch started at record `batch` ended (RAL-157): landed at a sha, failed, or abandoned
    /// (the gate stopped without an answer). Declared, from those who may open a rally.
    BatchEnd {
        batch: u64,
        outcome: BatchOutcome,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        landed: Option<String>,
        /// The gate's log, as the CLI hashed and read it (RAL-162): declared, and refused unless
        /// it names the batch's tip as the commit it ran on.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        gate_log: Option<crate::gate_log::GateLog>,
        note: String,
    },
    /// Anyone records a major event of the open rally (RAL-104): a one-line headline, how serious
    /// it is, and what backs it (record numbers, pull requests, commits or files), if anything.
    /// Declared, like any other claim. It belongs to the open rally, and stays with it once closed.
    Event {
        headline: String,
        severity: Severity,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        backing: Vec<String>,
    },
    /// Someone raises an item for the operator's inbox (RAL-146): an action only the operator can
    /// take, or a notice the operator should know of, in one line, with what it holds up and the
    /// exact command or decision asked for, if there is one. Any team may raise one, as its
    /// declared word; Rally files its own as observed. It stays open until it's closed.
    OperatorItem {
        item: ItemKind,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        urgent: bool,
        /// The team that raised it.
        team: String,
        /// What's needed, in one line.
        note: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        holds_up: Option<HoldsUp>,
        /// The exact command or decision asked of the operator, in one line.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ask: Option<String>,
    },
    /// The operator closes an open operator item, ticking it off (RAL-146): an action done, or a
    /// notice seen. Declared, and says where it was ticked, in a viewer or at a terminal; the
    /// record's credential names the machine. Rally closes one it filed itself, observed, once
    /// what it observed has passed.
    CloseItem {
        item: u64,
        note: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        via: Option<CloseVia>,
    },
    /// The person answers an open item in the operator's inbox, or an open question to the
    /// operator, in their own words (RAL-284). It closes what it answers. A later answer with
    /// other text corrects an earlier one: the newest is in force, and every one is kept. The
    /// service takes one only from the viewer's own pairing, so an agent's can't write it; what
    /// that can't prove is in docs/inbox.md.
    Answer {
        item: u64,
        text: String,
        via: AnswerVia,
    },
}

/// Where the person gave an answer (RAL-284).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnswerVia {
    /// The answer box in a Rally viewer.
    Dashboard,
}

/// One answer the person gave to an inbox item or a question (RAL-284).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Given {
    pub seq: u64,
    pub source: Source,
    pub at_ms: i64,
    pub text: String,
    pub via: AnswerVia,
}

/// Where the operator ticked an item off (RAL-146).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CloseVia {
    /// The tick box in a Rally viewer.
    Viewer,
    /// `rally inbox done` at a terminal.
    Terminal,
}

/// What an item in the operator's inbox is (RAL-146).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemKind {
    /// Something only the operator can do: a token, a sudo step, a merge permission, a purchase.
    Action,
    /// Something the operator should know and needn't act on.
    Notice,
}

/// What an operator item holds up (RAL-146): a story, a team, or the service itself.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum HoldsUp {
    Story(String),
    Team(String),
    Service,
}

/// The most cars in one batch (RAL-157).
pub const MAX_CARS: usize = 30;

/// One car of a batch: a story, the commit its team sent, and the sha it became on the batch.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Car {
    pub story: String,
    pub commit: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub picked: Option<String>,
}

/// How a batch ended (RAL-157).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BatchOutcome {
    Landed,
    Failed,
    Abandoned,
}

/// A batch of commits gated together (RAL-157), as it was started, and its end if it has one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Batch {
    pub seq: u64,
    pub kind: Kind,
    pub source: Source,
    pub at_ms: i64,
    pub project: String,
    pub cars: Vec<Car>,
    pub base: String,
    pub tip: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub on_batch: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expect_minutes: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log: Option<String>,
    pub note: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ended: Option<BatchEnded>,
}

/// How and when a batch ended (RAL-157).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct BatchEnded {
    pub seq: u64,
    pub source: Source,
    pub at_ms: i64,
    pub outcome: BatchOutcome,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub landed: Option<String>,
    /// The gate's log, as the watchman named it (RAL-162). Declared.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gate_log: Option<crate::gate_log::GateLog>,
    pub note: String,
}

/// An item in the operator's inbox, as it was raised (RAL-146), and its close if it has one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct OperatorItem {
    pub seq: u64,
    pub kind: Kind,
    pub source: Source,
    pub at_ms: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backfilled: Option<Backfill>,
    pub item: ItemKind,
    pub urgent: bool,
    pub team: String,
    pub note: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub holds_up: Option<HoldsUp>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ask: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub closed: Option<Closure>,
    /// Where it was ticked off, when the operator closed it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub closed_via: Option<CloseVia>,
    /// The person's answers, oldest first; the last is in force (RAL-284).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub answers: Vec<Given>,
}

/// How serious a rally's event is (RAL-104).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Notice,
    Incident,
}

/// The most things one event can name as backing it (RAL-104).
pub const MAX_EVENT_BACKING: usize = 8;

impl Change {
    /// The story this change is about. A team's state may only mention one.
    fn story(&self) -> &str {
        match self {
            Self::TeamState { story, .. } | Self::Block { story, .. } => {
                story.as_deref().unwrap_or_default()
            }
            Self::Standing { story, .. } => story.as_deref().unwrap_or_default(),
            Self::Unblock { .. }
            | Self::EndStanding { .. }
            | Self::OpenRally { .. }
            | Self::CloseRally { .. }
            | Self::RallySession { .. }
            | Self::RallyProject { .. }
            | Self::RallyLeg { .. }
            | Self::Event { .. }
            | Self::BatchStart { .. }
            | Self::BatchEnd { .. }
            | Self::OperatorItem { .. }
            | Self::CloseItem { .. }
            | Self::Answer { .. }
            | Self::Shelve { .. }
            | Self::OperatorAway { .. }
            | Self::Designate { .. }
            | Self::Annotate { .. } => "",
            Self::Backfill { entry, .. } => entry.story(),
            Self::Ready { story }
            | Self::NewStory { story, .. }
            | Self::Claim { story, .. }
            | Self::Release { story, .. }
            | Self::Submit { story, .. }
            | Self::EvidenceCheck { story, .. }
            | Self::Verify { story, .. }
            | Self::SendBack { story, .. }
            | Self::Merge { story, .. }
            | Self::ReadMerged { story, .. }
            | Self::RequestRead { story, .. }
            | Self::WithdrawRead { story, .. }
            | Self::Withdraw { story, .. }
            | Self::Assign { story, .. }
            | Self::StoryLeg { story, .. }
            | Self::Correct { story, .. } => story,
        }
    }
}

/// That an entry was made on the fallback board during an outage and backfilled afterwards
/// (RAL-30), as the backfiller declares. The entry's own `at_ms` and `source` are the backfill's.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Backfill {
    pub entered_at_ms: i64,
    pub entered_by: String,
}

/// One step in a story's history.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct HistoryEntry {
    pub seq: u64,
    pub kind: Kind,
    pub source: Source,
    pub at_ms: i64,
    /// The change made: for a backfilled entry, the entry itself, with `backfilled` saying so.
    pub change: Change,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backfilled: Option<Backfill>,
    /// Later records that correct this one. The entry itself is never changed otherwise.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub corrected_by: Vec<u64>,
}

impl Story {
    /// The records of this story made while `team` held it, from its claim to its release or a
    /// correction back to Ready, the release included (RAL-19). The team record shows these, and a
    /// team may annotate only these, so the two match.
    pub fn held_by(&self, team: &str) -> BTreeSet<u64> {
        let mut holding = false;
        let mut seqs = BTreeSet::new();
        for entry in &self.history {
            match &entry.change {
                Change::Claim { team: by, .. } => holding = same_name(by, team),
                Change::Correct {
                    state: Some(State::Ready),
                    ..
                } => holding = false,
                _ => {}
            }
            let releasing =
                matches!(&entry.change, Change::Release { team: by, .. } if same_name(by, team));
            if holding || releasing {
                seqs.insert(entry.seq);
            }
            if releasing {
                holding = false;
            }
        }
        seqs
    }
}

/// A story's current state and everything that happened to it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Story {
    pub state: State,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub team: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub submitted_by: Option<String>,
    /// The commit the verifier read, while the story is Verified and its record named one (RAL-31).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verified_commit: Option<String>,
    /// Commits the verifier added as also read to the verification in force (RAL-67), dropped
    /// with it.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub also_read: Vec<String>,
    /// The commit last recorded as merged (RAL-33), whatever the story's state.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub merged_commit: Option<String>,
    /// Reads of the merged commit recorded beside the verification in force (RAL-85), dropped
    /// with it.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub merged_reads: Vec<MergedRead>,
    /// Reads asked for and not yet answered or withdrawn (RAL-32), oldest first. Visible to
    /// whoever merges, until a verify or send-back answers them.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub requested_reads: Vec<RequestedRead>,
    /// Its parts, if it's a multi-part story (RAL-79), by number.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub parts: BTreeMap<u32, Part>,
    /// How many parts the team last said the story has (RAL-79), declared.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parts_of: Option<u32>,
    /// The team the story is assigned to (RAL-130), declared, until it's ended, replaced or the
    /// story merges.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assigned: Option<Assignment>,
    /// The leg of the open rally it serves (RAL-212), as last declared.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub leg: Option<String>,
    pub history: Vec<HistoryEntry>,
    /// The declared names of everyone who ever claimed or submitted it, compared as
    /// [`same_name`] does, so that checking a verifier doesn't search the whole history.
    ///
    /// Not serialized, so a `Story` must only ever be built by [`Ledger::apply`], never read back
    /// from JSON: one rebuilt without it would let an author verify their own story. The state the
    /// service keeps between requests is this same in-memory `Ledger`, built by replay and apply.
    #[serde(skip)]
    authors: BTreeSet<String>,
}

/// A story's assignment to a team (RAL-130): who declared it, and when.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Assignment {
    pub team: String,
    pub seq: u64,
    pub at_ms: i64,
    pub kind: Kind,
    pub source: Source,
    pub note: String,
}

/// A read of a merged commit beside the verification in force (RAL-85): the reader's own record.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct MergedRead {
    pub seq: u64,
    pub at_ms: i64,
    pub kind: Kind,
    pub source: Source,
    pub commit: String,
    pub note: String,
}

/// One part of a multi-part story (RAL-79): submitted, then verified or sent back by someone
/// other than its submitter, while the story itself stays claimed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Part {
    /// In review, Verified or Sent back.
    pub state: State,
    /// The record of its latest submission.
    pub submitted_at: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub submitted_by: Option<String>,
    pub evidence: String,
    /// The commit its reader read, while it's Verified and the read named one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verified_commit: Option<String>,
    /// Commits its verifier also read after the part was verified, such as a head that took a merge
    /// of main (RAL-123). A new read of the part clears them.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub also_read: Vec<String>,
}

impl Story {
    /// How many parts it has: the number the team last declared, else the highest submitted.
    pub fn parts_total(&self) -> u32 {
        let highest = self.parts.keys().next_back().copied().unwrap_or(0);
        self.parts_of.unwrap_or(0).max(highest)
    }

    /// How many of its parts are verified.
    pub fn parts_verified(&self) -> usize {
        self.parts
            .values()
            .filter(|part| part.state == State::Verified)
            .count()
    }

    /// Parts up to the declared total that were never submitted (RAL-79).
    fn missing_parts(&self) -> Vec<u32> {
        (1..=self.parts_total())
            .filter(|k| !self.parts.contains_key(k))
            .collect()
    }

    /// Whether the story's close is what's next (RAL-141): it has parts, every declared part is
    /// verified, and the story itself is still claimed. The holding team's plain submit, then a
    /// verify, closes it; nothing a verifier does alone moves it (docs/parts.md, "The close").
    pub fn close_due(&self) -> bool {
        !self.parts.is_empty()
            && self.state == State::Claimed
            && self.open_parts().is_empty()
            && self.missing_parts().is_empty()
    }

    /// The parts still open: in review or sent back.
    fn open_parts(&self) -> Vec<u32> {
        self.parts
            .iter()
            .filter(|(_, part)| matches!(part.state, State::InReview | State::SentBack))
            .map(|(k, _)| *k)
            .collect()
    }
}

/// A read someone asked for before a merge (RAL-32).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RequestedRead {
    pub seq: u64,
    pub at_ms: i64,
    pub requested_by: String,
    pub commit: String,
    pub note: String,
    /// The commit recorded as merged while this request was still open, if any: the story was
    /// merged before its read, as catapp#78 was.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub merged_before_read: Option<String>,
}

impl Story {
    /// The verified and merged commits when the story has both and they differ (RAL-31). This is
    /// worked out from the ledger alone, so it's observed, not anyone's claim.
    pub fn commit_mismatch(&self) -> Option<(&str, &str)> {
        match (&self.verified_commit, &self.merged_commit) {
            (Some(verified), Some(merged)) if !self.covers(merged) => Some((verified, merged)),
            _ => None,
        }
    }

    /// Every commit the verification in force covers: its own, those its verifier added as also
    /// read (RAL-67), and merged commits read beside it (RAL-85).
    pub fn verified_commits(&self) -> Vec<&str> {
        self.verified_commit
            .iter()
            .chain(&self.also_read)
            .map(String::as_str)
            .chain(self.merged_reads.iter().map(|read| read.commit.as_str()))
            .collect()
    }

    /// Close every open read request whose commit the verification in force covers (RAL-106):
    /// a story already Verified can't be verified again, so a verifier who adds a commit as also
    /// read, or reads a merged commit beside the verification, has answered a request for it.
    fn answer_covered_requests(&mut self) {
        if self.state != State::Verified {
            return;
        }
        let covered: Vec<bool> = self
            .requested_reads
            .iter()
            .map(|read| self.covers(&read.commit))
            .collect();
        let mut covered = covered.into_iter();
        self.requested_reads
            .retain(|_| !covered.next().unwrap_or(false));
    }

    /// Whether the verification in force covers `commit`.
    pub fn covers(&self, commit: &str) -> bool {
        self.verified_commits()
            .iter()
            .any(|covered| covered.eq_ignore_ascii_case(commit))
    }
}

/// Something a team or story is waiting on (RAL-20), and, once closed, who closed it and why.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Blocker {
    pub seq: u64,
    pub kind: Kind,
    pub source: Source,
    pub at_ms: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backfilled: Option<Backfill>,
    /// The team that's waiting.
    pub team: String,
    /// The story that's waiting, when it's a story that's blocked rather than the whole team.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub story: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub on_story: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub on_team: Option<String>,
    pub note: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub closed: Option<Closure>,
    /// Each time the waiting team shelved the story because the operator hadn't answered
    /// (RAL-56), oldest first. More than one only when an away hour ended and it was asked again.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub shelves: Vec<Shelf>,
    /// The person's answers to a question to the operator, oldest first; the last is in force
    /// (RAL-284).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub answers: Vec<Given>,
}

impl Blocker {
    pub fn waits_on_operator(&self) -> bool {
        self.on_team
            .as_deref()
            .is_some_and(|on| same_name(on, OPERATOR))
    }
}

/// The operator treated as away, after a run of unanswered shelves (RAL-56). Recorded by Rally
/// itself, as observed. It lasts until `ends_at_ms`, or until an answer from the operator ends it
/// early, by the service's time on that answer's record.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Away {
    pub seq: u64,
    pub entered_at_ms: i64,
    pub ends_at_ms: i64,
    /// The shelves, by record number, with no answer between them, that caused it.
    pub shelves: Vec<u64>,
    /// The answer that ended it before `ends_at_ms`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ended_early_by: Option<u64>,
    /// When that answer was recorded, by the service's time.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ended_early_at_ms: Option<i64>,
}

impl Away {
    /// Whether it's in force at `at_ms`.
    pub fn active_at(&self, at_ms: i64) -> bool {
        self.ended_early_by.is_none() && at_ms < self.ends_at_ms
    }

    /// When it ended, if it had by `at_ms`: when its hour ran out, or when an answer ended it
    /// early. Either way, what it held is asked again from then.
    pub fn ended_by(&self, at_ms: i64) -> Option<i64> {
        match self.ended_early_at_ms {
            Some(ended) => Some(ended),
            None => (at_ms >= self.ends_at_ms).then_some(self.ends_at_ms),
        }
    }
}

/// Where an answer from the operator came from (RAL-56): straight from the operator, or relayed,
/// and by whom. Declared, like everything an agent records.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "from", rename_all = "snake_case", deny_unknown_fields)]
pub enum Answer {
    Direct,
    Relayed { by: String },
}

/// What a standing record is (RAL-64).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StandingKind {
    /// Work held until something releases it.
    Hold,
    /// A condition on the order of work.
    Condition,
    /// Something the operator allowed, with its scope. Recorded, never conferred.
    Grant,
}

/// A hold, condition or grant, as a team declared it, and its end if it has one (RAL-64).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Standing {
    pub seq: u64,
    pub kind: Kind,
    pub source: Source,
    pub at_ms: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backfilled: Option<Backfill>,
    pub standing: StandingKind,
    pub team: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub story: Option<String>,
    pub note: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub releases: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub given: Option<Answer>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ended: Option<Closure>,
}

/// Who shelved a story waiting on the operator, and when (RAL-56).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Shelf {
    pub seq: u64,
    pub source: Source,
    pub at_ms: i64,
    pub team: String,
    pub window_ms: u64,
}

/// The team name a blocker uses to wait on the operator (RAL-56).
pub const OPERATOR: &str = "operator";

/// Who closed a blocker, when, and why.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Closure {
    pub seq: u64,
    pub kind: Kind,
    pub source: Source,
    pub at_ms: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backfilled: Option<Backfill>,
    pub note: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub answer: Option<Answer>,
}

/// A rally (RAL-76): what it works on and who's in it, as declared when it was opened, and how it
/// was closed, if it has been. The board shows only the open rally's work since it opened.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Rally {
    pub seq: u64,
    pub kind: Kind,
    pub source: Source,
    pub at_ms: i64,
    pub name: String,
    pub projects: Vec<String>,
    pub teams: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub closed: Option<Closure>,
    /// Its major events, oldest first (RAL-104).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub events: Vec<RallyEvent>,
    /// Who recorded under which ledger team while the rally was open (RAL-108): for each team,
    /// each declared name (folded) with its first and last record and the pairing credentials it
    /// used. It's the evidence that ties a restarted session's new nickname to the listed one it
    /// succeeds. Declared, like the names themselves.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub recorded_as: BTreeMap<String, BTreeMap<String, RecordedSpan>>,
    /// Sessions added to or removed from the rally since it opened, oldest first (RAL-110).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub sessions: Vec<RallySessionEntry>,
    /// The projects it opened with, when projects were added or removed since (RAL-135).
    /// `projects` is always the current list.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub opened_with: Option<Vec<String>>,
    /// Projects added to or removed from the rally since it opened, oldest first (RAL-135).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub project_changes: Vec<RallyProjectEntry>,
    /// Its legs (RAL-212), the goals its work serves, in the order they were first added.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub legs: Vec<Leg>,
    /// Once it's closed, the stories planned for it that nobody had started then (RAL-301). Worked
    /// out from the records as each close is applied, and not in any of them: an older build would
    /// refuse to write to a ledger that held a field it doesn't know.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub planned_not_started: Vec<String>,
}

/// One leg of a rally (RAL-212): its id and one-line title, and the record that last set it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Leg {
    pub leg: String,
    pub title: String,
    pub seq: u64,
}

/// Whether `leg` is a leg's id: 1 to 16 letters, digits or hyphens (RAL-212).
pub fn is_leg_id(leg: &str) -> bool {
    !leg.is_empty() && leg.len() <= 16 && leg.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// One project added to or removed from an open rally (RAL-135).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RallyProjectEntry {
    pub seq: u64,
    pub kind: Kind,
    pub source: Source,
    pub at_ms: i64,
    pub project: String,
    pub remove: bool,
    pub note: String,
}

/// One session added to or removed from an open rally (RAL-110). Names are folded.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RallySessionEntry {
    pub seq: u64,
    pub kind: Kind,
    pub source: Source,
    pub at_ms: i64,
    pub session: String,
    pub remove: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub succeeds: Option<String>,
    pub note: String,
}

/// A major event of a rally, as someone declared it (RAL-104).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RallyEvent {
    pub seq: u64,
    pub kind: Kind,
    pub source: Source,
    pub at_ms: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backfilled: Option<Backfill>,
    pub headline: String,
    pub severity: Severity,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub backing: Vec<String>,
}

/// One declared name's records under one team during a rally (RAL-108).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RecordedSpan {
    pub first: u64,
    pub last: u64,
    pub credentials: BTreeSet<String>,
}

/// One declared state of a team.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct TeamEntry {
    pub seq: u64,
    pub kind: Kind,
    pub source: Source,
    pub at_ms: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backfilled: Option<Backfill>,
    pub status: TeamStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub story: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// A team's latest declared state and those before it. The record's kind, source and time travel
/// with it, so a reader can see it's declared and how old it is.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Team {
    pub current: TeamEntry,
    pub history: Vec<TeamEntry>,
}

/// Why a change was refused.
#[derive(Debug, PartialEq, Eq)]
pub enum LedgerError {
    /// The record's body isn't a valid change. Holds the reason.
    InvalidChange(String),
    /// A write to a ledger that holds records newer than this build, which it skipped on replay
    /// (RAL-213). Holds the first.
    OlderThanLedger(Newer),
    /// A change kind or field this build doesn't know (RAL-213): written by a newer build, or sent
    /// by a newer client.
    UnknownToBuild {
        change: String,
        reason: String,
    },
    /// A submit of a story nobody holds a claim on: it was sent back, released or never claimed,
    /// so it needs a claim first (RAL-72).
    ClaimLapsed {
        story: String,
        from: State,
    },
    /// A story ID isn't in the `ABC-1` form.
    InvalidStoryId(String),
    /// A required text field is empty. Holds the field's name.
    EmptyField(&'static str),
    /// Text is over its limit. Holds the field's name and limit in characters.
    TooLong(&'static str, usize),
    /// A team's name has a control character.
    ControlCharacter(&'static str),
    /// A name has a character that shows nothing or changes the text's direction (RAL-41).
    InvisibleCharacter(&'static str),
    /// Records must be applied in order with no gaps.
    OutOfOrder {
        expected: u64,
        found: u64,
    },
    UnknownStory(String),
    AlreadyExists(String),
    /// This change can't happen from the story's current state.
    InvalidTransition {
        story: String,
        from: State,
    },
    /// A different team holds this story.
    WrongTeam {
        story: String,
        holder: String,
    },
    /// This change needs a record of another kind.
    WrongKind {
        expected: Kind,
        found: Kind,
    },
    /// A verifier's declared name matches the submitter's.
    SelfVerification {
        story: String,
        name: String,
    },
    /// Text looks like a secret (RAL-17). Holds the field and the format, never the text.
    SecretLike {
        field: String,
        format: &'static str,
    },
    /// A correction names a record that isn't an earlier record of this story.
    InvalidCorrectionTarget {
        story: String,
        corrects: u64,
    },
    /// A commit isn't a full hash (RAL-31). Doesn't hold the text, which a reader would see.
    InvalidCommit,
    /// A verification, or a correction into Verified, names no commit (RAL-31).
    MissingCommit,
    /// A withdrawal names a record that isn't an open requested read of this story (RAL-32).
    InvalidRequestTarget {
        story: String,
        request: u64,
    },
    /// Someone other than the requester, and not a verifier, tried to withdraw a read.
    NotTheRequester {
        story: String,
        name: String,
    },
    /// An unblock names a record that isn't an open blocker (RAL-20).
    InvalidBlockerTarget(u64),
    /// An `end_standing` names a record that isn't a hold, condition or grant in force (RAL-64).
    InvalidStandingTarget(u64),
    /// A close of something that isn't an open operator item (RAL-146).
    InvalidItemTarget(u64),
    /// The person already gave this answer, at the record named (RAL-284).
    AlreadyAnswered(u64),
    /// A rally is opened while another is open, which names the open one's record (RAL-76).
    RallyAlreadyOpen(u64),
    /// A rally is closed while none is open (RAL-76).
    NoRallyOpen,
    /// A rally's project isn't a story prefix, is named twice, or it names none (RAL-76).
    InvalidRallyProjects,
    /// A rally names a team twice (RAL-76).
    InvalidRallyTeams,
    /// A rally session record's `succeeds` is blank, itself, or on a removal (RAL-110).
    InvalidRallySession,
    /// A shelve names a blocker that isn't an open question to the operator about a story, held
    /// by the shelving team, or that's already shelved (RAL-56).
    InvalidShelf(u64, &'static str),
    /// A new record uses `operator` as its own team's name, which is kept for waiting on the
    /// operator, so no team can look like the operator (RAL-56).
    ReservedTeam,
    /// A new record's idempotency key was used within the window for a different record (RAL-224).
    RequestKeyReused {
        seq: u64,
    },
    /// A new record's idempotency key isn't 16 to 64 letters, digits, `-` or `_` (RAL-224).
    InvalidRequestKey,
    /// A new submit's diff isn't one Rally keeps (RAL-226).
    InvalidSubmitDiff(&'static str),
    /// A new claim, release, submit, shelve or team state whose declared name isn't its team, nor
    /// a confirmed restart of it, and that doesn't say it's on behalf of the team (RAL-215).
    NotOwnTeam {
        name: String,
        team: String,
    },
    /// A new merge of a story another team holds, by a name that isn't that team nor a confirmed
    /// restart of it, and that doesn't say it's on the team's behalf (RAL-262).
    NotOwnMerge {
        name: String,
        team: String,
        story: String,
    },
    /// An evidence check that doesn't fit the story's submissions (RAL-5).
    InvalidEvidenceCheck(u64, &'static str),
    /// A submit of a story already in review, which an amendment does instead (RAL-71).
    AlreadyInReview(String),
    /// Something a part can't do in its state (RAL-79), with what to do instead.
    Part {
        story: String,
        part: u32,
        why: String,
    },
    /// A verifier's change to a parts story whose every part is verified but whose close hasn't
    /// been submitted (RAL-141): the holding team's plain submit is what's next.
    CloseNeeded {
        story: String,
        team: Option<String>,
    },
    /// A final verify of a story with parts still in review or sent back (RAL-79).
    PartsOpen {
        story: String,
        parts: Vec<u32>,
        /// Declared with `--of` and never submitted.
        missing: Vec<u32>,
    },
    /// An amendment of a story that isn't in review (RAL-71).
    NotInReview {
        story: String,
        from: State,
    },
    /// An amendment that changes neither the evidence nor what wasn't tested (RAL-71).
    NothingAmended(String),
    /// A read names a commit other than the amended evidence's (RAL-71).
    ReadBeforeAmendment {
        story: String,
        amended_at: u64,
        commit: String,
    },
    /// Someone other than the submitter tried to amend a submission (RAL-71).
    NotTheSubmitter {
        story: String,
        submitter: String,
    },
    /// A merged-commit read names a commit other than the latest recorded merge, or there's none
    /// (RAL-85).
    NotTheMergedCommit {
        story: String,
        merged: Option<String>,
    },
    /// A merged-commit read of a commit the verification already covers (RAL-85).
    AlreadyCovered(String),
    /// A new story's number isn't above every one its prefix has in the ledger (RAL-55).
    NumberTaken {
        story: String,
        highest: u64,
    },
    /// A read names the story's own team as the reader's (RAL-57).
    ReaderIsAuthor(String),
    /// An away record that doesn't follow from the ledger (RAL-56).
    InvalidAway(&'static str),
    /// Closing a question to the operator must say where the answer came from, and closing any
    /// other blocker mustn't (RAL-56).
    AnswerSource(&'static str),
    /// A story is named as waiting on itself.
    BlockedOnItself(String),
    /// An annotation names a record that isn't an earlier record naming its team (RAL-19), and
    /// that its team didn't write as a read (RAL-123). `may` says who may annotate it, when the
    /// record exists.
    InvalidAnnotationTarget {
        corrects: u64,
        team: String,
        may: Option<String>,
    },
    /// An annotation names another annotation; annotate the original (RAL-19).
    AnnotationOfAnnotation(u64),
    /// A designation doesn't name the record just before it (RAL-51).
    DesignationOutOfPlace {
        seq: u64,
        after_seq: u64,
    },
    /// A designation's fields aren't in their form (RAL-51). Holds which.
    InvalidDesignation(&'static str),
    /// The service refused a designation: no operator key, the wrong place, or a signature that
    /// isn't the operator's (RAL-51). Holds why.
    DesignationRefused(String),
    /// A backfilled entry's time isn't before the record's own (RAL-30).
    BackfillNotEarlier {
        entered_at_ms: i64,
        at_ms: i64,
    },
}

impl LedgerError {
    /// The HTTP status the service refuses with (0xF triage J9): 422 for input that's malformed
    /// whatever the ledger holds, 403 for a writer who may not make this change, and 409 for a
    /// change the ledger's current state refuses. Before, every refusal was a 409, which reads as
    /// a race. None of the three is retried.
    pub fn status(&self) -> u16 {
        match self {
            Self::InvalidChange(_)
            | Self::InvalidStoryId(..)
            | Self::EmptyField(_)
            | Self::TooLong { .. }
            | Self::ControlCharacter(_)
            | Self::InvisibleCharacter { .. }
            | Self::SecretLike { .. }
            | Self::InvalidCommit { .. }
            | Self::MissingCommit { .. }
            | Self::InvalidRallyProjects
            | Self::InvalidRallyTeams
            | Self::InvalidAway { .. }
            | Self::InvalidDesignation(..)
            | Self::InvalidRequestKey => 422,
            Self::WrongTeam { .. }
            | Self::WrongKind { .. }
            | Self::SelfVerification { .. }
            | Self::NotTheRequester { .. }
            | Self::NotTheSubmitter { .. }
            | Self::ReaderIsAuthor { .. }
            | Self::NotOwnTeam { .. }
            | Self::NotOwnMerge { .. } => 403,
            _ => 409,
        }
    }
}

impl fmt::Display for LedgerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidChange(reason) => write!(f, "invalid change: {reason}"),
            Self::OlderThanLedger(newer) => write!(f, "{newer}"),
            Self::UnknownToBuild { change, reason } => write!(
                f,
                "this build doesn't know the change `{change}` ({reason}): a newer build wrote it, or \
                 a newer client sent it, so this one needs a deploy first"
            ),
            Self::InvalidStoryId(id) => write!(
                f,
                "story ID {id:?} isn't in the form ABC-123: capital letters, a hyphen, then a \
                 number with no leading zero and nothing after it, so DSM-45b and DSM-045 are \
                 refused; for a new story, take the next number with rally new-story <PREFIX>"
            ),
            Self::EmptyField(field) => write!(f, "{field} is empty"),
            Self::TooLong(field, limit) => write!(f, "{field} is over {limit} characters"),
            Self::ControlCharacter(field) => write!(f, "{field} has a control character"),
            Self::InvisibleCharacter(field) => write!(
                f,
                "{field} has an invisible or direction-changing character, so it could look like \
                 another name"
            ),
            Self::OutOfOrder { expected, found } => {
                write!(f, "expected record {expected}, found record {found}")
            }
            Self::UnknownStory(story) => write!(f, "{story} isn't in the ledger"),
            Self::AlreadyExists(story) => write!(f, "{story} is already in the ledger"),
            Self::InvalidTransition { story, from } => {
                write!(f, "{story} can't make this change from {from:?}")?;
                match from {
                    // A dead end for a dropped piece of work names its exit (RAL-214).
                    State::Verified => write!(
                        f,
                        ": it's already verified. Until it's merged, its verifier adds a commit \
                         they also read with rally verify {story} --commit <full commit> --note \
                         \"...\", and a reader returns it with rally send-back {story} --note \
                         \"...\". Once it's merged, file a new story for what's wrong"
                    ),
                    State::InReview | State::SentBack => write!(
                        f,
                        "; if its work was dropped, the operator or the watchman withdraws it \
                         with rally withdraw {story} --note \"...\" (to dropped, or --ready to \
                         free it)"
                    ),
                    State::Dropped => write!(
                        f,
                        "; it was withdrawn as dropped, and rally withdraw {story} --ready \
                         --note \"...\" by the operator or the watchman reopens it"
                    ),
                    State::Ready | State::Claimed => Ok(()),
                }
            }
            Self::CloseNeeded { story, team } => write!(
                f,
                "{story} has every part verified, and its close is what's next: {} runs `rally \
                 submit {story} --team {} --evidence ...` (no --part), then a verifier verifies \
                 it at that commit. See docs/parts.md",
                team.as_deref().unwrap_or("the holding team"),
                team.as_deref().unwrap_or("<team>"),
            ),
            Self::ClaimLapsed { story, from } => match from {
                State::SentBack => write!(
                    f,
                    "{story} was sent back, so its claim has lapsed: re-claim first with \
                     rally claim {story} --team <team>, then submit"
                ),
                State::Dropped => write!(
                    f,
                    "{story} was withdrawn as dropped, so it can't be submitted; rally withdraw \
                     {story} --ready --note \"...\" by the operator or the watchman reopens it"
                ),
                _ => write!(
                    f,
                    "{story} isn't claimed (it's {from:?}): claim it first with \
                     rally claim {story} --team <team>, then submit"
                ),
            },
            Self::WrongTeam { story, holder } => write!(f, "{story} is held by {holder}"),
            Self::WrongKind { expected, found } => {
                write!(f, "this change needs a {expected:?} record, not {found:?}")
            }
            Self::SelfVerification { story, name } => {
                write!(f, "{name} submitted {story}, so can't verify it")
            }
            Self::SecretLike { field, format } => write!(
                f,
                "{field} looks like it holds a {format}, so it wasn't recorded; if it's real, revoke it"
            ),
            Self::InvalidCorrectionTarget { story, corrects } => {
                write!(f, "record {corrects} isn't an earlier record of {story}")
            }
            Self::InvalidCommit => write!(f, "commit must be a full hash: 40 or 64 hex digits"),
            Self::MissingCommit => write!(f, "a verification names the commit it read"),
            Self::InvalidRequestTarget { story, request } => {
                write!(
                    f,
                    "record {request} isn't an open requested read of {story}"
                )
            }
            Self::InvalidBlockerTarget(seq) => write!(f, "record {seq} isn't an open blocker"),
            Self::InvalidItemTarget(seq) => {
                write!(f, "record {seq} isn't an open item in the operator's inbox")
            }
            Self::AlreadyAnswered(seq) => {
                write!(f, "that answer was already given, at record {seq}")
            }
            Self::InvalidStandingTarget(seq) => {
                write!(f, "record {seq} isn't a hold, condition or grant in force")
            }
            Self::RallyAlreadyOpen(seq) => write!(
                f,
                "the rally opened at record {seq} is still open: close it first"
            ),
            Self::NoRallyOpen => write!(f, "no rally is open"),
            Self::InvalidRallyProjects => write!(
                f,
                "a rally names at least one project, each once and a story prefix such as RAL"
            ),
            Self::InvalidRallyTeams => write!(f, "a rally names each team once"),
            Self::InvalidRallySession => write!(
                f,
                "a session succeeds another session, and only when it's added"
            ),
            Self::InvalidShelf(seq, why) => write!(f, "can't shelve on record {seq}: {why}"),
            Self::RequestKeyReused { seq } => write!(
                f,
                "this request's idempotency key was already used for a different record, {seq}: \
                 a key is for retrying one write, so send a new write with a new key"
            ),
            Self::InvalidRequestKey => {
                write!(f, "an idempotency key is 16 to 64 letters, digits, - or _")
            }
            Self::InvalidSubmitDiff(why) => write!(f, "the submit's diff won't do: {why}"),
            Self::ReservedTeam => write!(
                f,
                "\"{OPERATOR}\" is kept for waiting on the operator, so no team can use it as its name"
            ),
            Self::NotOwnTeam { name, team } => write!(
                f,
                "{name} is recording for team {team}: a team records for itself, so give --team \
                 {name}; to record for {team} on purpose, add --on-behalf, which the record keeps"
            ),
            Self::NotOwnMerge { name, team, story } => write!(
                f,
                "{name} is recording the merge of {story}, which team {team} holds: a team records \
                 its own merges; to record it for {team} on purpose, add --on-behalf, which the \
                 record keeps"
            ),
            Self::AnswerSource(why) => write!(f, "{why}"),
            Self::InvalidEvidenceCheck(seq, why) => {
                write!(f, "can't record an evidence check of record {seq}: {why}")
            }
            Self::AlreadyInReview(story) => write!(
                f,
                "{story} is already in review; to correct its evidence, amend it with \
                 rally amend {story} --team <team> --evidence \"$(rally head)\""
            ),
            Self::Part { story, part, why } => write!(f, "{story} part {part}: {why}"),
            Self::PartsOpen {
                story,
                parts,
                missing,
            } => {
                let list = |parts: &[u32]| {
                    parts
                        .iter()
                        .map(u32::to_string)
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                let mut why = Vec::new();
                if !parts.is_empty() {
                    why.push(format!(
                        "parts in review or sent back ({}): read those first",
                        list(parts)
                    ));
                }
                if !missing.is_empty() {
                    why.push(format!(
                        "parts declared with --of and never submitted ({}): submit them, or \
                         the team amends the close with a lower --of",
                        list(missing)
                    ));
                }
                write!(f, "{story} can't be verified yet: {}", why.join("; "))
            }
            Self::NotInReview { story, from } => write!(
                f,
                "{story} is {from:?}, and only a submission still in review can be amended"
            ),
            Self::NothingAmended(story) => write!(
                f,
                "that's {story}'s evidence already, so there's nothing to amend"
            ),
            Self::ReadBeforeAmendment {
                story,
                amended_at,
                commit,
            } => write!(
                f,
                "{story}'s evidence was amended at record {amended_at} to commit {commit}: read \
                 that commit, then name it with --commit"
            ),
            Self::NotTheSubmitter { story, submitter } => write!(
                f,
                "{submitter} submitted {story}, so only {submitter} can amend its evidence"
            ),
            Self::NotTheMergedCommit { story, merged } => match merged {
                Some(merged) => write!(
                    f,
                    "{story}'s latest recorded merge is {merged}: read that commit and name it"
                ),
                None => write!(f, "{story} has no recorded merge to read"),
            },
            Self::AlreadyCovered(story) => write!(
                f,
                "{story}'s verification already covers that commit, so there's nothing to record"
            ),
            Self::NumberTaken { story, highest } => write!(
                f,
                "{story} isn't the next free number: its prefix already reaches {highest}"
            ),
            Self::ReaderIsAuthor(team) => {
                write!(
                    f,
                    "{team} holds this story, so it can't read it as another team"
                )
            }
            Self::InvalidAway(why) => write!(f, "invalid away record: {why}"),
            Self::BlockedOnItself(story) => write!(f, "{story} can't wait on itself"),
            Self::DesignationOutOfPlace { seq, after_seq } => write!(
                f,
                "a designation at record {seq} must name record {}, not {after_seq}; read the head again and sign again",
                seq - 1
            ),
            Self::InvalidDesignation(what) => write!(f, "a designation's {what}"),
            Self::InvalidAnnotationTarget {
                corrects,
                team,
                may,
            } => {
                write!(
                    f,
                    "record {corrects} isn't an earlier record that names {team}: one of its states, a \
                     blocker by or on it, a record of a story it held, or a read it wrote"
                )?;
                match may {
                    Some(may) => write!(f, ". {may} may annotate it"),
                    None => Ok(()),
                }
            }
            Self::AnnotationOfAnnotation(seq) => write!(
                f,
                "record {seq} is itself an annotation; annotate the record it annotates"
            ),
            Self::DesignationRefused(why) => write!(f, "the designation was refused: {why}"),
            Self::BackfillNotEarlier {
                entered_at_ms,
                at_ms,
            } => write!(
                f,
                "a backfilled entry's time, {entered_at_ms}, must be after the epoch and before the record's own, {at_ms}"
            ),
            Self::NotTheRequester { story, name } => write!(
                f,
                "{name} didn't request this read of {story}; only the requester or a verifier can withdraw it"
            ),
        }
    }
}

impl std::error::Error for LedgerError {}

/// The state rebuilt from a ledger's records.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Ledger {
    last_seq: u64,
    /// The time of the last record applied, or 0 for an empty ledger: the moment a past state
    /// stands at (RAL-28).
    last_at_ms: i64,
    stories: BTreeMap<String, Story>,
    teams: BTreeMap<String, Team>,
    /// Every blocker by its record number, open and closed (RAL-20).
    blockers: BTreeMap<u64, Blocker>,
    /// Every hold, condition and grant by its record number, in force and ended (RAL-64).
    standings: BTreeMap<u64, Standing>,
    /// Every designation record, in order, whether or not its signature holds (RAL-51).
    designations: Vec<Designation>,
    /// Teams' annotations, by the record each annotates (RAL-19).
    annotations: BTreeMap<u64, Vec<Annotation>>,
    /// The records that are annotations, so that none is annotated in turn.
    annotation_seqs: BTreeSet<u64>,
    /// Shelves, by record number and time, since the last answer from the operator or away
    /// record (RAL-56).
    unanswered_shelves: Vec<(u64, i64)>,
    /// Every time the operator was treated as away, oldest first (RAL-56).
    aways: Vec<Away>,
    /// Every rally, oldest first; only the last can be open (RAL-76).
    rallies: Vec<Rally>,
    /// Every operator item by its record number, open and closed (RAL-146).
    operator_items: BTreeMap<u64, OperatorItem>,
    /// Every batch by its start's record number, gating and ended (RAL-157).
    batches: BTreeMap<u64, Batch>,
    /// Records this build couldn't apply because the ledger is newer than it, oldest first
    /// (RAL-213). While there are any, reads are a best effort and every write is refused.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    newer: Vec<Newer>,
    /// Writes that carried an idempotency key in the last [`REQUEST_WINDOW_MS`] (RAL-224), by
    /// credential and key, so a retry of one is answered with its record, after a restart too.
    #[serde(skip)]
    requests: BTreeMap<(String, String), Requested>,
}

/// A submission's evidence commit against its merge base with the repository's default branch
/// (RAL-226): what the branch would change if merged, and which files mostly delete lines the
/// default branch added lately, which is how a branch quietly reverting another team's merge looks.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubmitDiff {
    /// The default branch it was read against, such as `main`.
    pub branch: String,
    /// The merge base, a full commit.
    pub base: String,
    pub added: u64,
    pub deleted: u64,
    /// The files changed, those flagged first, at most [`SUBMIT_DIFF_FILES`].
    pub files: Vec<FileDiff>,
    /// How many more files changed than are listed.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub more_files: u64,
}

/// One file of a [`SubmitDiff`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileDiff {
    pub path: String,
    /// Lines added and deleted; none for a binary file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub added: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deleted: Option<u64>,
    /// When the file's change is mostly deletions of lines the default branch added lately: the
    /// default branch's commits that added them, short. Empty otherwise.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reverts: Vec<String>,
}

impl SubmitDiff {
    /// The files flagged as reverting the default branch's recent work.
    pub fn flagged(&self) -> impl Iterator<Item = &FileDiff> {
        self.files.iter().filter(|f| !f.reverts.is_empty())
    }

    /// What's said of a submission that changes no file (RAL-365), and the name views give it:
    /// `already_on` for a commit the branch has, which is its own merge base, or `no_work` for an
    /// empty one and for the one a team's worktree was made at. Worked out from what's recorded, so
    /// it's no field of its own.
    pub fn nothing_new(&self, evidence: &str) -> Option<(&'static str, String)> {
        if !self.files.is_empty() || self.more_files > 0 {
            return None;
        }
        let commit = evidence.rsplit('@').next().unwrap_or_default().trim();
        let branch = &self.branch;
        Some(
            if branch != WORKTREE_START && commit.eq_ignore_ascii_case(&self.base) {
                let said = format!("this commit is already on {branch}: it adds nothing to it");
                ("already_on", said)
            } else {
                let said = format!("this commit changes no file against {branch}");
                ("no_work", said)
            },
        )
    }
}

/// What a [`SubmitDiff`] says it was read against when the commit is the one a team's worktree was
/// made at (RAL-365). No branch's name has a space in it.
pub const WORKTREE_START: &str = "its worktree's start";

/// At most this many files are listed in a [`SubmitDiff`] (RAL-226).
pub const SUBMIT_DIFF_FILES: usize = 100;

fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// Why a submit's diff isn't one Rally keeps, if it isn't (RAL-226): bounded, so a record stays
/// small, and its commits look like commits.
fn submit_diff_problem(diff: &SubmitDiff) -> Option<&'static str> {
    let hex = |c: &str, min: usize| {
        (min..=40).contains(&c.len()) && c.bytes().all(|b| b.is_ascii_hexdigit())
    };
    if diff.branch.is_empty() || diff.branch.len() > 255 {
        return Some("its branch is empty or too long");
    }
    if !hex(&diff.base, 40) {
        return Some("its base isn't a full commit");
    }
    if diff.files.len() > SUBMIT_DIFF_FILES {
        return Some("it lists more than 100 files");
    }
    for file in &diff.files {
        if file.path.is_empty() || file.path.len() > 1024 {
            return Some("a path is empty or too long");
        }
        if file.reverts.len() > 10 || !file.reverts.iter().all(|c| hex(c, 7)) {
            return Some("a file's reverted commits aren't up to 10 commits");
        }
    }
    None
}

/// How long an idempotency key is remembered (RAL-224): a retry after this is a new write.
pub const REQUEST_WINDOW_MS: i64 = 24 * 60 * 60 * 1000;

/// One keyed write (RAL-224): its record, its time, and what it wrote, to tell a retry from a
/// different write under the same key.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Requested {
    seq: u64,
    at_ms: i64,
    wrote: String,
}

/// What a keyed write wrote, to compare a retry with: its kind, declared name and body.
fn wrote(record: &Record) -> String {
    serde_json::json!([record.kind(), record.source().declared_name, record.body()]).to_string()
}

/// Whether `key` is an idempotency key's form (RAL-224): 16 to 64 letters, digits, `-` or `_`.
pub fn is_request_key(key: &str) -> bool {
    (16..=64).contains(&key.len())
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// A record a build skipped on replay because the ledger is newer than it (RAL-213): a change
/// kind or field it doesn't know, or, after one of those, a record refused because the state it
/// needed was in a skipped one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Newer {
    pub seq: u64,
    /// The record's `change`, as written.
    pub change: String,
    pub reason: String,
}

impl fmt::Display for Newer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "this build is older than the ledger: record {}, a `{}` change, has what it doesn't \
             know ({}). It serves reads as a best effort and refuses writes; deploy a build that \
             knows it",
            self.seq, self.change, self.reason
        )
    }
}

/// What a newer build's body had that this one doesn't know, without serde's list of what it
/// expected, which names every change kind.
fn unknown_part(error: &serde_json::Error) -> String {
    let message = error.to_string();
    match message.find(", expected") {
        Some(end) => message[..end].to_owned(),
        None => message,
    }
}

/// Whether a body that didn't decode was written by a newer build: a change kind, field or value
/// this build doesn't know, rather than a malformed record (RAL-213).
fn written_by_newer_build(error: &serde_json::Error) -> bool {
    let message = error.to_string();
    message.starts_with("unknown variant") || message.starts_with("unknown field")
}

/// `text` with its first letter in capitals, for the start of a sentence.
fn capitalise(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// A team's annotation of an earlier record (RAL-19). Declared, like the team's name.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Annotation {
    pub seq: u64,
    pub kind: Kind,
    pub source: Source,
    pub at_ms: i64,
    pub team: String,
    pub note: String,
}

/// The fixed text the operator signs to designate a watchman, or with none to end a designation.
/// It names the record just before it by number and chain hash, so a signature can't be used
/// anywhere else in this ledger or in another.
/// With a credential, the statement is v2 and binds the designation to it (RAL-53); without one
/// it's v1, as every designation before RAL-53 was signed.
pub fn designation_statement(
    watchman: Option<&str>,
    credential: Option<&str>,
    after_seq: u64,
    after_hash: &str,
) -> String {
    let watchman = watchman.unwrap_or("none");
    match credential {
        Some(credential) => format!(
            "rally-designation v2\nwatchman: {watchman}\ncredential: {credential}\n\
             after: {after_seq}:{after_hash}\n"
        ),
        None => {
            format!("rally-designation v1\nwatchman: {watchman}\nafter: {after_seq}:{after_hash}\n")
        }
    }
}

/// The fixed text the operator signs for a v3 designation (RAL-63): one watchman added to the set
/// in force, bound to its credential and given a scope, or one ended. Like v1 and v2 it names the
/// record just before it, and its first line keeps a v3 signature from verifying as v1 or v2.
pub fn designation_statement_v3(
    action: DesignateAction,
    watchman: &str,
    credential: Option<&str>,
    scope: Option<&str>,
    after_seq: u64,
    after_hash: &str,
) -> String {
    let mut text = format!(
        "rally-designation v3\naction: {}\nwatchman: {watchman}\n",
        action.as_str()
    );
    if let Some(credential) = credential {
        text.push_str(&format!("credential: {credential}\n"));
    }
    if let Some(scope) = scope {
        text.push_str(&format!("scope: {scope}\n"));
    }
    text.push_str(&format!("after: {after_seq}:{after_hash}\n"));
    text
}

/// What a designation says, whichever version it is: the parts its statement is made from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Terms<'a> {
    pub watchman: Option<&'a str>,
    pub credential: Option<&'a str>,
    pub action: Option<DesignateAction>,
    pub scope: Option<&'a str>,
}

impl Terms<'_> {
    /// The statement the operator signs for these terms, after record `after_seq`.
    pub fn statement(&self, after_seq: u64, after_hash: &str) -> String {
        match (self.action, self.watchman) {
            (Some(action), Some(watchman)) => designation_statement_v3(
                action,
                watchman,
                self.credential,
                self.scope,
                after_seq,
                after_hash,
            ),
            _ => designation_statement(self.watchman, self.credential, after_seq, after_hash),
        }
    }
}

/// One designation record as the ledger holds it. Whether it's in force is for
/// `designation::report` to say.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Designation {
    pub seq: u64,
    pub source: Source,
    pub at_ms: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub watchman: Option<String>,
    /// The credential the designation is bound to, under v2 (RAL-53).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub credential: Option<String>,
    /// Under v3, an add or an end of one watchman (RAL-63).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action: Option<DesignateAction>,
    /// Under a v3 add, the watchman's scope (RAL-63).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    pub after_seq: u64,
    pub after_hash: String,
    pub key_fingerprint: String,
    pub signature: String,
}

impl Designation {
    pub fn statement(&self) -> String {
        self.terms().statement(self.after_seq, &self.after_hash)
    }

    pub fn terms(&self) -> Terms<'_> {
        Terms {
            watchman: self.watchman.as_deref(),
            credential: self.credential.as_deref(),
            action: self.action,
            scope: self.scope.as_deref(),
        }
    }
}

impl Ledger {
    /// Rebuilds the state from records in order, numbering them from 1.
    pub fn replay<'a>(records: impl IntoIterator<Item = &'a Record>) -> Result<Self, LedgerError> {
        let mut ledger = Self::default();
        for (index, record) in records.into_iter().enumerate() {
            ledger.apply(index as u64 + 1, record)?;
        }
        Ok(ledger)
    }

    /// The last record applied, or 0 for an empty ledger.
    pub fn last_seq(&self) -> u64 {
        self.last_seq
    }

    /// The time of the last record applied, or 0 for an empty ledger (RAL-28).
    pub fn last_at_ms(&self) -> i64 {
        self.last_at_ms
    }

    pub fn story(&self, id: &str) -> Option<&Story> {
        self.stories.get(id)
    }

    pub fn stories(&self) -> &BTreeMap<String, Story> {
        &self.stories
    }

    /// Every designation record, in order (RAL-51).
    pub fn designations(&self) -> &[Designation] {
        &self.designations
    }

    /// Teams' annotations, by the record each annotates (RAL-19).
    pub fn annotations(&self) -> &BTreeMap<u64, Vec<Annotation>> {
        &self.annotations
    }

    /// An answer from the operator, at record `seq`, restarts the run of unanswered shelves and
    /// ends an away hour early, by the service's time on it (RAL-56).
    fn operator_answered(&mut self, seq: u64, at_ms: i64) {
        self.unanswered_shelves.clear();
        if let Some(away) = self.aways.last_mut()
            && away.active_at(at_ms)
        {
            away.ended_early_by = Some(seq);
            away.ended_early_at_ms = Some(at_ms);
        }
    }

    /// The shelves since the last answer from the operator or away hour, across the whole rally,
    /// as of `at_ms`: once an away hour has run out, the run starts again (RAL-56).
    pub fn unanswered_shelves(&self, at_ms: i64) -> Vec<u64> {
        let since = self
            .aways
            .last()
            .and_then(|away| away.ended_by(at_ms))
            .unwrap_or(i64::MIN);
        self.unanswered_shelves
            .iter()
            .filter(|(_, shelved_at)| *shelved_at >= since)
            .map(|(seq, _)| *seq)
            .collect()
    }

    /// The highest number any story with `prefix` has in the ledger, or 0 (RAL-55).
    pub fn highest_number(&self, prefix: &str) -> u64 {
        let lead = format!("{prefix}-");
        self.stories
            .range(lead.clone()..)
            .take_while(|(id, _)| id.starts_with(&lead))
            .filter_map(|(id, _)| id[lead.len()..].parse::<u64>().ok())
            .max()
            .unwrap_or(0)
    }

    /// The latest time the operator was treated as away, if ever (RAL-56).
    pub fn operator_away(&self) -> Option<&Away> {
        self.aways.last()
    }

    /// Whether an open question to the operator is shelved as of `at_ms`: its last shelf came
    /// after its window last started. A shelf from before an away hour ended, by running out or by
    /// an answer, has been revisited, so the question is asked again (RAL-56).
    pub fn is_shelved(&self, blocker: &Blocker, at_ms: i64) -> bool {
        let start = self.question_start(blocker, at_ms);
        blocker
            .shelves
            .last()
            .is_some_and(|shelf| shelf.at_ms >= start)
    }

    /// When a question's window starts: when it was asked, or when an away hour that held it
    /// ended, whichever is later, as of `at_ms`.
    pub fn question_start(&self, blocker: &Blocker, at_ms: i64) -> i64 {
        self.aways
            .iter()
            .filter_map(|away| away.ended_by(at_ms))
            .filter(|ended| *ended > blocker.at_ms)
            .max()
            .unwrap_or(blocker.at_ms)
            .max(blocker.at_ms)
    }

    /// Whether earlier record `seq` names `team`: one of its declared states, a blocker it raised
    /// or that waits on it, or a record of a story it ever claimed.
    /// RAL-67: add commits the verifier also read to the verification at `corrects`, which must
    /// be the one in force on its story, from that verification's own credential and name.
    fn add_also_read(
        &mut self,
        corrects: u64,
        record: &Record,
        commits: &[String],
    ) -> Result<(), LedgerError> {
        let refuse = |why: &str| LedgerError::InvalidChange(format!("also-read: {why}"));
        if !commits.iter().all(|commit| is_commit(commit)) {
            return Err(refuse("each commit must be a full hash"));
        }
        let story = self
            .stories
            .values_mut()
            .find(|story| story.history.iter().any(|entry| entry.seq == corrects))
            .ok_or_else(|| refuse("the record annotated isn't a story's"))?;
        let same_verifier = |verify: &HistoryEntry| {
            verify.source.credential == record.source().credential
                && match (&verify.source.declared_name, &record.source().declared_name) {
                    (Some(a), Some(b)) => same_name(a, b),
                    _ => false,
                }
        };
        // A part's verification (RAL-123): its verifier can add commits while the part is Verified,
        // whatever the whole story's state, as a multi-part story stays claimed until it's closed.
        if let Some(entry) = story.history.iter().find(|entry| entry.seq == corrects)
            && let Change::Verify { part: Some(k), .. } = entry.change
        {
            let current = story.history.iter().rev().find(|entry| {
                matches!(entry.change,
                    Change::Verify { part: Some(p), .. } | Change::SendBack { part: Some(p), .. }
                        if p == k)
            });
            if current.map(|entry| entry.seq) != Some(corrects) {
                return Err(refuse(&format!(
                    "only part {k}'s verification in force can have commits added"
                )));
            }
            if !same_verifier(entry) {
                return Err(refuse(
                    "only the verifier, with the verification's own credential",
                ));
            }
            let part = story
                .parts
                .get_mut(&k)
                .filter(|part| part.state == State::Verified)
                .ok_or_else(|| refuse(&format!("part {k} isn't Verified")))?;
            for commit in commits {
                let commit = commit.to_ascii_lowercase();
                if !part.also_read.contains(&commit) {
                    part.also_read.push(commit);
                }
            }
            return Ok(());
        }
        if story.state != State::Verified {
            return Err(refuse("the story isn't Verified"));
        }
        // The verification in force is the story's last record that made it Verified.
        let current = story.history.iter().rev().find(|entry| {
            matches!(
                entry.change,
                Change::Verify { part: None, .. }
                    | Change::Correct {
                        state: Some(State::Verified),
                        ..
                    }
            )
        });
        let Some(verify) = current.filter(|entry| entry.seq == corrects) else {
            return Err(refuse(
                "only the verification in force can have commits added",
            ));
        };
        if !same_verifier(verify) {
            return Err(refuse(
                "only the verifier, with the verification's own credential",
            ));
        }
        for commit in commits {
            let commit = commit.to_ascii_lowercase();
            if !story.also_read.contains(&commit) {
                story.also_read.push(commit);
            }
        }
        story.answer_covered_requests();
        Ok(())
    }

    /// The verify or send-back recorded at `seq`, if that's what it is (RAL-123).
    fn read_at(&self, seq: u64) -> Option<&HistoryEntry> {
        self.stories.values().find_map(|story| {
            let at = story
                .history
                .binary_search_by_key(&seq, |entry| entry.seq)
                .ok()?;
            let entry = &story.history[at];
            matches!(
                entry.change,
                Change::Verify { .. } | Change::SendBack { .. }
            )
            .then_some(entry)
        })
    }

    /// Whether `team` wrote the read at `seq` (RAL-123): it's the reading team the read declared,
    /// or the annotation comes from the read's own writer, by the same credential and declared name.
    /// So a verifier can correct its own note, beside it, as a holder can (RAL-19).
    fn wrote_read(&self, seq: u64, team: &str, by: &Source) -> bool {
        let Some(read) = self.read_at(seq) else {
            return false;
        };
        let (Change::Verify { team: reader, .. } | Change::SendBack { team: reader, .. }) =
            &read.change
        else {
            return false;
        };
        if reader
            .as_deref()
            .is_some_and(|reader| same_name(reader, team))
        {
            return true;
        }
        read.source.credential == by.credential
            && read
                .source
                .declared_name
                .as_deref()
                .zip(by.declared_name.as_deref())
                .is_some_and(|(wrote, annotating)| same_name(wrote, annotating))
    }

    /// Who may annotate the record at `seq`, in words, for a refusal (RAL-123): the teams it names,
    /// and for a read, its reading team and its writer. `None` when nobody is named.
    fn who_may_annotate(&self, seq: u64) -> Option<String> {
        let mut teams: BTreeSet<String> = BTreeSet::new();
        let candidates = self
            .teams
            .keys()
            .cloned()
            .chain(
                self.blockers
                    .values()
                    .flat_map(|b| std::iter::once(b.team.clone()).chain(b.on_team.clone())),
            )
            .chain(self.standings.values().map(|s| s.team.clone()))
            .chain(self.stories.values().filter_map(|s| s.team.clone()))
            .chain(self.stories.values().flat_map(|s| {
                s.history.iter().filter_map(|entry| match &entry.change {
                    Change::Claim { team, .. } => Some(team.clone()),
                    _ => None,
                })
            }));
        for name in candidates {
            if self.names_team(seq, &name) {
                teams.insert(name);
            }
        }
        let mut who: Vec<String> = teams.into_iter().map(|t| format!("team {t}")).collect();
        if let Some(read) = self.read_at(seq) {
            if let Change::Verify {
                team: Some(reader), ..
            }
            | Change::SendBack {
                team: Some(reader), ..
            } = &read.change
            {
                let reader = format!("team {reader}");
                if !who.contains(&reader) {
                    who.push(reader);
                }
            }
            match &read.source.declared_name {
                Some(name) => who.push(format!(
                    "its writer, {name} on the {} credential, as any team",
                    read.source.credential
                )),
                None => who.push(format!(
                    "its writer, on the {} credential, as any team",
                    read.source.credential
                )),
            }
        }
        match who.len() {
            0 => None,
            1 => Some(capitalise(&who[0])),
            _ => {
                let last = who.pop().expect("checked");
                Some(capitalise(&format!("{} or {last}", who.join(", "))))
            }
        }
    }

    fn names_team(&self, seq: u64, team: &str) -> bool {
        if self
            .teams
            .get(&name_key(team))
            .is_some_and(|t| t.history.iter().any(|entry| entry.seq == seq))
        {
            return true;
        }
        if self.blockers.get(&seq).is_some_and(|b| {
            same_name(&b.team, team) || b.on_team.as_deref().is_some_and(|t| same_name(t, team))
        }) {
            return true;
        }
        if self
            .standings
            .get(&seq)
            .is_some_and(|standing| same_name(&standing.team, team))
        {
            return true;
        }
        self.stories
            .values()
            .any(|story| story.held_by(team).contains(&seq))
    }

    /// Teams by name, in lower case without surrounding space, so `Rally` and `rally` are one team.
    pub fn teams(&self) -> &BTreeMap<String, Team> {
        &self.teams
    }

    /// Every blocker by its record number, open and closed (RAL-20).
    pub fn blockers(&self) -> &BTreeMap<u64, Blocker> {
        &self.blockers
    }

    /// Every hold, condition and grant by its record number, in force and ended (RAL-64).
    pub fn standings(&self) -> &BTreeMap<u64, Standing> {
        &self.standings
    }

    /// Every operator item by its record number, open and closed (RAL-146).
    /// Every batch by its start's record number, gating and ended (RAL-157).
    pub fn batches(&self) -> &BTreeMap<u64, Batch> {
        &self.batches
    }

    pub fn operator_items(&self) -> &BTreeMap<u64, OperatorItem> {
        &self.operator_items
    }

    /// Every rally, oldest first (RAL-76).
    pub fn rallies(&self) -> &[Rally] {
        &self.rallies
    }

    /// The ready stories on the open rally's board, by RAL-299's rule as `web::open_board` has it:
    /// recorded on since it opened, or first recorded after their project's previous rally closed.
    fn planned_not_started(&self) -> Vec<String> {
        let Some(open) = self.open_rally() else {
            return Vec::new();
        };
        let previous_close = |prefix: &str| {
            let past = self.rallies.iter();
            past.filter(|rally| rally.projects.iter().any(|project| project == prefix))
                .filter_map(|rally| Some(rally.closed.as_ref()?.seq))
                .max()
                .unwrap_or(0)
        };
        let mut planned: Vec<String> = self
            .stories
            .iter()
            .filter(|(id, story)| {
                let prefix = id.split_once('-').map_or("", |(prefix, _)| prefix);
                story.state == State::Ready
                    && open.projects.iter().any(|project| project == prefix)
                    && (story.history.last().is_some_and(|last| last.seq > open.seq)
                        || story
                            .history
                            .first()
                            .is_some_and(|first| first.seq > previous_close(prefix)))
            })
            .map(|(id, _)| id.clone())
            .collect();
        // As they were numbered: 2 before 10.
        planned.sort_by_cached_key(|id| {
            let (prefix, number) = id.split_once('-').unwrap_or((id, ""));
            (prefix.to_owned(), number.parse().unwrap_or(u64::MAX))
        });
        planned
    }

    /// The rally that's open, if one is (RAL-76).
    pub fn open_rally(&self) -> Option<&Rally> {
        self.rallies.last().filter(|rally| rally.closed.is_none())
    }

    /// A team records its own claims, releases, submits, shelves and state, and the merges of the
    /// stories it holds (RAL-262), unless the record says it's on the team's behalf, or its name is
    /// a confirmed restart of the team's session in the open rally (RAL-215). Declared names aren't proven, so this catches mistakes. The service
    /// applies it to the writes it takes; like `--rally-openers`, it doesn't hold `--db` writes on
    /// the host, nor replay.
    pub fn check_own_team(&self, record: &Record) -> Result<(), LedgerError> {
        let Ok(parsed) = serde_json::from_value::<Change>(record.body().clone()) else {
            return Ok(());
        };
        // A backfilled entry is checked as the entry, by whoever entered it.
        let (change, actor) = match &parsed {
            Change::Backfill {
                entry, entered_by, ..
            } => (entry.as_ref(), Some(entered_by.as_str())),
            change => (change, record.source().declared_name.as_deref()),
        };
        // A merge is the holding team's (RAL-262). A story nobody holds, or one the ledger hasn't
        // got, can be merged by anyone, as before.
        if let (
            Change::Merge {
                story,
                on_behalf: false,
                ..
            },
            Some(name),
        ) = (change, actor)
            && let Some(team) = self.story(story).and_then(|s| s.team.as_deref())
            && !same_name(name, team)
            && !self.succeeds(name, team)
        {
            return Err(LedgerError::NotOwnMerge {
                name: name.to_owned(),
                team: team.to_owned(),
                story: story.clone(),
            });
        }
        match (recorded_for(change), actor) {
            (Some((team, false)), Some(name))
                if !same_name(name, team) && !self.succeeds(name, team) =>
            {
                Err(LedgerError::NotOwnTeam {
                    name: name.to_owned(),
                    team: team.to_owned(),
                })
            }
            _ => Ok(()),
        }
    }

    /// Whether the open rally confirms `name` as a restart of `team`'s session, directly or through
    /// a chain of restarts (RAL-110), so it records as that team (RAL-215).
    fn succeeds(&self, name: &str, team: &str) -> bool {
        let Some(rally) = self.open_rally() else {
            return false;
        };
        let (mut at, team) = (name_key(name), name_key(team));
        // Each step is a session added with `succeeds`; the chain can't be longer than the list.
        for _ in 0..rally.sessions.len() {
            let Some(before) = rally
                .sessions
                .iter()
                .rev()
                .find(|entry| !entry.remove && entry.session == at)
                .and_then(|entry| entry.succeeds.clone())
            else {
                return false;
            };
            if before == team {
                return true;
            }
            at = before;
        }
        false
    }

    /// Says whether a new record may be appended next, without changing anything: whether
    /// [`apply`](Self::apply) would accept it, and whether it meets the rules added since records
    /// were first written. Those apply to new records only, so a ledger written before them still
    /// replays (RAL-41). It copies only the one story the record is about, so it costs that
    /// story's size, not the ledger's.
    pub fn check(&self, seq: u64, record: &Record) -> Result<(), LedgerError> {
        // RAL-213: nothing is written on top of records this build couldn't apply.
        if let Some(first) = self.newer.first() {
            return Err(LedgerError::OlderThanLedger(first.clone()));
        }
        self.check_new_rules(record)?;
        // An annotation's target can be anywhere, so it's checked against everything. They're rare.
        if matches!(
            serde_json::from_value::<Change>(record.body().clone()),
            Ok(Change::Annotate { .. })
        ) {
            return self.clone().apply(seq, record);
        }
        // The away hours and the run of unanswered shelves are small, and a shelve, an answer
        // or an away record depends on them (RAL-56).
        let mut trial = Self {
            last_seq: self.last_seq,
            unanswered_shelves: self.unanswered_shelves.clone(),
            aways: self.aways.clone(),
            // Opening or closing a rally depends only on the last one (RAL-76).
            rallies: self.rallies.last().cloned().into_iter().collect(),
            ..Self::default()
        };
        // A team's state never depends on what came before, and a change that doesn't parse is
        // refused the same way with or without its story.
        if let Ok(change) = serde_json::from_value::<Change>(record.body().clone()) {
            let change = match change {
                Change::Backfill { entry, .. } => *entry,
                change => change,
            };
            if let Change::Unblock { blocker, .. } | Change::Shelve { blocker, .. } = change {
                // Closing a blocker depends only on that blocker.
                if let Some(open) = self.blockers.get(&blocker) {
                    trial.blockers.insert(blocker, open.clone());
                }
            } else if let Change::CloseItem { item, .. } = change {
                // Closing an operator item depends only on that item.
                if let Some(open) = self.operator_items.get(&item) {
                    trial.operator_items.insert(item, open.clone());
                }
            } else if let Change::Answer { item, .. } = change {
                // An answer depends only on what it answers: an item, or a question.
                if let Some(open) = self.operator_items.get(&item) {
                    trial.operator_items.insert(item, open.clone());
                }
                if let Some(open) = self.blockers.get(&item) {
                    trial.blockers.insert(item, open.clone());
                }
            } else if let Change::BatchStart { cars, on_batch, .. } = &change {
                // A start depends on its cars' stories existing and on the batch it's built on.
                for car in cars {
                    if let Some(story) = self.stories.get(&car.story) {
                        trial.stories.insert(car.story.clone(), story.clone());
                    }
                }
                if let Some(on) = on_batch.and_then(|on| self.batches.get(&on)) {
                    trial.batches.insert(on.seq, on.clone());
                }
            } else if let Change::BatchEnd { batch, .. } = change {
                // An end depends only on its batch.
                if let Some(open) = self.batches.get(&batch) {
                    trial.batches.insert(batch, open.clone());
                }
            } else if let Change::EndStanding { standing, .. } = change {
                // Ending a standing record depends only on that record.
                if let Some(open) = self.standings.get(&standing) {
                    trial.standings.insert(standing, open.clone());
                }
            } else if !matches!(
                change,
                Change::TeamState { .. }
                    | Change::Block { .. }
                    | Change::Standing { .. }
                    | Change::OperatorItem { .. }
            ) && let Some(story) = self.stories.get(change.story())
            {
                trial
                    .stories
                    .insert(change.story().to_owned(), story.clone());
            }
        }
        trial.apply(seq, record)
    }

    /// Rules for new records that replay doesn't apply (RAL-42). A record they'd refuse isn't
    /// invalid in a ledger that already holds it.
    fn check_new_rules(&self, record: &Record) -> Result<(), LedgerError> {
        // Before anything else: a refused record must not reach the ledger, whatever else is wrong
        // with it, and the ledger can't forget one it took (RAL-17).
        check_secrets(record)?;
        // A body that isn't a change is refused by `apply`, with its own reason.
        let Ok(parsed) = serde_json::from_value::<Change>(record.body().clone()) else {
            return Ok(());
        };
        // A backfilled entry is checked as the entry, by whoever entered it.
        let (change, actor) = match &parsed {
            Change::Backfill {
                entry, entered_by, ..
            } => (entry.as_ref(), Some(entered_by.as_str())),
            change => (change, record.source().declared_name.as_deref()),
        };
        check_text(record, &parsed, change)?;
        // RAL-224: a key is well formed, and a retry never becomes a second record. The service
        // answers a repeat before this, so reaching it means a different write under the key.
        if let Some(key) = &record.source().request {
            if !is_request_key(key) {
                return Err(LedgerError::InvalidRequestKey);
            }
            if let Some(repeat) = self.repeat_of(record) {
                return Err(repeat
                    .err()
                    .unwrap_or(LedgerError::RequestKeyReused { seq: 0 }));
            }
        }
        if let Change::Submit {
            diff: Some(diff), ..
        } = change
            && let Some(why) = submit_diff_problem(diff)
        {
            return Err(LedgerError::InvalidSubmitDiff(why));
        }
        if let Change::NewStory { story, .. } = change
            && let Some((prefix, number)) = story.split_once('-')
            && let Ok(number) = number.parse::<u64>()
        {
            let highest = self.highest_number(prefix);
            if number <= highest {
                return Err(LedgerError::NumberTaken {
                    story: story.clone(),
                    highest,
                });
            }
        }
        if own_team(change).is_some_and(|team| same_name(team, OPERATOR)) {
            return Err(LedgerError::ReservedTeam);
        }
        // A story serves a leg the open rally has (RAL-212).
        if let Change::StoryLeg { leg, .. } = change
            && !leg.is_empty()
        {
            let open = self.open_rally().ok_or(LedgerError::NoRallyOpen)?;
            if !open.legs.iter().any(|l| &l.leg == leg) {
                let have: Vec<&str> = open.legs.iter().map(|l| l.leg.as_str()).collect();
                return Err(LedgerError::InvalidChange(format!(
                    "the open rally has no leg {leg}; its legs are: {}",
                    if have.is_empty() {
                        "none yet".to_owned()
                    } else {
                        have.join(", ")
                    }
                )));
            }
        }
        // A team doesn't read its own story (RAL-57).
        if let Change::Verify {
            team: Some(reader), ..
        }
        | Change::SendBack {
            team: Some(reader), ..
        } = change
            && reader.trim().is_empty()
        {
            return Err(LedgerError::EmptyField("team"));
        }
        if let Change::Verify {
            team: Some(reader), ..
        }
        | Change::SendBack {
            team: Some(reader), ..
        } = change
            && let Some(story) = self.stories.get(change.story())
            && story
                .team
                .as_deref()
                .is_some_and(|author| same_name(author, reader))
        {
            return Err(LedgerError::ReaderIsAuthor(reader.clone()));
        }
        if let Change::Unblock {
            blocker, answer, ..
        } = change
            && let Some(open) = self.blockers.get(blocker)
        {
            let on_operator = open
                .on_team
                .as_deref()
                .is_some_and(|on| same_name(on, OPERATOR));
            match (on_operator, answer) {
                (true, None) => {
                    return Err(LedgerError::AnswerSource(
                        "closing a question to the operator says where the answer came from: \
                         direct from the operator, or relayed and by whom",
                    ));
                }
                (false, Some(_)) => {
                    return Err(LedgerError::AnswerSource(
                        "only closing a question to the operator says where an answer came from",
                    ));
                }
                (true, Some(Answer::Relayed { by })) => {
                    if by.trim().is_empty() {
                        return Err(LedgerError::EmptyField("relayed by"));
                    }
                    if !crate::record::is_clear_name(by) {
                        return Err(LedgerError::InvisibleCharacter("relayed by"));
                    }
                }
                _ => {}
            }
        }
        if let Change::Standing {
            given: Some(Answer::Relayed { by }),
            ..
        } = change
            && !crate::record::is_clear_name(by)
        {
            return Err(LedgerError::InvisibleCharacter("relayed by"));
        }
        // So that `RAL-1` and `RAL-01` can't be two stories.
        let id = change.story();
        if !id.is_empty() && has_leading_zero(id) {
            return Err(LedgerError::InvalidStoryId(id.to_owned()));
        }
        if let Change::Block {
            on_story: Some(on), ..
        } = change
            && has_leading_zero(on)
        {
            return Err(LedgerError::InvalidStoryId(on.clone()));
        }
        // A verification names the commit it read (RAL-31). Heads move while work waits, so
        // Verified without a commit says nothing about what was read.
        if matches!(
            change,
            Change::Verify { commit: None, .. }
                | Change::Correct {
                    state: Some(State::Verified),
                    commit: None,
                    ..
                }
        ) {
            return Err(LedgerError::MissingCommit);
        }
        // A verified note, even one that changes no state, reads as a check by someone else, so
        // its author mustn't be one of the story's.
        if let Change::Correct { state: None, .. } = change
            && record.kind() == Kind::Verified
            && let Some(story) = self.stories.get(id)
        {
            require_verifier(story, id, record.kind(), actor)?;
        }
        Ok(())
    }

    /// Rebuilds the state from stored records, keeping going past what this build doesn't know
    /// (RAL-213). A record whose change kind or field is newer than this build is skipped and noted;
    /// after one, a record refused under this build's rules is too, since what it needed may be in
    /// a skipped one. A refusal before any newer record is an error, as in [`Self::replay`], and so
    /// is a record out of order. While anything is noted, [`Self::check`] refuses every write.
    pub fn replay_stored<'a>(
        records: impl IntoIterator<Item = &'a Record>,
    ) -> Result<Self, LedgerError> {
        let mut ledger = Self::default();
        for (index, record) in records.into_iter().enumerate() {
            ledger.apply_stored(index as u64 + 1, record)?;
        }
        Ok(ledger)
    }

    /// Applies one stored record as [`Self::replay_stored`] does.
    pub fn apply_stored(&mut self, seq: u64, record: &Record) -> Result<(), LedgerError> {
        if seq != self.last_seq + 1 {
            return self.apply(seq, record);
        }
        let newer = match self.apply(seq, record) {
            Ok(()) => None,
            Err(LedgerError::UnknownToBuild { change, reason }) => Some(Newer {
                seq,
                change,
                reason,
            }),
            Err(error) if !self.newer.is_empty() => Some(Newer {
                seq,
                change: record
                    .body()
                    .get("change")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("?")
                    .to_owned(),
                reason: format!("refused after a newer record: {error}"),
            }),
            Err(error) => return Err(error),
        };
        if let Some(newer) = newer {
            self.newer.push(newer);
            self.last_seq = seq;
            self.last_at_ms = record.at_ms();
        }
        Ok(())
    }

    /// The records skipped because the ledger is newer than this build, oldest first (RAL-213).
    pub fn newer(&self) -> &[Newer] {
        &self.newer
    }

    /// Applies one record, or refuses it and leaves the state unchanged.
    pub fn apply(&mut self, seq: u64, record: &Record) -> Result<(), LedgerError> {
        self.apply_record(seq, record)?;
        self.last_at_ms = record.at_ms();
        self.note_rally_member(seq, record);
        self.note_request(seq, record);
        Ok(())
    }

    /// RAL-224: remember a keyed write for [`REQUEST_WINDOW_MS`], and forget those older than that.
    fn note_request(&mut self, seq: u64, record: &Record) {
        let now = record.at_ms();
        self.requests
            .retain(|_, seen| seen.at_ms > now - REQUEST_WINDOW_MS);
        if let Some(key) = &record.source().request {
            self.requests.insert(
                (record.source().credential.clone(), key.clone()),
                Requested {
                    seq,
                    at_ms: now,
                    wrote: wrote(record),
                },
            );
        }
    }

    /// RAL-224: whether `record` repeats a keyed write the ledger holds from the last
    /// [`REQUEST_WINDOW_MS`]: `Ok` with that write's record number when it wrote the same, an
    /// error when the key was used for something else. `None` for a new key, or no key.
    pub fn repeat_of(&self, record: &Record) -> Option<Result<u64, LedgerError>> {
        let key = record.source().request.as_ref()?;
        let seen = self
            .requests
            .get(&(record.source().credential.clone(), key.clone()))
            .filter(|seen| seen.at_ms > record.at_ms() - REQUEST_WINDOW_MS)?;
        Some(if seen.wrote == wrote(record) {
            Ok(seen.seq)
        } else {
            Err(LedgerError::RequestKeyReused { seq: seen.seq })
        })
    }

    /// RAL-108: while a rally is open, note the declared name of each record that names a team,
    /// under that team. Only records after the rally opened, and only ones that applied.
    fn note_rally_member(&mut self, seq: u64, record: &Record) {
        let Some(rally) = self
            .rallies
            .last_mut()
            .filter(|rally| rally.closed.is_none() && seq > rally.seq)
        else {
            return;
        };
        let (Some(team), Some(name)) = (
            record.body()["team"].as_str(),
            record.source().declared_name.as_deref(),
        ) else {
            return;
        };
        let (team, name) = (name_key(team), name_key(name));
        if !team.is_empty() && !name.is_empty() {
            let span = rally
                .recorded_as
                .entry(team)
                .or_default()
                .entry(name)
                .or_insert_with(|| RecordedSpan {
                    first: seq,
                    last: seq,
                    credentials: BTreeSet::new(),
                });
            span.last = seq;
            span.credentials.insert(record.source().credential.clone());
        }
    }

    fn apply_record(&mut self, seq: u64, record: &Record) -> Result<(), LedgerError> {
        let expected = self.last_seq + 1;
        if seq != expected {
            return Err(LedgerError::OutOfOrder {
                expected,
                found: seq,
            });
        }
        // A field a newer build added to the record or its source (RAL-224, extending RAL-213):
        // noted as newer by `apply_stored`, never applied as if this build understood it.
        if let Some(field) = record.unknown_field() {
            return Err(LedgerError::UnknownToBuild {
                change: record
                    .body()
                    .get("change")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("?")
                    .to_owned(),
                reason: format!("the record has a field this build doesn't know: {field}"),
            });
        }
        let change: Change = serde_json::from_value(record.body().clone()).map_err(|error| {
            // RAL-213: named as newer than this build, not as malformed.
            if written_by_newer_build(&error) {
                LedgerError::UnknownToBuild {
                    change: record
                        .body()
                        .get("change")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("?")
                        .to_owned(),
                    reason: unknown_part(&error),
                }
            } else {
                LedgerError::InvalidChange(error.to_string())
            }
        })?;
        check_fields(&change)?;
        // A backfilled entry is applied as the entry, acting as whoever entered it, and keeps the
        // record's own source and time, which are the backfill's (RAL-30).
        let (change, backfill) = match change {
            Change::Backfill {
                entered_at_ms,
                entered_by,
                entry,
            } => {
                if entered_at_ms <= 0 || entered_at_ms >= record.at_ms() {
                    return Err(LedgerError::BackfillNotEarlier {
                        entered_at_ms,
                        at_ms: record.at_ms(),
                    });
                }
                let backfill = Backfill {
                    entered_at_ms,
                    entered_by,
                };
                (*entry, Some(backfill))
            }
            change => (change, None),
        };
        let actor = backfill
            .as_ref()
            .map(|backfill| backfill.entered_by.as_str())
            .or(record.source().declared_name.as_deref());
        match change {
            Change::Annotate {
                corrects,
                team,
                note,
                also_read,
            } => {
                require_kind(record, Kind::Declared)?;
                if backfill.is_some() {
                    return Err(LedgerError::InvalidChange(
                        "an annotation can't be backfilled".into(),
                    ));
                }
                if self.annotation_seqs.contains(&corrects) {
                    return Err(LedgerError::AnnotationOfAnnotation(corrects));
                }
                if also_read.is_empty() {
                    if corrects >= seq
                        || !(self.names_team(corrects, &team)
                            || self.wrote_read(corrects, &team, record.source()))
                    {
                        let may = (corrects < seq)
                            .then(|| self.who_may_annotate(corrects))
                            .flatten();
                        return Err(LedgerError::InvalidAnnotationTarget {
                            corrects,
                            team,
                            may,
                        });
                    }
                } else {
                    self.add_also_read(corrects, record, &also_read)?;
                }
                self.annotations
                    .entry(corrects)
                    .or_default()
                    .push(Annotation {
                        seq,
                        kind: record.kind(),
                        source: record.source().clone(),
                        at_ms: record.at_ms(),
                        team,
                        note,
                    });
                self.annotation_seqs.insert(seq);
                self.last_seq = seq;
                return Ok(());
            }
            Change::Designate {
                watchman,
                credential,
                action,
                scope,
                after_seq,
                after_hash,
                key_fingerprint,
                signature,
            } => {
                require_kind(record, Kind::Declared)?;
                if backfill.is_some() {
                    return Err(LedgerError::InvalidChange(
                        "a designation can't be backfilled".into(),
                    ));
                }
                if after_seq + 1 != seq {
                    return Err(LedgerError::DesignationOutOfPlace { seq, after_seq });
                }
                self.designations.push(Designation {
                    seq,
                    source: record.source().clone(),
                    at_ms: record.at_ms(),
                    watchman,
                    credential,
                    action,
                    scope,
                    after_seq,
                    after_hash,
                    key_fingerprint,
                    signature,
                });
                self.last_seq = seq;
                return Ok(());
            }
            Change::Block {
                team,
                story,
                on_story,
                on_team,
                note,
            } => {
                require_kind(record, Kind::Declared)?;
                self.blockers.insert(
                    seq,
                    Blocker {
                        seq,
                        kind: record.kind(),
                        source: record.source().clone(),
                        at_ms: record.at_ms(),
                        backfilled: backfill,
                        team,
                        story,
                        on_story,
                        on_team,
                        note,
                        closed: None,
                        shelves: Vec::new(),
                        answers: Vec::new(),
                    },
                );
                self.last_seq = seq;
                return Ok(());
            }
            Change::Standing {
                standing,
                team,
                story,
                note,
                releases,
                scope,
                given,
            } => {
                require_kind(record, Kind::Declared)?;
                self.standings.insert(
                    seq,
                    Standing {
                        seq,
                        kind: record.kind(),
                        source: record.source().clone(),
                        at_ms: record.at_ms(),
                        backfilled: backfill,
                        standing,
                        team,
                        story,
                        note,
                        releases,
                        scope,
                        given,
                        ended: None,
                    },
                );
                self.last_seq = seq;
                return Ok(());
            }
            Change::OperatorItem {
                item,
                urgent,
                team,
                note,
                holds_up,
                ask,
            } => {
                // A team's word, or Rally's own observation of a fault only the operator can fix.
                if record.kind() != Kind::Observed {
                    require_kind(record, Kind::Declared)?;
                }
                self.operator_items.insert(
                    seq,
                    OperatorItem {
                        seq,
                        kind: record.kind(),
                        source: record.source().clone(),
                        at_ms: record.at_ms(),
                        backfilled: backfill,
                        item,
                        urgent,
                        team,
                        note,
                        holds_up,
                        ask,
                        closed: None,
                        closed_via: None,
                        answers: Vec::new(),
                    },
                );
                self.last_seq = seq;
                return Ok(());
            }
            Change::OpenRally {
                name,
                projects,
                teams,
            } => {
                require_kind(record, Kind::Declared)?;
                if let Some(open) = self.open_rally() {
                    return Err(LedgerError::RallyAlreadyOpen(open.seq));
                }
                self.rallies.push(Rally {
                    seq,
                    kind: record.kind(),
                    source: record.source().clone(),
                    at_ms: record.at_ms(),
                    name,
                    projects,
                    teams,
                    closed: None,
                    events: Vec::new(),
                    recorded_as: BTreeMap::new(),
                    sessions: Vec::new(),
                    opened_with: None,
                    project_changes: Vec::new(),
                    legs: Vec::new(),
                    planned_not_started: Vec::new(),
                });
                self.last_seq = seq;
                return Ok(());
            }
            Change::CloseRally { note } => {
                require_kind(record, Kind::Declared)?;
                let planned_not_started = self.planned_not_started();
                let open = self
                    .rallies
                    .last_mut()
                    .filter(|rally| rally.closed.is_none())
                    .ok_or(LedgerError::NoRallyOpen)?;
                open.planned_not_started = planned_not_started;
                open.closed = Some(Closure {
                    seq,
                    kind: record.kind(),
                    source: record.source().clone(),
                    at_ms: record.at_ms(),
                    backfilled: backfill,
                    note,
                    answer: None,
                });
                self.last_seq = seq;
                return Ok(());
            }
            Change::RallySession {
                session,
                remove,
                succeeds,
                note,
            } => {
                require_kind(record, Kind::Declared)?;
                let open = self
                    .rallies
                    .last_mut()
                    .filter(|rally| rally.closed.is_none())
                    .ok_or(LedgerError::NoRallyOpen)?;
                open.sessions.push(RallySessionEntry {
                    seq,
                    kind: record.kind(),
                    source: record.source().clone(),
                    at_ms: record.at_ms(),
                    session: name_key(&session),
                    remove,
                    succeeds: succeeds.as_deref().map(name_key),
                    note,
                });
                self.last_seq = seq;
                return Ok(());
            }
            Change::RallyProject {
                project,
                remove,
                note,
            } => {
                require_kind(record, Kind::Declared)?;
                let open = self
                    .rallies
                    .last_mut()
                    .filter(|rally| rally.closed.is_none())
                    .ok_or(LedgerError::NoRallyOpen)?;
                let present = open.projects.contains(&project);
                if remove {
                    if !present {
                        return Err(LedgerError::InvalidChange(format!(
                            "{project} isn't in the open rally, so it can't be removed"
                        )));
                    }
                    if open.projects.len() == 1 {
                        return Err(LedgerError::InvalidChange(format!(
                            "{project} is the open rally's only project: close the rally instead"
                        )));
                    }
                } else if present {
                    return Err(LedgerError::InvalidChange(format!(
                        "{project} is already in the open rally"
                    )));
                }
                if open.opened_with.is_none() {
                    open.opened_with = Some(open.projects.clone());
                }
                if remove {
                    open.projects.retain(|p| p != &project);
                } else {
                    open.projects.push(project.clone());
                }
                open.project_changes.push(RallyProjectEntry {
                    seq,
                    kind: record.kind(),
                    source: record.source().clone(),
                    at_ms: record.at_ms(),
                    project,
                    remove,
                    note,
                });
                self.last_seq = seq;
                return Ok(());
            }
            Change::RallyLeg {
                leg, title, remove, ..
            } => {
                require_kind(record, Kind::Declared)?;
                let open = self
                    .rallies
                    .last_mut()
                    .filter(|rally| rally.closed.is_none())
                    .ok_or(LedgerError::NoRallyOpen)?;
                let at = open.legs.iter().position(|l| l.leg == leg);
                match (remove, at) {
                    (true, None) => {
                        return Err(LedgerError::InvalidChange(format!(
                            "the open rally has no leg {leg}, so it can't be removed"
                        )));
                    }
                    (true, Some(at)) => {
                        open.legs.remove(at);
                    }
                    (false, Some(at)) => {
                        open.legs[at].title = title;
                        open.legs[at].seq = seq;
                    }
                    (false, None) => open.legs.push(Leg { leg, title, seq }),
                }
                self.last_seq = seq;
                return Ok(());
            }
            Change::BatchStart {
                project,
                cars,
                base,
                tip,
                on_batch,
                expect_minutes,
                log,
                note,
            } => {
                require_kind(record, Kind::Declared)?;
                for car in &cars {
                    if !self.stories.contains_key(&car.story) {
                        return Err(LedgerError::InvalidChange(format!(
                            "{} isn't in the ledger, so it can't ride a batch",
                            car.story
                        )));
                    }
                }
                if let Some(on) = on_batch
                    && !self.batches.contains_key(&on)
                {
                    return Err(LedgerError::InvalidChange(format!(
                        "record {on} isn't a batch, so this can't be built on it"
                    )));
                }
                self.batches.insert(
                    seq,
                    Batch {
                        seq,
                        kind: record.kind(),
                        source: record.source().clone(),
                        at_ms: record.at_ms(),
                        project,
                        cars,
                        base,
                        tip,
                        on_batch,
                        expect_minutes,
                        log,
                        note,
                        ended: None,
                    },
                );
                self.last_seq = seq;
                return Ok(());
            }
            Change::BatchEnd {
                batch,
                outcome,
                landed,
                gate_log,
                note,
            } => {
                require_kind(record, Kind::Declared)?;
                let open = self
                    .batches
                    .get_mut(&batch)
                    .filter(|open| open.ended.is_none())
                    .ok_or_else(|| {
                        LedgerError::InvalidChange(format!(
                            "record {batch} isn't a batch still gating"
                        ))
                    })?;
                // The slip it catches (RAL-162): a log of another run, or of a stale tip.
                if let Some(log) = &gate_log
                    && !log.commit.eq_ignore_ascii_case(&open.tip)
                {
                    return Err(LedgerError::InvalidChange(format!(
                        "the gate log says it ran on {}, not batch {batch}'s tip {}",
                        log.commit, open.tip
                    )));
                }
                open.ended = Some(BatchEnded {
                    seq,
                    source: record.source().clone(),
                    at_ms: record.at_ms(),
                    outcome,
                    landed,
                    gate_log,
                    note,
                });
                self.last_seq = seq;
                return Ok(());
            }
            Change::Event {
                headline,
                severity,
                backing,
            } => {
                require_kind(record, Kind::Declared)?;
                let open = self
                    .rallies
                    .last_mut()
                    .filter(|rally| rally.closed.is_none())
                    .ok_or(LedgerError::NoRallyOpen)?;
                open.events.push(RallyEvent {
                    seq,
                    kind: record.kind(),
                    source: record.source().clone(),
                    at_ms: record.at_ms(),
                    backfilled: backfill,
                    headline,
                    severity,
                    backing,
                });
                self.last_seq = seq;
                return Ok(());
            }
            Change::CloseItem { item, note, via } => {
                // Only Rally closes an item observed, and says nothing of a viewer or terminal.
                if record.kind() == Kind::Observed {
                    if via.is_some() {
                        return Err(LedgerError::InvalidChange(
                            "an item Rally closes itself isn't ticked anywhere".into(),
                        ));
                    }
                } else {
                    require_kind(record, Kind::Declared)?;
                }
                let open = self
                    .operator_items
                    .get_mut(&item)
                    .filter(|open| open.closed.is_none())
                    .ok_or(LedgerError::InvalidItemTarget(item))?;
                open.closed = Some(Closure {
                    seq,
                    kind: record.kind(),
                    source: record.source().clone(),
                    at_ms: record.at_ms(),
                    backfilled: backfill,
                    note,
                    answer: None,
                });
                open.closed_via = via;
                self.last_seq = seq;
                return Ok(());
            }
            Change::Answer { item, text, via } => {
                require_kind(record, Kind::Declared)?;
                if backfill.is_some() {
                    return Err(LedgerError::InvalidChange(
                        "an answer can't be backfilled".into(),
                    ));
                }
                let (closed, answers, question) = match self.operator_items.get_mut(&item) {
                    Some(open) => (&mut open.closed, &mut open.answers, false),
                    None => self
                        .blockers
                        .get_mut(&item)
                        .filter(|open| open.waits_on_operator())
                        .map(|open| (&mut open.closed, &mut open.answers, true))
                        .ok_or(LedgerError::InvalidItemTarget(item))?,
                };
                // Closed some other way, such as ticked off: there's nothing left to answer.
                if closed.is_some() && answers.is_empty() {
                    return Err(LedgerError::InvalidItemTarget(item));
                }
                if let Some(last) = answers.last()
                    && last.text.trim() == text.trim()
                {
                    return Err(LedgerError::AlreadyAnswered(last.seq));
                }
                // The newest answer is the one in force, so it's the close that's told.
                *closed = Some(Closure {
                    seq,
                    kind: record.kind(),
                    source: record.source().clone(),
                    at_ms: record.at_ms(),
                    backfilled: None,
                    note: text.clone(),
                    answer: question.then_some(Answer::Direct),
                });
                answers.push(Given {
                    seq,
                    source: record.source().clone(),
                    at_ms: record.at_ms(),
                    text,
                    via,
                });
                // As any answer from the operator does (RAL-56).
                if question {
                    self.operator_answered(seq, record.at_ms());
                }
                self.last_seq = seq;
                return Ok(());
            }
            Change::EndStanding { standing, note } => {
                require_kind(record, Kind::Declared)?;
                let open = self
                    .standings
                    .get_mut(&standing)
                    .filter(|open| open.ended.is_none())
                    .ok_or(LedgerError::InvalidStandingTarget(standing))?;
                open.ended = Some(Closure {
                    seq,
                    kind: record.kind(),
                    source: record.source().clone(),
                    at_ms: record.at_ms(),
                    backfilled: backfill,
                    note,
                    answer: None,
                });
                self.last_seq = seq;
                return Ok(());
            }
            Change::Unblock {
                blocker,
                note,
                answer,
            } => {
                if record.kind() == Kind::Observed {
                    return Err(LedgerError::WrongKind {
                        expected: Kind::Declared,
                        found: Kind::Observed,
                    });
                }
                let open = self
                    .blockers
                    .get_mut(&blocker)
                    .filter(|open| open.closed.is_none())
                    .ok_or(LedgerError::InvalidBlockerTarget(blocker))?;
                // An answer from the operator restarts the run, and ends an away hour early, by
                // the service's time on this record, never a time the writer declared (RAL-56).
                if open.waits_on_operator() && answer.is_some() {
                    self.operator_answered(seq, record.at_ms());
                }
                let open = self.blockers.get_mut(&blocker).expect("found above");
                open.closed = Some(Closure {
                    seq,
                    kind: record.kind(),
                    source: record.source().clone(),
                    at_ms: record.at_ms(),
                    backfilled: backfill,
                    note,
                    answer,
                });
                self.last_seq = seq;
                return Ok(());
            }
            Change::Shelve {
                blocker,
                team,
                window_ms,
                ..
            } => {
                require_kind(record, Kind::Declared)?;
                if backfill.is_some() {
                    return Err(LedgerError::InvalidChange(
                        "a shelve can't be backfilled".into(),
                    ));
                }
                let open = self
                    .blockers
                    .get(&blocker)
                    .filter(|open| open.closed.is_none())
                    .ok_or(LedgerError::InvalidBlockerTarget(blocker))?;
                let start = self.question_start(open, record.at_ms());
                let why = if open.story.is_none() {
                    Some("it blocks a team, not a story")
                } else if !open
                    .on_team
                    .as_deref()
                    .is_some_and(|on| same_name(on, OPERATOR))
                {
                    Some("it doesn't wait on the operator")
                } else if !same_name(&open.team, &team) {
                    Some("another team is waiting on it")
                } else if open
                    .shelves
                    .last()
                    .is_some_and(|shelf| shelf.at_ms >= start)
                {
                    Some("it's already shelved")
                } else if window_ms == 0 {
                    Some("the window must be longer than nothing")
                } else if record.at_ms().saturating_sub(start)
                    < i64::try_from(window_ms).unwrap_or(i64::MAX)
                {
                    Some("the operator's window hasn't passed since the question was asked")
                } else {
                    None
                };
                if let Some(why) = why {
                    return Err(LedgerError::InvalidShelf(blocker, why));
                }
                self.unanswered_shelves.push((seq, record.at_ms()));
                let open = self.blockers.get_mut(&blocker).expect("found above");
                open.shelves.push(Shelf {
                    seq,
                    source: record.source().clone(),
                    at_ms: record.at_ms(),
                    team,
                    window_ms,
                });
                self.last_seq = seq;
                return Ok(());
            }
            Change::OperatorAway {
                entered_at_ms,
                ends_at_ms,
                shelves,
            } => {
                require_kind(record, Kind::Observed)?;
                if backfill.is_some() {
                    return Err(LedgerError::InvalidChange(
                        "an away hour can't be backfilled".into(),
                    ));
                }
                let why = if entered_at_ms != record.at_ms() {
                    Some("it must start at its own record's time")
                } else if ends_at_ms <= entered_at_ms {
                    Some("it must end after it starts")
                } else if shelves.is_empty() || shelves != self.unanswered_shelves(record.at_ms()) {
                    Some("its shelves must be the run of unanswered shelves")
                } else if self
                    .aways
                    .last()
                    .is_some_and(|away| away.active_at(record.at_ms()))
                {
                    Some("the operator is already treated as away")
                } else {
                    None
                };
                if let Some(why) = why {
                    return Err(LedgerError::InvalidAway(why));
                }
                self.unanswered_shelves.clear();
                self.aways.push(Away {
                    seq,
                    entered_at_ms,
                    ends_at_ms,
                    shelves,
                    ended_early_by: None,
                    ended_early_at_ms: None,
                });
                self.last_seq = seq;
                return Ok(());
            }
            _ => {}
        }
        if let Change::TeamState {
            team,
            status,
            story,
            note,
            ..
        } = change
        {
            require_kind(record, Kind::Declared)?;
            let entry = TeamEntry {
                seq,
                kind: record.kind(),
                source: record.source().clone(),
                at_ms: record.at_ms(),
                backfilled: backfill,
                status,
                story,
                note,
            };
            let key = team.trim().to_lowercase();
            match self.teams.get_mut(&key) {
                Some(team) => {
                    team.current = entry.clone();
                    team.history.push(entry);
                }
                None => {
                    let team = Team {
                        current: entry.clone(),
                        history: vec![entry],
                    };
                    self.teams.insert(key, team);
                }
            }
            self.last_seq = seq;
            return Ok(());
        }
        let id = change.story().to_owned();

        if matches!(change, Change::Ready { .. } | Change::NewStory { .. }) {
            if self.stories.contains_key(&id) {
                return Err(LedgerError::AlreadyExists(id));
            }
            require_kind(record, Kind::Declared)?;
            self.stories.insert(
                id.clone(),
                Story {
                    state: State::Ready,
                    team: None,
                    submitted_by: None,
                    verified_commit: None,
                    also_read: Vec::new(),
                    merged_commit: None,
                    merged_reads: Vec::new(),
                    requested_reads: Vec::new(),
                    parts: BTreeMap::new(),
                    parts_of: None,
                    assigned: None,
                    leg: None,
                    history: Vec::new(),
                    authors: BTreeSet::new(),
                },
            );
        } else {
            let story = self
                .stories
                .get_mut(&id)
                .ok_or_else(|| LedgerError::UnknownStory(id.clone()))?;
            transition(story, &id, &change, record, actor, seq)?;
        }

        let story = self.stories.get_mut(&id).expect("the story exists by now");
        if matches!(change, Change::Claim { .. } | Change::Submit { .. })
            && let Some(name) = actor
        {
            story.authors.insert(name_key(name));
        }
        story.history.push(HistoryEntry {
            seq,
            kind: record.kind(),
            source: record.source().clone(),
            at_ms: record.at_ms(),
            change,
            backfilled: backfill,
            corrected_by: Vec::new(),
        });
        self.last_seq = seq;
        Ok(())
    }
}

/// Validates and applies a change to an existing story. Nothing is modified on refusal.
/// `actor` is the declared name the change is checked as: the record's, or for a backfilled
/// entry, whoever entered it.
fn transition(
    story: &mut Story,
    id: &str,
    change: &Change,
    record: &Record,
    actor: Option<&str>,
    seq: u64,
) -> Result<(), LedgerError> {
    // From Claimed with every part verified, say what's next instead of only refusing (RAL-141).
    let close_due = story.close_due();
    let holder = story.team.clone();
    let refuse = |from| {
        if from == State::Claimed && close_due {
            return LedgerError::CloseNeeded {
                story: id.to_owned(),
                team: holder.clone(),
            };
        }
        LedgerError::InvalidTransition {
            story: id.to_owned(),
            from,
        }
    };
    match change {
        Change::Ready { .. }
        | Change::NewStory { .. }
        | Change::TeamState { .. }
        | Change::Backfill { .. }
        | Change::Block { .. }
        | Change::Unblock { .. }
        | Change::Standing { .. }
        | Change::EndStanding { .. }
        | Change::OpenRally { .. }
        | Change::CloseRally { .. }
        | Change::RallySession { .. }
        | Change::RallyProject { .. }
        | Change::RallyLeg { .. }
        | Change::Event { .. }
        | Change::BatchStart { .. }
        | Change::BatchEnd { .. }
        | Change::OperatorItem { .. }
        | Change::CloseItem { .. }
        | Change::Answer { .. }
        | Change::Shelve { .. }
        | Change::OperatorAway { .. }
        | Change::Designate { .. }
        | Change::Annotate { .. } => unreachable!("handled by the caller"),
        Change::Claim { team, .. } => {
            require_kind(record, Kind::Declared)?;
            match story.state {
                State::Ready => {}
                // A sent-back story returns to the same team.
                State::SentBack => require_holder(story, id, team)?,
                // A project's roadmap is revised as the work goes (RAL-129): a cleared one can be
                // claimed again, by any team, and goes back for clearance. The clearance stays in
                // the history, where `rally roadmap` finds it as the last one cleared.
                State::Verified if is_roadmap_story(id) => {
                    story.verified_commit = None;
                    story.also_read.clear();
                    story.merged_reads.clear();
                }
                from => return Err(refuse(from)),
            }
            story.state = State::Claimed;
            story.team = Some(team.clone());
            // A new claim needs its own submission.
            story.submitted_by = None;
        }
        Change::Assign {
            team, end, note, ..
        } => {
            require_kind(record, Kind::Declared)?;
            if *end {
                match &story.assigned {
                    Some(assigned) if same_name(&assigned.team, team) => story.assigned = None,
                    _ => {
                        return Err(LedgerError::InvalidChange(format!(
                            "{id} isn't assigned to {team}, so there's no assignment to end"
                        )));
                    }
                }
            } else {
                story.assigned = Some(Assignment {
                    team: team.clone(),
                    seq,
                    at_ms: record.at_ms(),
                    kind: record.kind(),
                    source: record.source().clone(),
                    note: note.clone(),
                });
            }
        }
        Change::StoryLeg { leg, .. } => {
            require_kind(record, Kind::Declared)?;
            story.leg = (!leg.is_empty()).then(|| leg.clone());
        }
        Change::Release { team, .. } => {
            require_kind(record, Kind::Declared)?;
            if story.state != State::Claimed {
                return Err(refuse(story.state));
            }
            require_holder(story, id, team)?;
            story.state = State::Ready;
            story.team = None;
            story.submitted_by = None;
        }
        Change::Withdraw { to, .. } => {
            require_kind(record, Kind::Declared)?;
            match (story.state, to) {
                (State::Dropped, State::Dropped) => {
                    return Err(LedgerError::InvalidChange(format!(
                        "{id} is already dropped; a withdraw to ready reopens it"
                    )));
                }
                (State::Ready, State::Ready) => {
                    return Err(LedgerError::InvalidChange(format!(
                        "{id} is already ready, with no team holding it"
                    )));
                }
                (_, State::Ready | State::Dropped) => {}
                _ => {
                    return Err(LedgerError::InvalidChange(
                        "a story is withdrawn to ready or to dropped".into(),
                    ));
                }
            }
            story.state = *to;
            story.team = None;
            story.submitted_by = None;
            story.verified_commit = None;
            story.also_read.clear();
            story.merged_reads.clear();
            story.requested_reads.clear();
            story.assigned = None;
        }
        Change::EvidenceCheck { submit, .. } => {
            require_kind(record, Kind::Observed)?;
            let submitted = story
                .history
                .iter()
                .any(|entry| entry.seq == *submit && matches!(entry.change, Change::Submit { .. }));
            if !submitted {
                return Err(LedgerError::InvalidEvidenceCheck(
                    *submit,
                    "it isn't a submission of this story",
                ));
            }
            let checked = story.history.iter().any(|entry| {
                matches!(&entry.change, Change::EvidenceCheck { submit: s, .. } if s == submit)
            });
            if checked {
                return Err(LedgerError::InvalidEvidenceCheck(
                    *submit,
                    "it's already checked",
                ));
            }
        }
        Change::Submit {
            team,
            evidence,
            amend,
            part: Some(k),
            of,
            ..
        } => {
            require_kind(record, Kind::Declared)?;
            let part_error = |why: String| LedgerError::Part {
                story: id.to_owned(),
                part: *k,
                why,
            };
            if *k == 0 || *k > MAX_PARTS || of.is_some_and(|n| n < *k || n > MAX_PARTS) {
                return Err(part_error(format!(
                    "parts are numbered from 1 to {MAX_PARTS}, and no higher than --of"
                )));
            }
            let highest = story.parts.keys().next_back().copied().unwrap_or(0);
            if let Some(n) = of
                && *n < highest
            {
                return Err(part_error(format!(
                    "--of {n} is below part {highest}, which is already submitted"
                )));
            }
            // A part is the holding team's work in progress: the story stays claimed.
            if story.state != State::Claimed {
                return Err(part_error(format!(
                    "the story is {:?}; a part is submitted while the team holds its claim",
                    story.state
                )));
            }
            require_holder(story, id, team)?;
            let now = story.parts.get(k);
            if *amend {
                let Some(part) = now.filter(|part| part.state == State::InReview) else {
                    return Err(part_error(
                        "only a part still in review can be amended".into(),
                    ));
                };
                if part.evidence.trim() == evidence.trim() {
                    return Err(part_error(
                        "that's its evidence already, so there's nothing to amend".into(),
                    ));
                }
                if let (Some(submitter), Some(name)) = (&part.submitted_by, actor)
                    && !same_name(submitter, name)
                {
                    return Err(part_error(format!(
                        "{submitter} submitted it, so only {submitter} can amend its evidence"
                    )));
                }
            } else {
                match now.map(|part| part.state) {
                    None | Some(State::SentBack) => {}
                    Some(State::InReview) => {
                        return Err(part_error(format!(
                            "it's already in review; to correct its evidence, amend it with \
                             rally amend {id} --part {k} --team <team> --evidence \
                             \"$(rally head)\""
                        )));
                    }
                    Some(_) => return Err(part_error("it's already verified".into())),
                }
            }
            if let Some(n) = of {
                story.parts_of = Some(*n);
            }
            story.parts.insert(
                *k,
                Part {
                    state: State::InReview,
                    submitted_at: seq,
                    submitted_by: actor.map(str::to_owned),
                    evidence: evidence.clone(),
                    verified_commit: None,
                    also_read: Vec::new(),
                },
            );
        }
        Change::Verify {
            commit,
            part: Some(k),
            ..
        }
        | Change::SendBack {
            commit,
            part: Some(k),
            ..
        } => {
            let Some(part) = story.parts.get(k) else {
                return Err(LedgerError::Part {
                    story: id.to_owned(),
                    part: *k,
                    why: "it hasn't been submitted".into(),
                });
            };
            if part.state != State::InReview {
                return Err(LedgerError::Part {
                    story: id.to_owned(),
                    part: *k,
                    why: format!(
                        "it's {:?}, and only a part in review can be read",
                        part.state
                    ),
                });
            }
            require_amended_part_read(story, id, *k, commit.as_deref())?;
            require_verifier(story, id, record.kind(), actor)?;
            let part = story.parts.get_mut(k).expect("checked above");
            if matches!(change, Change::Verify { .. }) {
                part.state = State::Verified;
                part.verified_commit = commit.clone();
            } else {
                part.state = State::SentBack;
                part.verified_commit = None;
            }
            part.also_read.clear();
        }
        Change::Submit {
            team,
            evidence,
            untested,
            amend: true,
            of,
            ..
        } => {
            require_kind(record, Kind::Declared)?;
            check_closing_of(story, *of)?;
            if story.state != State::InReview {
                return Err(LedgerError::NotInReview {
                    story: id.to_owned(),
                    from: story.state,
                });
            }
            require_holder(story, id, team)?;
            if let Some(Change::Submit {
                evidence: before,
                untested: untested_before,
                ..
            }) = latest_submission(story).map(|entry| &entry.change)
                && before.trim() == evidence.trim()
                && untested_before == untested
                && of.is_none_or(|n| story.parts_of == Some(n))
            {
                return Err(LedgerError::NothingAmended(id.to_owned()));
            }
            // Only whoever submitted it amends it: the evidence is theirs to correct.
            if let (Some(submitter), Some(name)) = (&story.submitted_by, actor)
                && !same_name(submitter, name)
            {
                return Err(LedgerError::NotTheSubmitter {
                    story: id.to_owned(),
                    submitter: submitter.clone(),
                });
            }
            if let Some(n) = of {
                story.parts_of = Some(*n);
            }
        }
        Change::Submit { team, of, .. } => {
            require_kind(record, Kind::Declared)?;
            check_closing_of(story, *of)?;
            match story.state {
                State::Claimed => {}
                // A send-back or release ends the claim, so a resubmit needs a new one (RAL-72).
                from @ (State::SentBack | State::Ready) => {
                    return Err(LedgerError::ClaimLapsed {
                        story: id.to_owned(),
                        from,
                    });
                }
                // A resubmit in review has its own error, saying to amend (RAL-71).
                State::InReview => return Err(LedgerError::AlreadyInReview(id.to_owned())),
                from => return Err(refuse(from)),
            }
            require_holder(story, id, team)?;
            story.state = State::InReview;
            story.submitted_by = actor.map(str::to_owned);
            if let Some(n) = of {
                story.parts_of = Some(*n);
            }
        }
        Change::Verify { commit, .. } => {
            if story.state != State::InReview {
                return Err(refuse(story.state));
            }
            // The final close of a multi-part story waits for every part's read (RAL-79).
            let open = story.open_parts();
            let missing = story.missing_parts();
            if !open.is_empty() || !missing.is_empty() {
                return Err(LedgerError::PartsOpen {
                    story: id.to_owned(),
                    parts: open,
                    missing,
                });
            }
            require_amended_read(story, id, commit.as_deref())?;
            require_verifier(story, id, record.kind(), actor)?;
            story.state = State::Verified;
            story.verified_commit = commit.clone();
            story.also_read.clear();
            story.merged_reads.clear();
            // A read answers every open request for one.
            story.requested_reads.clear();
        }
        Change::SendBack { commit, .. } => {
            if story.state != State::InReview {
                return Err(refuse(story.state));
            }
            require_amended_read(story, id, commit.as_deref())?;
            require_verifier(story, id, record.kind(), actor)?;
            story.state = State::SentBack;
            story.requested_reads.clear();
        }
        Change::Merge { commit, .. } => {
            // Any state, and the state stays: a merge is a fact about the repository, not a
            // judgement of the work.
            require_kind(record, Kind::Declared)?;
            story.merged_commit = Some(commit.clone());
            // A merged story's assignment is done (RAL-130).
            story.assigned = None;
            // A request still open now shows the merge got there first, unless the verification in
            // force already covers the commit it asked about (RAL-106).
            let covered: Vec<bool> = story
                .requested_reads
                .iter()
                .map(|read| story.state == State::Verified && story.covers(&read.commit))
                .collect();
            for (read, covered) in story.requested_reads.iter_mut().zip(covered) {
                if !covered {
                    read.merged_before_read = Some(commit.clone());
                }
            }
        }
        Change::ReadMerged { commit, note, .. } => {
            if story.state != State::Verified {
                return Err(refuse(story.state));
            }
            require_verifier(story, id, record.kind(), actor)?;
            // The latest recorded merge, the one `commit_differs` compares.
            let Some(merged) = &story.merged_commit else {
                return Err(LedgerError::NotTheMergedCommit {
                    story: id.to_owned(),
                    merged: None,
                });
            };
            if !merged.eq_ignore_ascii_case(commit) {
                return Err(LedgerError::NotTheMergedCommit {
                    story: id.to_owned(),
                    merged: Some(merged.clone()),
                });
            }
            if story.covers(commit) {
                return Err(LedgerError::AlreadyCovered(id.to_owned()));
            }
            story.merged_reads.push(MergedRead {
                seq,
                at_ms: record.at_ms(),
                kind: record.kind(),
                source: record.source().clone(),
                commit: commit.to_ascii_lowercase(),
                note: note.clone(),
            });
            story.answer_covered_requests();
        }
        Change::RequestRead { commit, note, .. } => {
            require_kind(record, Kind::Declared)?;
            story.requested_reads.push(RequestedRead {
                seq,
                at_ms: record.at_ms(),
                requested_by: actor.unwrap_or_default().to_owned(),
                commit: commit.clone(),
                note: note.clone(),
                merged_before_read: None,
            });
        }
        Change::WithdrawRead { request, .. } => {
            let index = story
                .requested_reads
                .iter()
                .position(|read| read.seq == *request)
                .ok_or_else(|| LedgerError::InvalidRequestTarget {
                    story: id.to_owned(),
                    request: *request,
                })?;
            match record.kind() {
                Kind::Verified => {}
                Kind::Declared => {
                    let name = actor.unwrap_or_default();
                    if !same_name(&story.requested_reads[index].requested_by, name) {
                        return Err(LedgerError::NotTheRequester {
                            story: id.to_owned(),
                            name: name.to_owned(),
                        });
                    }
                }
                Kind::Observed => {
                    return Err(LedgerError::WrongKind {
                        expected: Kind::Declared,
                        found: Kind::Observed,
                    });
                }
            }
            story.requested_reads.remove(index);
        }
        Change::Correct {
            corrects,
            state,
            team,
            commit,
            ..
        } => {
            // History is in record order, so the target can be found without a scan.
            let target = story
                .history
                .binary_search_by_key(corrects, |entry| entry.seq)
                .ok();
            let Some(target) = target else {
                return Err(LedgerError::InvalidCorrectionTarget {
                    story: id.to_owned(),
                    corrects: *corrects,
                });
            };
            if record.kind() == Kind::Observed {
                return Err(LedgerError::WrongKind {
                    expected: Kind::Declared,
                    found: Kind::Observed,
                });
            }
            if let Some(new_state) = state {
                if story.state.is_verifiers()
                    || new_state.is_verifiers()
                    || record.kind() == Kind::Verified
                {
                    require_verifier(story, id, record.kind(), actor)?;
                } else {
                    let team = team.as_deref().ok_or(LedgerError::EmptyField("team"))?;
                    require_holder(story, id, team)?;
                }
                // Every state past Ready needs a team to hold it, and every state past Claimed
                // needs a submission, or the check against self-verification has nothing to
                // compare with.
                let needs_submission = *new_state == State::InReview || new_state.is_verifiers();
                if (*new_state != State::Ready && story.team.is_none())
                    || (needs_submission && story.submitted_by.is_none())
                {
                    return Err(refuse(story.state));
                }
                story.state = *new_state;
                if new_state.is_verifiers() {
                    story.requested_reads.clear();
                }
                // The verified commit is the one read for the current Verified state, so leaving
                // that state drops it, and entering it takes the correction's.
                story.verified_commit = if *new_state == State::Verified {
                    commit.clone()
                } else {
                    None
                };
                story.also_read.clear();
                story.merged_reads.clear();
                // Going back to Ready or Claimed means the work may change, so it needs a new
                // submission rather than reviving the old evidence.
                if matches!(new_state, State::Ready | State::Claimed) {
                    story.submitted_by = None;
                }
                if *new_state == State::Ready {
                    story.team = None;
                }
            }
            story.history[target].corrected_by.push(seq);
        }
    }
    Ok(())
}

fn require_kind(record: &Record, expected: Kind) -> Result<(), LedgerError> {
    if record.kind() == expected {
        Ok(())
    } else {
        Err(LedgerError::WrongKind {
            expected,
            found: record.kind(),
        })
    }
}

fn require_holder(story: &Story, id: &str, team: &str) -> Result<(), LedgerError> {
    match &story.team {
        Some(holder) if !same_name(holder, team) => Err(LedgerError::WrongTeam {
            story: id.to_owned(),
            holder: holder.clone(),
        }),
        _ => Ok(()),
    }
}

/// `--of` without a part (RAL-79): the close re-declaring how many parts the story ended with. A
/// story with no parts can't give one, and it can't drop a part already submitted.
fn check_closing_of(story: &Story, of: Option<u32>) -> Result<(), LedgerError> {
    let Some(n) = of else {
        return Ok(());
    };
    match story.parts.keys().next_back().copied() {
        None => Err(LedgerError::InvalidChange(
            "--of is for a story in parts: give --part with it".into(),
        )),
        Some(highest) if n < highest || n > MAX_PARTS => Err(LedgerError::InvalidChange(format!(
            "--of {n} must be from part {highest}, the highest submitted, to {MAX_PARTS}"
        ))),
        Some(_) => Ok(()),
    }
}

/// The story's latest submission, amended or not.
fn latest_submission(story: &Story) -> Option<&HistoryEntry> {
    story
        .history
        .iter()
        .rev()
        .find(|entry| matches!(entry.change, Change::Submit { part: None, .. }))
}

/// [`require_amended_read`] for one part (RAL-79): once a part's submission is amended, a read of
/// it that names a commit must name the amended evidence's.
fn require_amended_part_read(
    story: &Story,
    id: &str,
    k: u32,
    commit: Option<&str>,
) -> Result<(), LedgerError> {
    let Some(part) = story.parts.get(&k) else {
        return Ok(());
    };
    let amended = story.history.iter().any(|entry| {
        entry.seq == part.submitted_at && matches!(entry.change, Change::Submit { amend: true, .. })
    });
    // The part being applied is the latest, and isn't in the history yet when it's this record.
    if !amended {
        return Ok(());
    }
    let (Some(read), Some(evidence)) = (commit, crate::evidence::commit_of(&part.evidence)) else {
        return Ok(());
    };
    if read.eq_ignore_ascii_case(&evidence) {
        Ok(())
    } else {
        Err(LedgerError::Part {
            story: id.to_owned(),
            part: k,
            why: format!(
                "its evidence was amended at record {} to commit {evidence}: read that commit, \
                 then name it with --commit",
                part.submitted_at
            ),
        })
    }
}

/// Once a submission is amended (RAL-71), a read that names a commit must name the amended
/// evidence's, so a verify of the commit read before the amendment can't stand for the evidence
/// after it. Evidence Rally can't parse has no commit to compare, and a send-back may name none.
fn require_amended_read(story: &Story, id: &str, commit: Option<&str>) -> Result<(), LedgerError> {
    let Some(entry) = latest_submission(story) else {
        return Ok(());
    };
    let Change::Submit {
        evidence,
        amend: true,
        ..
    } = &entry.change
    else {
        return Ok(());
    };
    let (Some(read), Some(amended)) = (commit, crate::evidence::commit_of(evidence)) else {
        return Ok(());
    };
    if read.eq_ignore_ascii_case(&amended) {
        Ok(())
    } else {
        Err(LedgerError::ReadBeforeAmendment {
            story: id.to_owned(),
            amended_at: entry.seq,
            commit: amended,
        })
    }
}

fn require_verifier(
    story: &Story,
    id: &str,
    kind: Kind,
    actor: Option<&str>,
) -> Result<(), LedgerError> {
    if kind != Kind::Verified {
        return Err(LedgerError::WrongKind {
            expected: Kind::Verified,
            found: kind,
        });
    }
    let Some(name) = actor else {
        return Ok(());
    };
    // Anyone who ever claimed or submitted this story counts as an author, as does the team
    // holding it.
    let authored = story.authors.contains(&name_key(name));
    let holds = story
        .team
        .as_deref()
        .is_some_and(|team| same_name(team, name));
    if authored || holds {
        return Err(LedgerError::SelfVerification {
            story: id.to_owned(),
            name: name.to_owned(),
        });
    }
    Ok(())
}

/// Compares declared names, ignoring case and surrounding space, to catch honest slips.
pub fn same_name(a: &str, b: &str) -> bool {
    name_key(a) == name_key(b)
}

fn name_key(name: &str) -> String {
    name.trim().to_lowercase()
}

fn check_fields(change: &Change) -> Result<(), LedgerError> {
    if let Change::Backfill {
        entered_by, entry, ..
    } = change
    {
        if entered_by.trim().is_empty() {
            return Err(LedgerError::EmptyField("entered_by"));
        }
        if matches!(**entry, Change::Backfill { .. }) {
            return Err(LedgerError::InvalidChange(
                "a backfilled entry can't itself be a backfill".into(),
            ));
        }
        return check_fields(entry);
    }
    let id = change.story();
    let story_is_optional = matches!(
        change,
        Change::TeamState { story: None, .. }
            | Change::Block { story: None, .. }
            | Change::Unblock { .. }
            | Change::Standing { story: None, .. }
            | Change::EndStanding { .. }
            | Change::OpenRally { .. }
            | Change::CloseRally { .. }
            | Change::RallySession { .. }
            | Change::RallyProject { .. }
            | Change::RallyLeg { .. }
            | Change::Event { .. }
            | Change::BatchStart { .. }
            | Change::BatchEnd { .. }
            | Change::OperatorItem { .. }
            | Change::CloseItem { .. }
            | Change::Answer { .. }
            | Change::Shelve { .. }
            | Change::OperatorAway { .. }
            | Change::Designate { .. }
            | Change::Annotate { .. }
    );
    if !story_is_optional && !is_story_id(id) {
        return Err(LedgerError::InvalidStoryId(id.to_owned()));
    }
    if let Change::Block {
        story,
        on_story,
        on_team,
        ..
    } = change
    {
        if let Some(on) = on_story {
            if !is_story_id(on) {
                return Err(LedgerError::InvalidStoryId(on.clone()));
            }
            if story.as_deref() == Some(on.as_str()) {
                return Err(LedgerError::BlockedOnItself(on.clone()));
            }
        }
        if let Some(on) = on_team
            && on.trim().is_empty()
        {
            return Err(LedgerError::EmptyField("on_team"));
        }
    }
    if let Change::OperatorItem { holds_up, .. } = change {
        match holds_up {
            Some(HoldsUp::Story(story)) if !is_story_id(story) => {
                return Err(LedgerError::InvalidStoryId(story.clone()));
            }
            Some(HoldsUp::Team(team)) if team.trim().is_empty() => {
                return Err(LedgerError::EmptyField("holds_up"));
            }
            _ => {}
        }
    }
    if let Change::Standing {
        standing,
        releases,
        scope,
        given,
        ..
    } = change
    {
        check_standing_fields(
            *standing,
            releases.as_deref(),
            scope.as_deref(),
            given.as_ref(),
        )?;
    }
    if let Change::TeamState { status, note, .. } = change {
        let has_note = note.as_deref().is_some_and(|n| !n.trim().is_empty());
        if note.is_some() && !has_note || *status == TeamStatus::Blocked && !has_note {
            return Err(LedgerError::EmptyField("note"));
        }
    }
    if let Change::Correct {
        team: Some(team), ..
    } = change
        && team.trim().is_empty()
    {
        return Err(LedgerError::EmptyField("team"));
    }
    if let Change::Correct {
        commit: Some(_),
        state,
        ..
    } = change
        && *state != Some(State::Verified)
    {
        return Err(LedgerError::InvalidChange(
            "a correction names a commit only when it sets the state to verified".into(),
        ));
    }
    let commit = match change {
        Change::Verify { commit, .. }
        | Change::SendBack { commit, .. }
        | Change::Correct { commit, .. } => commit.as_deref(),
        Change::Merge { commit, .. }
        | Change::ReadMerged { commit, .. }
        | Change::RequestRead { commit, .. } => Some(commit.as_str()),
        _ => None,
    };
    if commit.is_some_and(|commit| !is_commit(commit)) {
        return Err(LedgerError::InvalidCommit);
    }
    if let Change::Merge {
        not_on: Some(branch),
        ..
    } = change
        && (branch.trim().is_empty() || branch.len() > 255 || branch.chars().any(char::is_control))
    {
        return Err(LedgerError::InvalidChange(
            "a merge's branch is empty, too long or has a control character".to_owned(),
        ));
    }
    let fields: &[(&'static str, &str)] = match change {
        Change::NewStory { title, .. } => &[("title", title)],
        Change::Ready { .. }
        | Change::Merge { .. }
        | Change::Backfill { .. }
        | Change::OperatorAway { .. } => &[],
        Change::Designate { .. } => {
            check_designation_fields(change)?;
            &[]
        }
        Change::Withdraw { note, .. } => &[("note", note)],
        Change::Claim { team, .. }
        | Change::Release { team, .. }
        | Change::Shelve { team, .. }
        | Change::TeamState { team, .. } => &[("team", team)],
        Change::Block { team, note, .. }
        | Change::Annotate { team, note, .. }
        | Change::Assign { team, note, .. }
        | Change::Standing { team, note, .. } => &[("team", team), ("note", note)],
        Change::Unblock { note, .. }
        | Change::EndStanding { note, .. }
        | Change::CloseItem { note, .. }
        | Change::CloseRally { note } => &[("note", note)],
        Change::Answer { text, .. } => &[("answer", text)],
        Change::OperatorItem {
            team, note, ask, ..
        } => {
            // One line each, so an item can't pass for more than one in the inbox.
            let line = |text: &str| !text.chars().any(char::is_control);
            if !line(note) {
                return Err(LedgerError::ControlCharacter("note"));
            }
            if let Some(ask) = ask {
                if ask.trim().is_empty() {
                    return Err(LedgerError::EmptyField("ask"));
                }
                if !line(ask) {
                    return Err(LedgerError::ControlCharacter("ask"));
                }
            }
            &[("team", team), ("note", note)]
        }
        Change::RallySession {
            session,
            remove,
            succeeds,
            note,
        } => {
            if let Some(succeeds) = succeeds {
                // A removal confirms nothing, and a session doesn't succeed itself.
                if *remove || succeeds.trim().is_empty() || same_name(succeeds, session) {
                    return Err(LedgerError::InvalidRallySession);
                }
            }
            &[("session", session), ("note", note)]
        }
        Change::BatchStart {
            project,
            cars,
            base,
            tip,
            log,
            note,
            ..
        } => {
            if cars.is_empty() || cars.len() > MAX_CARS {
                return Err(LedgerError::InvalidChange(format!(
                    "a batch has 1 to {MAX_CARS} cars"
                )));
            }
            for car in cars {
                if !is_story_id(&car.story) {
                    return Err(LedgerError::InvalidStoryId(car.story.clone()));
                }
            }
            let shas = cars
                .iter()
                .flat_map(|car| std::iter::once(car.commit.as_str()).chain(car.picked.as_deref()))
                .chain([base.as_str(), tip.as_str()]);
            for sha in shas {
                if !is_commit(sha) {
                    return Err(LedgerError::InvalidCommit);
                }
            }
            if log
                .as_deref()
                .is_some_and(|log| log.trim().is_empty() || log.chars().any(char::is_control))
            {
                return Err(LedgerError::ControlCharacter("log"));
            }
            &[("project", project), ("note", note)]
        }
        Change::BatchEnd {
            outcome,
            landed,
            gate_log,
            note,
            ..
        } => {
            if let Some(log) = gate_log {
                let hex64 =
                    log.sha256.len() == 64 && log.sha256.bytes().all(|b| b.is_ascii_hexdigit());
                if !is_commit(&log.commit) || !is_commit(&log.tree) || !hex64 {
                    return Err(LedgerError::InvalidCommit);
                }
                if log.path.trim().is_empty() {
                    return Err(LedgerError::EmptyField("gate log path"));
                }
                if log.scenes.len() > crate::gate_log::MAX_SCENES {
                    return Err(LedgerError::InvalidChange(format!(
                        "a gate log records at most {} suites and scenes",
                        crate::gate_log::MAX_SCENES
                    )));
                }
                let lines = [log.path.as_str(), &log.started, &log.script]
                    .into_iter()
                    .chain(log.quick.as_deref())
                    .chain(log.scenes.iter().map(|s| s.scene.as_str()));
                for line in lines {
                    if line.chars().any(char::is_control) {
                        return Err(LedgerError::ControlCharacter("gate log"));
                    }
                }
            }
            match (outcome, landed) {
                (BatchOutcome::Landed, None) => {
                    return Err(LedgerError::EmptyField("landed"));
                }
                (BatchOutcome::Landed, Some(sha)) if !is_commit(sha) => {
                    return Err(LedgerError::InvalidCommit);
                }
                (BatchOutcome::Failed | BatchOutcome::Abandoned, Some(_)) => {
                    return Err(LedgerError::InvalidChange(
                        "only a batch that landed names the sha it landed at".into(),
                    ));
                }
                _ => {}
            }
            &[("note", note)]
        }
        Change::Event {
            headline, backing, ..
        } => {
            // One line each, so a headline or backing can't pass for more than one.
            let line = |text: &str| !text.chars().any(char::is_control);
            if !line(headline) {
                return Err(LedgerError::ControlCharacter("headline"));
            }
            if backing.len() > MAX_EVENT_BACKING {
                return Err(LedgerError::InvalidChange(format!(
                    "an event names at most {MAX_EVENT_BACKING} things backing it"
                )));
            }
            if backing.iter().any(|b| b.trim().is_empty()) {
                return Err(LedgerError::EmptyField("backing"));
            }
            if !backing.iter().all(|b| line(b)) {
                return Err(LedgerError::ControlCharacter("backing"));
            }
            &[("headline", headline)]
        }
        Change::RallyLeg {
            leg,
            title,
            remove,
            note,
        } => {
            if !is_leg_id(leg) {
                return Err(LedgerError::InvalidChange(format!(
                    "a leg is 1 to 16 letters, digits or hyphens, such as 2, not {leg:?}"
                )));
            }
            if *remove && !title.is_empty() {
                return Err(LedgerError::InvalidChange(
                    "a leg is removed by its id alone, with no title".into(),
                ));
            }
            if *remove {
                &[("note", note)]
            } else {
                &[("title", title), ("note", note)]
            }
        }
        Change::StoryLeg { leg, team, .. } => {
            if !leg.is_empty() && !is_leg_id(leg) {
                return Err(LedgerError::InvalidChange(format!(
                    "a leg is 1 to 16 letters, digits or hyphens, such as 2, not {leg:?}"
                )));
            }
            &[("team", team)]
        }
        Change::RallyProject { project, note, .. } => {
            // A prefix as `open_rally` takes one (RAL-135).
            if project.is_empty()
                || project.len() > 16
                || !project.chars().all(|c| c.is_ascii_uppercase())
            {
                return Err(LedgerError::InvalidRallyProjects);
            }
            &[("note", note)]
        }
        Change::OpenRally {
            name,
            projects,
            teams,
        } => {
            let prefix = |p: &String| {
                !p.is_empty() && p.len() <= 16 && p.chars().all(|c| c.is_ascii_uppercase())
            };
            let distinct = projects.iter().collect::<BTreeSet<_>>().len() == projects.len();
            if projects.is_empty() || !projects.iter().all(prefix) || !distinct {
                return Err(LedgerError::InvalidRallyProjects);
            }
            // Each team once, however it's written, and none blank.
            let folded: BTreeSet<String> = teams.iter().map(|t| t.trim().to_lowercase()).collect();
            if teams.iter().any(|t| t.trim().is_empty()) {
                return Err(LedgerError::EmptyField("team"));
            }
            if folded.len() != teams.len() {
                return Err(LedgerError::InvalidRallyTeams);
            }
            &[("name", name)]
        }
        Change::Submit { team, evidence, .. } => &[("team", team), ("evidence", evidence)],
        Change::EvidenceCheck { .. } => &[],
        Change::Verify { note, .. }
        | Change::SendBack { note, .. }
        | Change::ReadMerged { note, .. }
        | Change::RequestRead { note, .. }
        | Change::WithdrawRead { note, .. }
        | Change::Correct { note, .. } => &[("note", note)],
    };
    for (name, value) in fields {
        if value.trim().is_empty() {
            return Err(LedgerError::EmptyField(name));
        }
    }
    Ok(())
}

/// What each kind of standing record needs, and what it mustn't carry (RAL-64): a hold says what
/// releases it, and a grant its scope and where it came from.
fn check_standing_fields(
    standing: StandingKind,
    releases: Option<&str>,
    scope: Option<&str>,
    given: Option<&Answer>,
) -> Result<(), LedgerError> {
    let blank = |value: Option<&str>| value.is_some_and(|value| value.trim().is_empty());
    if blank(releases) {
        return Err(LedgerError::EmptyField("releases"));
    }
    if blank(scope) {
        return Err(LedgerError::EmptyField("scope"));
    }
    if let Some(Answer::Relayed { by }) = given
        && by.trim().is_empty()
    {
        return Err(LedgerError::EmptyField("relayed by"));
    }
    let wrong = |what: &str| {
        Err(LedgerError::InvalidChange(format!(
            "only a {what}; this is a {}",
            match standing {
                StandingKind::Hold => "hold",
                StandingKind::Condition => "condition",
                StandingKind::Grant => "grant",
            }
        )))
    };
    match standing {
        StandingKind::Hold if releases.is_none() => Err(LedgerError::EmptyField("releases")),
        StandingKind::Grant if scope.is_none() => Err(LedgerError::EmptyField("scope")),
        StandingKind::Grant if given.is_none() => Err(LedgerError::InvalidChange(
            "a grant says whether the operator gave it directly or it was relayed, and by whom"
                .into(),
        )),
        StandingKind::Hold | StandingKind::Condition if scope.is_some() || given.is_some() => {
            wrong("grant has a scope and says where it came from")
        }
        StandingKind::Grant | StandingKind::Condition if releases.is_some() => {
            wrong("hold says what releases it")
        }
        _ => Ok(()),
    }
}

/// The team a change acts as, as against one it names as waited on.
fn own_team(change: &Change) -> Option<&str> {
    match change {
        Change::Claim { team, .. }
        | Change::Release { team, .. }
        | Change::Shelve { team, .. }
        | Change::TeamState { team, .. }
        | Change::Block { team, .. }
        | Change::Standing { team, .. }
        | Change::OperatorItem { team, .. }
        | Change::Annotate { team, .. }
        | Change::Submit { team, .. } => Some(team),
        Change::Correct { team, .. }
        | Change::Verify { team, .. }
        | Change::SendBack { team, .. }
        | Change::ReadMerged { team, .. } => team.as_deref(),
        _ => None,
    }
}

/// The team a claim, release, submit, shelve or team state is recorded for, and whether it says
/// it's on that team's behalf (RAL-215).
fn recorded_for(change: &Change) -> Option<(&str, bool)> {
    match change {
        Change::Claim {
            team, on_behalf, ..
        }
        | Change::Release {
            team, on_behalf, ..
        }
        | Change::Submit {
            team, on_behalf, ..
        }
        | Change::Shelve {
            team, on_behalf, ..
        }
        | Change::TeamState {
            team, on_behalf, ..
        } => Some((team, *on_behalf)),
        _ => None,
    }
}

/// The text a change carries that has a limit, required and optional, by the limit's name.
fn limited_text(change: &Change) -> Vec<(&'static str, &str)> {
    let mut text: Vec<(&'static str, &str)> = Vec::new();
    match change {
        Change::NewStory { title, .. } => text.push(("title", title)),
        Change::Ready { .. }
        | Change::Merge { .. }
        | Change::Backfill { .. }
        | Change::OperatorAway { .. }
        | Change::Designate { .. } => {}
        Change::Claim { team, .. } | Change::Release { team, .. } | Change::Shelve { team, .. } => {
            text.push(("team", team))
        }
        Change::TeamState { team, note, .. } => {
            text.push(("team", team));
            text.extend(note.as_deref().map(|note| ("note", note)));
        }
        Change::Block {
            team,
            note,
            on_team,
            ..
        } => {
            text.extend([("team", team.as_str()), ("note", note)]);
            text.extend(on_team.as_deref().map(|on| ("team", on)));
        }
        Change::Annotate { team, note, .. } | Change::Assign { team, note, .. } => {
            text.extend([("team", team.as_str()), ("note", note)])
        }
        Change::Submit {
            team,
            evidence,
            untested,
            ..
        } => {
            text.extend([("team", team.as_str()), ("evidence", evidence)]);
            text.extend(untested.as_deref().map(|untested| ("note", untested)));
        }
        Change::EvidenceCheck { .. } => {}
        Change::Withdraw { note, .. } => text.push(("note", note)),
        Change::Correct { note, team, .. } => {
            text.push(("note", note));
            text.extend(team.as_deref().map(|team| ("team", team)));
        }
        Change::Verify { note, team, .. }
        | Change::SendBack { note, team, .. }
        | Change::ReadMerged { note, team, .. } => {
            text.push(("note", note));
            text.extend(team.as_deref().map(|team| ("team", team)));
        }
        Change::Standing {
            team,
            note,
            releases,
            scope,
            given,
            ..
        } => {
            text.extend([("team", team.as_str()), ("note", note)]);
            text.extend(releases.as_deref().map(|releases| ("note", releases)));
            text.extend(scope.as_deref().map(|scope| ("note", scope)));
            if let Some(Answer::Relayed { by }) = given {
                text.push(("team", by));
            }
        }
        Change::Unblock { note, .. }
        | Change::EndStanding { note, .. }
        | Change::CloseItem { note, .. }
        | Change::CloseRally { note }
        | Change::RequestRead { note, .. }
        | Change::WithdrawRead { note, .. } => text.push(("note", note)),
        Change::Answer { text: answer, .. } => text.push(("answer", answer)),
        Change::OperatorItem {
            team,
            note,
            holds_up,
            ask,
            ..
        } => {
            text.extend([("team", team.as_str()), ("note", note)]);
            text.extend(ask.as_deref().map(|ask| ("note", ask)));
            if let Some(HoldsUp::Team(held)) = holds_up {
                text.push(("team", held));
            }
        }
        Change::BatchStart {
            project, log, note, ..
        } => {
            text.extend([("team", project.as_str()), ("note", note)]);
            text.extend(log.as_deref().map(|log| ("evidence", log)));
        }
        Change::BatchEnd { note, gate_log, .. } => {
            text.push(("note", note));
            if let Some(log) = gate_log {
                text.push(("evidence", log.path.as_str()));
                text.extend(log.quick.as_deref().map(|q| ("note", q)));
                text.extend(log.scenes.iter().map(|s| ("note", s.scene.as_str())));
            }
        }
        Change::Event {
            headline, backing, ..
        } => {
            text.push(("title", headline));
            text.extend(backing.iter().map(|b| ("evidence", b.as_str())));
        }
        Change::OpenRally { name, teams, .. } => {
            text.push(("note", name));
            text.extend(teams.iter().map(|team| ("team", team.as_str())));
        }
        Change::RallyProject { note, .. } => text.push(("note", note)),
        Change::RallyLeg { title, note, .. } => {
            text.extend([("title", title.as_str()), ("note", note)])
        }
        Change::StoryLeg { team, note, .. } => {
            text.extend([("team", team.as_str()), ("note", note)])
        }
        // Session nicknames are held to a team name's limits (RAL-110).
        Change::RallySession {
            session,
            succeeds,
            note,
            ..
        } => {
            text.extend([("team", session.as_str()), ("note", note)]);
            text.extend(succeeds.as_deref().map(|s| ("team", s)));
        }
    }
    text
}

/// Limits on a new record's text and names (RAL-16, RAL-41). Only new records meet them: replay
/// doesn't, so tightening one never makes a ledger that already holds a longer note, or a name
/// with a character now refused, unreadable.
fn check_text(record: &Record, parsed: &Change, change: &Change) -> Result<(), LedgerError> {
    for (name, value) in limited_text(change) {
        check_limit(name, value)?;
        if name == "team" && value.chars().any(crate::record::is_invisible) {
            return Err(LedgerError::InvisibleCharacter("team"));
        }
    }
    let mut names = vec![("source.credential", record.source().credential.as_str())];
    names.extend(
        record
            .source()
            .declared_name
            .as_deref()
            .map(|name| ("declared name", name)),
    );
    if let Change::Backfill { entered_by, .. } = parsed {
        if !crate::record::is_good_name(entered_by) {
            return Err(LedgerError::ControlCharacter("entered_by"));
        }
        names.push(("entered_by", entered_by));
    }
    match names
        .into_iter()
        .find(|(_, name)| !crate::record::is_clear_name(name))
    {
        Some((field, _)) => Err(LedgerError::InvisibleCharacter(field)),
        None => Ok(()),
    }
}

/// Refuses a record with secret-looking text in any string its body carries, or in its declared
/// name. Not the credential, which is how the service knows the writer, not text it wrote.
/// The most characters in a watchman's name, which goes into a signed statement.
const MAX_WATCHMAN_CHARS: usize = 64;
/// The most characters in an armoured SSH signature.
const MAX_SIGNATURE_CHARS: usize = 4096;

/// A designation's form: a name that can't change the statement's lines, a chain hash, a key
/// fingerprint and an armoured signature.
/// Whether `scope` is one a v3 designation can give (RAL-63): `all`, `team:<team>` or
/// `machine:<credential>`, with a name held to the watchman's plain characters.
pub fn is_scope(scope: &str) -> bool {
    let plain = |name: &str| {
        !name.is_empty()
            && name.chars().count() <= MAX_WATCHMAN_CHARS
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_.@".contains(c))
    };
    match scope.split_once(':') {
        None => scope == "all",
        Some(("team" | "machine", name)) => plain(name),
        Some(_) => false,
    }
}

fn check_designation_fields(change: &Change) -> Result<(), LedgerError> {
    let Change::Designate {
        watchman,
        credential,
        action,
        scope,
        after_hash,
        key_fingerprint,
        signature,
        ..
    } = change
    else {
        return Ok(());
    };
    // v3 (RAL-63): an add names a watchman, its credential and its scope; an end names only the
    // watchman it ends. Without an action, as under v1 and v2, there's no scope.
    match action {
        Some(DesignateAction::Add) => {
            if watchman.is_none() || credential.is_none() || scope.is_none() {
                return Err(LedgerError::InvalidDesignation(
                    "a v3 add names a watchman, its credential and its scope",
                ));
            }
        }
        Some(DesignateAction::End) => {
            if watchman.is_none() || credential.is_some() || scope.is_some() {
                return Err(LedgerError::InvalidDesignation(
                    "a v3 end names only the watchman it ends",
                ));
            }
        }
        None if scope.is_some() => {
            return Err(LedgerError::InvalidDesignation("only a v3 add has a scope"));
        }
        None => {}
    }
    if let Some(scope) = scope
        && !is_scope(scope)
    {
        return Err(LedgerError::InvalidDesignation(
            "scope: all, team:<team> or machine:<credential>, each name 1 to 64 letters, digits, \
             '-', '_', '.' or '@'",
        ));
    }
    // A credential goes in the signed statement, so it's held to the same plain characters as
    // the watchman's name, and only a designation of a watchman is bound to one.
    if let Some(credential) = credential {
        let fits = !credential.is_empty()
            && credential.chars().count() <= MAX_WATCHMAN_CHARS
            && credential
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_.@".contains(c));
        if !fits {
            return Err(LedgerError::InvalidDesignation(
                "credential: 1 to 64 letters, digits, '-', '_', '.' or '@'",
            ));
        }
        if watchman.is_none() {
            return Err(LedgerError::InvalidDesignation(
                "an --end names no watchman, so it binds no credential",
            ));
        }
    }
    if let Some(name) = watchman {
        let fits = !name.is_empty()
            && name.chars().count() <= MAX_WATCHMAN_CHARS
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_.@".contains(c));
        if !fits || name == "none" {
            return Err(LedgerError::InvalidDesignation(
                "watchman: 1 to 64 letters, digits, '-', '_', '.' or '@', and not 'none'",
            ));
        }
    }
    if after_hash.len() != 64
        || !after_hash
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    {
        return Err(LedgerError::InvalidDesignation(
            "after_hash: 64 lowercase hex digits",
        ));
    }
    let fingerprint_ok = key_fingerprint.starts_with("SHA256:")
        && key_fingerprint.len() <= 100
        && key_fingerprint[7..]
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"+/=".contains(&b));
    if !fingerprint_ok {
        return Err(LedgerError::InvalidDesignation(
            "key_fingerprint: SHA256:<base64>",
        ));
    }
    if !signature.starts_with("-----BEGIN SSH SIGNATURE-----")
        || !signature
            .trim_end()
            .ends_with("-----END SSH SIGNATURE-----")
        || signature.chars().count() > MAX_SIGNATURE_CHARS
    {
        return Err(LedgerError::InvalidDesignation(
            "signature: an armoured SSH signature, at most 4096 characters",
        ));
    }
    Ok(())
}

fn check_secrets(record: &Record) -> Result<(), LedgerError> {
    fn walk(field: &str, value: &serde_json::Value) -> Result<(), LedgerError> {
        match value {
            serde_json::Value::String(text) => match crate::secrets::find(text) {
                Some(format) => Err(LedgerError::SecretLike {
                    field: field.to_owned(),
                    format: format.name(),
                }),
                None => Ok(()),
            },
            serde_json::Value::Array(items) => items.iter().try_for_each(|v| walk(field, v)),
            serde_json::Value::Object(map) => map.iter().try_for_each(|(k, v)| walk(k, v)),
            _ => Ok(()),
        }
    }
    walk("body", record.body())?;
    if let Some(name) = &record.source().declared_name {
        walk("declared name", &serde_json::Value::String(name.clone()))?;
    }
    Ok(())
}

/// Limits on text that teams write and others read (RAL-16). Names have to fit on a line.
fn check_limit(name: &'static str, value: &str) -> Result<(), LedgerError> {
    let limit = match name {
        "team" => MAX_TEAM_CHARS,
        "evidence" => MAX_EVIDENCE_CHARS,
        "title" => MAX_TITLE_CHARS,
        "answer" => MAX_ANSWER_CHARS,
        _ => MAX_NOTE_CHARS,
    };
    if value.chars().count() > limit {
        return Err(LedgerError::TooLong(name, limit));
    }
    if name == "team" && value.chars().any(char::is_control) {
        return Err(LedgerError::ControlCharacter(name));
    }
    Ok(())
}

/// Whether a story ID's number starts with a zero, other than the number 0 itself.
fn has_leading_zero(id: &str) -> bool {
    id.split_once('-')
        .is_some_and(|(_, number)| number.len() > 1 && number.starts_with('0'))
}

/// A full commit hash: 40 hex digits, or 64 for a SHA-256 repository. Short hashes are refused,
/// since one can come to name two commits.
fn is_commit(commit: &str) -> bool {
    is_full_commit(commit)
}

/// The one full-hash rule (0xF triage J10): a commit given in full, 40 hex digits (SHA-1) or 64
/// (SHA-256), either case. Every module that takes a full commit uses this, so none refuses what
/// another accepts. Commits are lowercased where they're stored.
pub fn is_full_commit(commit: &str) -> bool {
    matches!(commit.len(), 40 | 64) && commit.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The story that stands for a project's roadmap (RAL-129): number 0 of its prefix, such as
/// `ROO-0`. A team submits the roadmap as its evidence and a reader clears it with a verify, as
/// any story; unlike other stories, a cleared roadmap can be claimed again to revise it.
pub fn roadmap_story(prefix: &str) -> String {
    format!("{prefix}-0")
}

/// Whether `id` is a project's roadmap story, `<PREFIX>-0` (RAL-129).
pub fn is_roadmap_story(id: &str) -> bool {
    is_story_id(id) && id.rsplit_once('-').is_some_and(|(_, number)| number == "0")
}

fn is_story_id(id: &str) -> bool {
    id.len() <= MAX_STORY_ID_BYTES
        && id.split_once('-').is_some_and(|(prefix, number)| {
            !prefix.is_empty()
                && prefix.chars().all(|c| c.is_ascii_uppercase())
                && !number.is_empty()
                && number.chars().all(|c| c.is_ascii_digit())
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const STORY: &str = "RAL-3";
    const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";
    const OTHER_COMMIT: &str = "fedcba9876543210fedcba9876543210fedcba98";

    fn record(kind: Kind, name: &str, body: serde_json::Value) -> Record {
        let source = Source {
            credential: "a1".into(),
            declared_name: Some(name.into()),
            request: None,
        };
        Record::new(kind, source, 1_000, body).unwrap()
    }

    fn team(body: serde_json::Value) -> Record {
        record(Kind::Declared, "alice", body)
    }

    fn verifier(body: serde_json::Value) -> Record {
        record(Kind::Verified, "watch", body)
    }

    fn ready() -> Record {
        team(json!({"change": "ready", "story": STORY}))
    }

    fn claim() -> Record {
        team(json!({"change": "claim", "story": STORY, "team": "rally"}))
    }

    fn release() -> Record {
        team(json!({"change": "release", "story": STORY, "team": "rally"}))
    }

    fn submit() -> Record {
        team(json!({"change": "submit", "story": STORY, "team": "rally", "evidence": "abc123"}))
    }

    fn verify() -> Record {
        verifier(json!({
            "change": "verify", "story": STORY, "note": "read the diff", "commit": COMMIT
        }))
    }

    fn send_back() -> Record {
        verifier(json!({"change": "send_back", "story": STORY, "note": "no test"}))
    }

    fn ledger_with(records: &[Record]) -> Ledger {
        Ledger::replay(records).unwrap()
    }

    fn apply_next(ledger: &mut Ledger, record: &Record) -> Result<(), LedgerError> {
        ledger.apply(ledger.last_seq() + 1, record)
    }

    fn state(ledger: &Ledger) -> State {
        ledger.story(STORY).unwrap().state
    }

    fn part_submit(k: u32, evidence: &str) -> Record {
        team(
            json!({"change": "submit", "story": STORY, "team": "rally", "evidence": evidence,
                    "part": k, "of": 3}),
        )
    }

    fn part_read(change: &str, k: u32, commit: &str) -> Record {
        verifier(
            json!({"change": change, "story": STORY, "note": "read it", "commit": commit,
                        "part": k}),
        )
    }

    fn part_error(result: Result<(), LedgerError>) -> String {
        match result {
            Err(LedgerError::Part { why, .. }) => why,
            other => panic!("expected a part error, got {other:?}"),
        }
    }

    /// RAL-123: MAR-10's case. A part's verifier adds a commit it also read, such as a head that took
    /// a merge of main, while the part is Verified and the story itself is still claimed. Nobody else
    /// can, a later read of the part clears it, and `rally gate`'s part commits include it.
    #[test]
    fn a_parts_verifier_adds_an_also_read_while_the_story_is_still_claimed() {
        let ev = |c: &str| format!("Castor-o7/rally@{c}");
        let mut ledger = ledger_with(&[ready(), claim()]);
        push(&mut ledger, &part_submit(1, &ev(COMMIT)));
        push(&mut ledger, &part_read("verify", 1, COMMIT));
        let read = ledger.last_seq();
        assert_eq!(state(&ledger), State::Claimed);
        let also = |name: &str| {
            record(
                Kind::Declared,
                name,
                json!({"change": "annotate", "corrects": read, "team": "watchman",
                       "note": "re-read after main was merged in", "also_read": [OTHER_COMMIT]}),
            )
        };
        // Someone other than the part's verifier can't.
        let refused = apply_next(&mut ledger.clone(), &also("alice")).unwrap_err();
        assert!(
            refused.to_string().contains("only the verifier"),
            "{refused}"
        );
        // The verifier can, and the story stays claimed.
        push(&mut ledger, &also("watch"));
        let story = ledger.story(STORY).unwrap();
        assert_eq!(story.state, State::Claimed);
        assert_eq!(story.parts[&1].also_read, [OTHER_COMMIT.to_owned()]);
        let list = crate::views::stories(&ledger, None, &crate::views::Page::default()).unwrap();
        assert_eq!(
            list["stories"][STORY]["part_commits"],
            json!([COMMIT, OTHER_COMMIT])
        );
        // A part that isn't Verified takes none: sent back, then resubmitted, its old read is gone.
        let mut sent = ledger_with(&[ready(), claim()]);
        push(&mut sent, &part_submit(2, &ev(COMMIT)));
        push(&mut sent, &part_read("send_back", 2, COMMIT));
        let back = sent.last_seq();
        let refused = apply_next(
            &mut sent,
            &record(
                Kind::Declared,
                "watch",
                json!({"change": "annotate", "corrects": back, "team": "watchman",
                       "note": "n", "also_read": [OTHER_COMMIT]}),
            ),
        )
        .unwrap_err();
        assert!(refused.to_string().contains("also-read"), "{refused}");
    }

    /// RAL-79: DSM-37's case. Each part is submitted and read as it lands while the story stays
    /// claimed; the final close waits for every part, then marks the story Verified.
    /// RAL-141: with every part verified and no close submitted, a verify, send-back or read of the
    /// merged commit is refused saying the close is next and whose move it is; once the close is
    /// submitted, the verify goes through as before.
    #[test]
    fn a_parts_story_with_every_part_verified_says_the_close_is_next() {
        let ev = |c: &str| format!("Castor-o7/rally@{c}");
        let two_parts = |k: u32, evidence: &str| {
            team(
                json!({"change": "submit", "story": STORY, "team": "rally", "evidence": evidence,
                        "part": k, "of": 2}),
            )
        };
        let mut ledger = ledger_with(&[ready(), claim()]);
        push(&mut ledger, &two_parts(1, &ev(COMMIT)));
        push(&mut ledger, &part_read("verify", 1, COMMIT));
        assert!(
            !ledger.story(STORY).unwrap().close_due(),
            "part 2 still missing"
        );
        push(&mut ledger, &two_parts(2, &ev(OTHER_COMMIT)));
        push(&mut ledger, &part_read("verify", 2, OTHER_COMMIT));
        let story = ledger.story(STORY).unwrap();
        assert_eq!(story.state, State::Claimed);
        assert!(story.close_due());
        for body in [
            json!({"change": "verify", "story": STORY, "note": "x", "commit": COMMIT}),
            json!({"change": "send_back", "story": STORY, "note": "x"}),
            json!({"change": "read_merged", "story": STORY, "note": "x", "commit": COMMIT}),
        ] {
            let refused = ledger.check(ledger.last_seq() + 1, &verifier(body.clone()));
            assert!(
                matches!(&refused, Err(LedgerError::CloseNeeded { team: Some(t), .. }) if t == "rally"),
                "{body}: {refused:?}"
            );
            assert!(
                refused
                    .unwrap_err()
                    .to_string()
                    .contains("rally submit RAL-3 --team rally")
            );
        }
        // A merge in between changes nothing: it's a fact about the repository.
        push(
            &mut ledger,
            &team(json!({"change": "merge", "story": STORY, "commit": COMMIT})),
        );
        assert!(ledger.story(STORY).unwrap().close_due());
        // The holding team's close, then the verify, as docs/parts.md says.
        push(&mut ledger, &submit());
        assert!(!ledger.story(STORY).unwrap().close_due());
        push(&mut ledger, &verify());
        assert_eq!(state(&ledger), State::Verified);
    }

    #[test]
    fn each_part_is_read_as_it_lands_and_the_close_waits_for_them_all() {
        let ev = |c: &str| format!("Castor-o7/rally@{c}");
        let mut ledger = ledger_with(&[ready(), claim()]);
        push(&mut ledger, &part_submit(1, &ev(COMMIT)));
        assert_eq!(state(&ledger), State::Claimed);
        let story = ledger.story(STORY).unwrap();
        assert_eq!(story.parts[&1].state, State::InReview);
        assert_eq!((story.parts_verified(), story.parts_total()), (0, 3));
        // The submitter can't read their own part.
        let own = record(
            Kind::Verified,
            "alice",
            json!({"change": "verify", "story": STORY,
                         "note": "mine", "commit": COMMIT, "part": 1}),
        );
        assert!(matches!(
            ledger.check(ledger.last_seq() + 1, &own),
            Err(LedgerError::SelfVerification { .. })
        ));
        push(&mut ledger, &part_read("verify", 1, COMMIT));
        push(&mut ledger, &part_submit(2, &ev(OTHER_COMMIT)));
        push(&mut ledger, &part_read("send_back", 2, OTHER_COMMIT));
        let story = ledger.story(STORY).unwrap();
        assert_eq!(story.parts[&1].verified_commit.as_deref(), Some(COMMIT));
        assert_eq!(story.parts[&2].state, State::SentBack);
        // A sent-back part is resubmitted under the same claim; a verified one can't be.
        push(&mut ledger, &part_submit(2, &ev(OTHER_COMMIT)));
        assert!(
            part_error(ledger.check(ledger.last_seq() + 1, &part_submit(1, &ev(COMMIT))))
                .contains("verified")
        );
        assert!(
            part_error(ledger.check(ledger.last_seq() + 1, &part_submit(2, &ev(COMMIT))))
                .contains("amend")
        );
        // The final submit puts the story in review; its verify waits for part 2.
        push(&mut ledger, &submit());
        assert_eq!(
            ledger.check(ledger.last_seq() + 1, &verify()),
            Err(LedgerError::PartsOpen {
                story: STORY.into(),
                parts: vec![2],
                missing: vec![3],
            })
        );
        // A part can't be submitted once the story is in review.
        assert!(
            part_error(ledger.check(ledger.last_seq() + 1, &part_submit(3, &ev(COMMIT))))
                .contains("InReview")
        );
        push(&mut ledger, &part_read("verify", 2, OTHER_COMMIT));
        // Part 3 was declared and never submitted, so the close still waits.
        assert_eq!(
            ledger.check(ledger.last_seq() + 1, &verify()),
            Err(LedgerError::PartsOpen {
                story: STORY.into(),
                parts: vec![],
                missing: vec![3],
            })
        );
        // The team says the story ended at two parts, by amending the close; it can't say one.
        let close_of = |n: u32| {
            team(json!({"change": "submit", "story": STORY, "team": "rally",
                        "evidence": "abc123", "amend": true, "of": n}))
        };
        assert!(matches!(
            ledger.check(ledger.last_seq() + 1, &close_of(1)),
            Err(LedgerError::InvalidChange(why)) if why.contains("highest submitted")
        ));
        push(&mut ledger, &close_of(2));
        push(&mut ledger, &verify());
        assert_eq!(state(&ledger), State::Verified);
        assert_eq!(ledger.story(STORY).unwrap().parts_verified(), 2);
        assert_eq!(ledger.story(STORY).unwrap().parts_total(), 2);
        // Replay gives the same parts.
        let again = ledger_with(&[
            ready(),
            claim(),
            part_submit(1, &ev(COMMIT)),
            part_read("verify", 1, COMMIT),
            part_submit(2, &ev(OTHER_COMMIT)),
            part_read("send_back", 2, OTHER_COMMIT),
            part_submit(2, &ev(OTHER_COMMIT)),
            submit(),
            part_read("verify", 2, OTHER_COMMIT),
            team(json!({"change": "submit", "story": STORY, "team": "rally",
                        "evidence": "abc123", "amend": true, "of": 2})),
            verify(),
        ]);
        assert_eq!(
            again.story(STORY).unwrap().parts,
            ledger.story(STORY).unwrap().parts
        );
        assert_eq!(state(&again), State::Verified);
    }

    /// RAL-79 with RAL-71: a part in review is amended by its submitter, and a read of it must then
    /// name the amended commit.
    #[test]
    fn a_part_is_amended_alone_and_its_read_must_name_the_amended_commit() {
        let ev = |c: &str| format!("Castor-o7/rally@{c}");
        let mut ledger = ledger_with(&[ready(), claim()]);
        push(&mut ledger, &part_submit(1, &ev(COMMIT)));
        let amend = |by: &str, evidence: &str| {
            record(
                Kind::Declared,
                by,
                json!({"change": "submit", "story": STORY, "team": "rally",
                   "evidence": evidence, "amend": true, "part": 1}),
            )
        };
        assert!(
            part_error(ledger.check(ledger.last_seq() + 1, &amend("alice", &ev(COMMIT))))
                .contains("nothing")
        );
        assert!(
            part_error(ledger.check(ledger.last_seq() + 1, &amend("bob", &ev(OTHER_COMMIT))))
                .contains("alice")
        );
        // Part 2 was never submitted, so it can't be amended.
        let two = record(
            Kind::Declared,
            "alice",
            json!({"change": "submit", "story": STORY,
                         "team": "rally", "evidence": ev(COMMIT), "amend": true, "part": 2}),
        );
        assert!(part_error(ledger.check(ledger.last_seq() + 1, &two)).contains("in review"));
        push(&mut ledger, &amend("alice", &ev(OTHER_COMMIT)));
        // After a restart, the amended part is the submission Rally checks.
        let jobs = crate::evidence::unchecked(&ledger);
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].evidence, ev(OTHER_COMMIT));
        assert!(
            part_error(ledger.check(ledger.last_seq() + 1, &part_read("verify", 1, COMMIT)))
                .contains("amended")
        );
        push(&mut ledger, &part_read("verify", 1, OTHER_COMMIT));
        assert_eq!(
            ledger.story(STORY).unwrap().parts[&1].state,
            State::Verified
        );
        // The story's own submission is untouched: a story-level amend is still refused.
        assert!(matches!(
            ledger.check(ledger.last_seq() + 1, &amend_story()),
            Err(LedgerError::NotInReview { .. })
        ));
    }

    fn amend_story() -> Record {
        team(
            json!({"change": "submit", "story": STORY, "team": "rally", "evidence": "x",
                    "amend": true}),
        )
    }

    #[test]
    fn parts_and_their_total_are_capped_and_the_total_never_drops_a_part() {
        let mut ledger = ledger_with(&[ready(), claim()]);
        let with = |k: u32, of: Option<u32>| {
            let mut body = json!({"change": "submit", "story": STORY, "team": "rally",
                                  "evidence": "e", "part": k});
            if let Some(n) = of {
                body["of"] = json!(n);
            }
            team(body)
        };
        let next = ledger.last_seq() + 1;
        assert!(part_error(ledger.check(next, &with(MAX_PARTS + 1, None))).contains("1 to 64"));
        assert!(part_error(ledger.check(next, &with(1, Some(MAX_PARTS + 1)))).contains("1 to 64"));
        push(&mut ledger, &with(3, None));
        // A later part can't declare a total below a part already submitted.
        assert!(
            part_error(ledger.check(ledger.last_seq() + 1, &with(1, Some(2))))
                .contains("below part 3")
        );
        // `of` on a story with no parts is refused: there's nothing for it to count.
        let mut plain = ledger_with(&[ready(), claim()]);
        let of = team(json!({"change": "submit", "story": STORY, "team": "rally",
                             "evidence": "e", "of": 2}));
        assert!(matches!(
            plain.check(plain.last_seq() + 1, &of),
            Err(LedgerError::InvalidChange(why)) if why.contains("give --part")
        ));
        push(&mut plain, &submit());
        assert_eq!(state(&plain), State::InReview);
    }

    #[test]
    fn parts_are_numbered_from_one_and_need_the_claim() {
        let mut ledger = ledger_with(&[ready()]);
        assert!(
            part_error(ledger.check(ledger.last_seq() + 1, &part_submit(1, "e"))).contains("Ready")
        );
        push(&mut ledger, &claim());
        assert!(
            part_error(ledger.check(ledger.last_seq() + 1, &part_submit(0, "e")))
                .contains("from 1")
        );
        assert!(
            part_error(ledger.check(ledger.last_seq() + 1, &part_submit(4, "e"))).contains("--of")
        );
        assert!(
            part_error(ledger.check(ledger.last_seq() + 1, &part_read("verify", 1, COMMIT)))
                .contains("hasn't")
        );
    }

    /// RAL-72: a submit with no claim in force says to claim first, with the command; a submit
    /// from review says to amend instead (RAL-71).
    #[test]
    fn a_submit_without_a_claim_says_to_claim_first() {
        let mut ledger = ledger_with(&[ready(), claim(), submit()]);
        assert_eq!(
            apply_next(&mut ledger, &submit()),
            Err(LedgerError::AlreadyInReview(STORY.into()))
        );
        apply_next(&mut ledger, &send_back()).unwrap();
        let lapsed = apply_next(&mut ledger, &submit()).unwrap_err();
        assert_eq!(
            lapsed,
            LedgerError::ClaimLapsed {
                story: STORY.into(),
                from: State::SentBack
            }
        );
        let text = lapsed.to_string();
        assert!(text.contains("re-claim first"), "{text}");
        assert!(
            text.contains(&format!("rally claim {STORY} --team")),
            "{text}"
        );
        // Re-claiming lets it be submitted again.
        apply_next(&mut ledger, &claim()).unwrap();
        apply_next(&mut ledger, &submit()).unwrap();

        let mut released = ledger_with(&[ready(), claim(), release()]);
        let text = apply_next(&mut released, &submit())
            .unwrap_err()
            .to_string();
        assert!(text.contains("claim it first"), "{text}");
    }

    /// RAL-72: a refused story ID says what the form is and how to get a new number.
    #[test]
    fn a_refused_story_id_explains_the_form() {
        let ledger = Ledger::default();
        for id in ["DSM-45b", "DSM-045", "dsm-45", "DSM"] {
            // A leading zero is refused for new records only, by check.
            let refused = ledger
                .check(1, &team(json!({"change": "ready", "story": id})))
                .unwrap_err();
            assert_eq!(refused, LedgerError::InvalidStoryId(id.into()));
            let text = refused.to_string();
            assert!(
                text.contains("capital letters, a hyphen, then a number"),
                "{text}"
            );
            assert!(text.contains("rally new-story"), "{text}");
        }
    }

    #[test]
    fn standing_records_are_declared_checked_by_kind_and_end_once() {
        let rec = |kind: Kind, body: serde_json::Value| {
            let source = crate::record::Source {
                credential: "a1".into(),
                // An observed record names no one.
                declared_name: (kind != Kind::Observed).then(|| "r".into()),
                request: None,
            };
            Record::new(kind, source, 1_000, body).unwrap()
        };
        let grant = json!({"change": "standing", "standing": "grant", "team": "rally",
                           "scope": "merge", "note": "yes", "given": {"from": "direct"}});
        let mut ledger = Ledger::default();
        // Only declared: a grant can't be written as verified or observed.
        for kind in [Kind::Verified, Kind::Observed] {
            assert!(matches!(
                ledger.clone().apply(1, &rec(kind, grant.clone())),
                Err(LedgerError::WrongKind { .. })
            ));
        }
        ledger.apply(1, &rec(Kind::Declared, grant)).unwrap();
        let standing = &ledger.standings()[&1];
        assert_eq!(standing.standing, StandingKind::Grant);
        assert_eq!(standing.given, Some(Answer::Direct));

        // Each kind carries what it needs, and nothing that belongs to another.
        let refused = [
            json!({"change": "standing", "standing": "hold", "team": "rally", "note": "n"}),
            json!({"change": "standing", "standing": "grant", "team": "rally", "note": "n",
                   "given": {"from": "direct"}}),
            json!({"change": "standing", "standing": "grant", "team": "rally", "note": "n",
                   "scope": "s"}),
            json!({"change": "standing", "standing": "grant", "team": "rally", "note": "n",
                   "scope": "s", "given": {"from": "relayed", "by": " "}}),
            json!({"change": "standing", "standing": "condition", "team": "rally", "note": "n",
                   "releases": "r"}),
            json!({"change": "standing", "standing": "hold", "team": "rally", "note": "n",
                   "releases": "r", "scope": "s"}),
            json!({"change": "standing", "standing": "hold", "team": "rally", "note": " ",
                   "releases": "r"}),
        ];
        for body in refused {
            assert!(
                ledger.check(2, &rec(Kind::Declared, body.clone())).is_err(),
                "{body}"
            );
        }

        let end = json!({"change": "end_standing", "standing": 1, "note": "withdrawn"});
        ledger.check(2, &rec(Kind::Declared, end.clone())).unwrap();
        ledger.apply(2, &rec(Kind::Declared, end.clone())).unwrap();
        assert!(ledger.standings()[&1].ended.is_some());
        assert_eq!(
            ledger.check(3, &rec(Kind::Declared, end)),
            Err(LedgerError::InvalidStandingTarget(1))
        );
    }

    /// A record Rally writes itself: observed, with no declared name.
    fn by_rally_itself(body: serde_json::Value) -> Record {
        let source = Source {
            credential: "rally".into(),
            declared_name: None,
            request: None,
        };
        Record::new(Kind::Observed, source, 1_000, body).unwrap()
    }

    /// RAL-146: any team raises an operator item; it's one line, names a real story if it names
    /// one, takes no team called operator and nothing that looks like a secret, and is declared,
    /// or observed when Rally files it.
    #[test]
    fn an_operator_item_is_raised_as_declared_and_checked() {
        let item = json!({"change": "operator_item", "item": "action", "urgent": true,
                          "team": "ral", "note": "rotate the token",
                          "holds_up": {"story": "RAL-5"}, "ask": "sudo install ..."});
        let mut ledger = Ledger::default();
        ledger.apply(1, &team(item.clone())).unwrap();
        let raised = &ledger.operator_items()[&1];
        assert!(raised.urgent);
        assert_eq!(raised.item, ItemKind::Action);
        assert_eq!(raised.holds_up, Some(HoldsUp::Story("RAL-5".into())));
        assert!(raised.closed.is_none());
        // Rally's own observation is taken too; a verified item isn't.
        let notice = json!({"change": "operator_item", "item": "notice", "team": "rally",
                            "note": "the token expires in 6 days", "holds_up": "service"});
        assert!(ledger.check(2, &by_rally_itself(notice.clone())).is_ok());
        assert!(ledger.check(2, &verifier(notice)).is_err());
        for body in [
            json!({"change": "operator_item", "item": "action", "team": "ral", "note": "two\nlines"}),
            json!({"change": "operator_item", "item": "action", "team": "ral", "note": "x",
                   "ask": "a\nb"}),
            json!({"change": "operator_item", "item": "action", "team": "ral", "note": "x",
                   "ask": " "}),
            json!({"change": "operator_item", "item": "action", "team": "ral", "note": " "}),
            json!({"change": "operator_item", "item": "action", "team": "operator", "note": "x"}),
            json!({"change": "operator_item", "item": "action", "team": "ral", "note": "x",
                   "holds_up": {"story": "not a story"}}),
            json!({"change": "operator_item", "item": "chore", "team": "ral", "note": "x"}),
            json!({"change": "operator_item", "item": "action", "team": "ral",
                   "note": format!("the new token is ghp_{}", "a".repeat(36))}),
        ] {
            assert!(ledger.check(2, &team(body.clone())).is_err(), "{body}");
        }
    }

    /// RAL-146: the operator ticks an item off once, saying where; Rally closes one it filed,
    /// observed, saying nowhere; and nothing else closes.
    #[test]
    fn an_operator_item_is_ticked_off_once() {
        let item = json!({"change": "operator_item", "item": "notice", "team": "ral",
                          "note": "fyi"});
        let mut ledger = Ledger::default();
        ledger.apply(1, &team(item.clone())).unwrap();
        ledger.apply(2, &team(item)).unwrap();
        let tick = json!({"change": "close_item", "item": 1, "note": "ticked in the viewer",
                          "via": "viewer"});
        ledger
            .apply(3, &record(Kind::Declared, "operator", tick.clone()))
            .unwrap();
        let closed = &ledger.operator_items()[&1];
        assert_eq!(closed.closed_via, Some(CloseVia::Viewer));
        assert_eq!(closed.closed.as_ref().unwrap().source.credential, "a1");
        assert_eq!(
            ledger.check(4, &team(tick)),
            Err(LedgerError::InvalidItemTarget(1)),
            "only once"
        );
        let by_rally = json!({"change": "close_item", "item": 2, "note": "the check passed"});
        assert!(ledger.check(4, &by_rally_itself(by_rally.clone())).is_ok());
        let ticked_by_rally = json!({"change": "close_item", "item": 2, "note": "x",
                                     "via": "terminal"});
        assert!(ledger.check(4, &by_rally_itself(ticked_by_rally)).is_err());
        assert!(ledger.check(4, &verifier(by_rally)).is_err());
        // A blocker or a missing record isn't an item.
        let elsewhere = json!({"change": "close_item", "item": 9, "note": "x"});
        assert_eq!(
            ledger.check(4, &team(elsewhere)),
            Err(LedgerError::InvalidItemTarget(9))
        );
    }

    /// RAL-284: the person's answer closes an item or a question; other words later correct it, and
    /// the same words again are refused, naming the answer they repeat.
    #[test]
    fn an_answer_closes_what_it_answers_and_a_later_one_corrects_it() {
        let answer = |item: u64, text: &str| {
            let body = json!({"change": "answer", "item": item, "text": text, "via": "dashboard"});
            record(Kind::Declared, "operator", body)
        };
        let mut ledger = Ledger::default();
        for body in [
            json!({"change": "operator_item", "item": "action", "team": "ral", "note": "which?"}),
            json!({"change": "block", "team": "ral", "on_team": "operator", "note": "may we?"}),
            json!({"change": "block", "team": "ral", "on_team": "mus", "note": "theirs"}),
            json!({"change": "operator_item", "item": "notice", "team": "ral", "note": "fyi"}),
            json!({"change": "close_item", "item": 4, "note": "seen", "via": "terminal"}),
        ] {
            let seq = ledger.last_seq() + 1;
            ledger.apply(seq, &team(body)).unwrap();
        }
        ledger.apply(6, &answer(1, "the blue one")).unwrap();
        ledger.apply(7, &answer(2, "yes")).unwrap();
        let question = &ledger.blockers()[&2];
        let closed = question.closed.as_ref().unwrap();
        assert_eq!((closed.seq, closed.note.as_str()), (7, "yes"));
        assert_eq!(closed.answer, Some(Answer::Direct));

        assert_eq!(
            ledger.check(8, &answer(1, " the blue one\n")),
            Err(LedgerError::AlreadyAnswered(6))
        );
        ledger.apply(8, &answer(1, "the green one")).unwrap();
        let item = &ledger.operator_items()[&1];
        assert_eq!(item.closed.as_ref().unwrap().note, "the green one");
        let given: Vec<_> = item.answers.iter().map(|a| (a.seq, &*a.text)).collect();
        assert_eq!(given, [(6, "the blue one"), (8, "the green one")]);

        // Another team's blocker, an item ticked off, and a record that's neither.
        for item in [3, 4, 6, 99] {
            let refused = ledger.check(9, &answer(item, "yes"));
            assert_eq!(refused, Err(LedgerError::InvalidItemTarget(item)));
        }
        assert!(ledger.check(9, &answer(2, " ")).is_err());
        assert!(ledger.check(9, &answer(2, &"x".repeat(2_001))).is_err());
        assert!(
            ledger
                .check(9, &answer(2, &format!("ghp_{}", "a".repeat(36))))
                .is_err()
        );
        let verified = json!({"change": "answer", "item": 2, "text": "no", "via": "dashboard"});
        assert!(ledger.check(9, &verifier(verified)).is_err());
    }

    /// RAL-108: while a rally is open, the ledger keeps who recorded under which team, so a
    /// session restarted under a new nickname can be tied to the one the rally listed.
    #[test]
    fn an_open_rally_keeps_who_recorded_for_each_team() {
        let as_name = |name: &str, body: serde_json::Value| record(Kind::Declared, name, body);
        let state = |team: &str| json!({"change": "team_state", "team": team, "status": "working"});
        let mut ledger = Ledger::default();
        // Before it opens: not kept.
        ledger
            .apply(1, &as_name("early", state("watchman")))
            .unwrap();
        let open = json!({"change": "open_rally", "name": "x", "projects": ["RAL"],
                          "teams": ["frank-crocodile"]});
        ledger.apply(2, &as_name("josh", open)).unwrap();
        ledger
            .apply(3, &as_name("Frank-Crocodile ", state("Watchman")))
            .unwrap();
        ledger
            .apply(4, &as_name("mellow-weevil", state("watchman")))
            .unwrap();
        ledger
            .apply(5, &as_name("mellow-weevil", state("watchman")))
            .unwrap();
        // A record that names no team adds nothing.
        ledger.apply(6, &ready()).unwrap();
        let close = json!({"change": "close_rally", "note": "done"});
        ledger.apply(7, &as_name("josh", close)).unwrap();
        // After it closes: not kept.
        ledger
            .apply(8, &as_name("late", state("watchman")))
            .unwrap();
        let rally = &ledger.rallies()[0];
        let names: Vec<&str> = rally.recorded_as["watchman"]
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(names, ["frank-crocodile", "mellow-weevil"]);
        assert_eq!(rally.recorded_as.len(), 1);
        let mellow = &rally.recorded_as["watchman"]["mellow-weevil"];
        assert_eq!((mellow.first, mellow.last), (4, 5));
        assert_eq!(mellow.credentials.iter().collect::<Vec<_>>(), ["a1"]);
    }

    /// RAL-110: a session is added to or removed from the open rally, and only an open one; an
    /// add may confirm a restart, a removal can't, and nobody succeeds themselves.
    #[test]
    fn a_session_is_added_to_or_removed_from_the_open_rally() {
        let session = |body: serde_json::Value| record(Kind::Declared, "josh", body);
        let add = json!({"change": "rally_session", "session": " Mellow-Weevil ",
                         "succeeds": "Frank-Crocodile", "note": "restarted"});
        let mut ledger = Ledger::default();
        assert_eq!(
            ledger.check(1, &session(add.clone())),
            Err(LedgerError::NoRallyOpen)
        );
        let open = json!({"change": "open_rally", "name": "x", "projects": ["RAL"],
                          "teams": ["frank-crocodile"]});
        ledger.apply(1, &session(open)).unwrap();
        for body in [
            json!({"change": "rally_session", "session": "a", "remove": true, "succeeds": "b",
                   "note": "x"}),
            json!({"change": "rally_session", "session": "a", "succeeds": " A ", "note": "x"}),
            json!({"change": "rally_session", "session": "a", "succeeds": " ", "note": "x"}),
            json!({"change": "rally_session", "session": " ", "note": "x"}),
            json!({"change": "rally_session", "session": "a", "note": " "}),
        ] {
            assert!(ledger.check(2, &session(body.clone())).is_err(), "{body}");
        }
        assert!(
            ledger
                .check(2, &record(Kind::Verified, "josh", add.clone()))
                .is_err(),
            "declared only"
        );
        ledger.apply(2, &session(add)).unwrap();
        let remove = json!({"change": "rally_session", "session": "cobalt-glen", "remove": true,
                            "note": "not in this rally"});
        ledger.apply(3, &session(remove)).unwrap();
        let rally = ledger.open_rally().unwrap();
        assert_eq!(rally.sessions.len(), 2);
        assert_eq!(rally.sessions[0].session, "mellow-weevil");
        assert_eq!(
            rally.sessions[0].succeeds.as_deref(),
            Some("frank-crocodile")
        );
        assert!(!rally.sessions[0].remove);
        assert!(rally.sessions[1].remove);
        // Kept with the rally when it closes.
        let close = json!({"change": "close_rally", "note": "done"});
        ledger.apply(4, &session(close)).unwrap();
        assert_eq!(ledger.rallies()[0].sessions.len(), 2);
    }

    /// RAL-212: legs are added to, retitled in or removed from the open rally, and only an open
    /// one; a story says the leg it serves, only one the open rally has, and the newest says.
    #[test]
    fn a_rally_has_legs_and_a_story_serves_one() {
        let by = |body: serde_json::Value| record(Kind::Declared, "lucid-stag", body);
        let leg = |id: &str, title: &str| json!({"change": "rally_leg", "leg": id, "title": title, "note": "a goal"});
        let serve = |story: &str, id: &str| json!({"change": "story_leg", "story": story, "leg": id, "team": "jade-blenny"});
        let mut ledger = Ledger::default();
        assert_eq!(
            ledger.check(1, &by(leg("1", "How hard"))),
            Err(LedgerError::NoRallyOpen)
        );
        ledger
            .apply(
                1,
                &by(json!({"change": "open_rally", "name": "0xE", "projects": ["RAL"]})),
            )
            .unwrap();
        for bad in [
            leg("", "x"),
            leg("a b", "x"),
            leg(&"1".repeat(17), "x"),
            leg("1", " "),
            json!({"change": "rally_leg", "leg": "1", "title": "x", "remove": true, "note": "x"}),
            json!({"change": "rally_leg", "leg": "1", "title": "x", "note": " "}),
            json!({"change": "rally_leg", "leg": "1", "title": "x", "note": "x", "extra": 1}),
        ] {
            assert!(ledger.check(2, &by(bad.clone())).is_err(), "{bad}");
        }
        assert!(
            ledger
                .check(2, &record(Kind::Verified, "lucid-stag", leg("1", "x")))
                .is_err(),
            "declared only"
        );
        ledger.apply(2, &by(leg("1", "How hard"))).unwrap();
        ledger.apply(3, &by(leg("2", "Why"))).unwrap();
        ledger.apply(4, &by(leg("3", "Honest at scale"))).unwrap();
        ledger
            .apply(5, &by(leg("2", "Why, the constellation")))
            .unwrap();
        let removed = json!({"change": "rally_leg", "leg": "3", "remove": true, "note": "later"});
        ledger.apply(6, &by(removed.clone())).unwrap();
        assert!(ledger.check(7, &by(removed)).is_err(), "no leg 3 now");
        let legs: Vec<(&str, &str)> = ledger
            .open_rally()
            .unwrap()
            .legs
            .iter()
            .map(|l| (l.leg.as_str(), l.title.as_str()))
            .collect();
        assert_eq!(legs, [("1", "How hard"), ("2", "Why, the constellation")]);

        ledger
            .apply(
                7,
                &by(json!({"change": "new_story", "story": "RAL-1", "title": "t"})),
            )
            .unwrap();
        assert!(
            ledger.check(8, &by(serve("RAL-1", "3"))).is_err(),
            "not a leg it has"
        );
        assert!(
            ledger.check(8, &by(serve("RAL-9", "1"))).is_err(),
            "no such story"
        );
        let anon = json!({"change": "story_leg", "story": "RAL-1", "leg": "1", "team": " "});
        assert!(ledger.check(8, &by(anon)).is_err(), "someone says so");
        ledger.apply(8, &by(serve("RAL-1", "1"))).unwrap();
        ledger.apply(9, &by(serve("RAL-1", "2"))).unwrap();
        let story = ledger.story("RAL-1").unwrap();
        assert_eq!(story.leg.as_deref(), Some("2"), "the newest says");
        assert_eq!(story.state, State::Ready, "it changes nothing else");
        ledger.apply(10, &by(serve("RAL-1", ""))).unwrap();
        assert_eq!(ledger.story("RAL-1").unwrap().leg, None, "cleared");
        // Kept with the rally when it closes.
        ledger
            .apply(11, &by(json!({"change": "close_rally", "note": "done"})))
            .unwrap();
        assert_eq!(ledger.rallies()[0].legs.len(), 2);
        assert!(
            ledger.check(12, &by(serve("RAL-1", "1"))).is_err(),
            "no rally open"
        );
        assert!(
            ledger.check(12, &by(serve("RAL-1", ""))).is_ok(),
            "clearing needs none"
        );
    }

    /// RAL-214: a story whose work was dropped is withdrawn from any state, to dropped, which is
    /// terminal, or to ready, with no team holding it; the claim, assignment and asked-for reads
    /// end, and the history and merge stay. A dead end names withdraw as its exit.
    #[test]
    fn a_dropped_story_is_withdrawn_from_any_state() {
        let by = |body: serde_json::Value| record(Kind::Declared, "lucid-stag", body);
        let withdraw = |to: &str| json!({"change": "withdraw", "story": "RAL-1", "to": to, "note": "dropped by Josh"});
        let mut ledger = Ledger::default();
        let mut seq = 0;
        let mut apply = |ledger: &mut Ledger, record: Record| {
            seq += 1;
            ledger.apply(seq, &record).map(|()| seq)
        };
        apply(
            &mut ledger,
            team(json!({"change": "ready", "story": "RAL-1"})),
        )
        .unwrap();
        apply(
            &mut ledger,
            team(json!({"change": "claim", "story": "RAL-1", "team": "alice"})),
        )
        .unwrap();
        let submit =
            json!({"change": "submit", "story": "RAL-1", "team": "alice", "evidence": "abc"});
        apply(&mut ledger, team(submit)).unwrap();
        let commit = "a".repeat(40);
        apply(&mut ledger, by(json!({"change": "request_read", "story": "RAL-1", "commit": commit, "note": "read"}))).unwrap();
        apply(
            &mut ledger,
            by(json!({"change": "assign", "story": "RAL-1", "team": "alice", "note": "yours"})),
        )
        .unwrap();
        apply(
            &mut ledger,
            by(json!({"change": "merge", "story": "RAL-1", "commit": commit})),
        )
        .unwrap();

        // In review, the team can't release it, and the refusal names the exit.
        let release = json!({"change": "release", "story": "RAL-1", "team": "alice"});
        let refused = ledger
            .check(ledger.last_seq() + 1, &team(release))
            .unwrap_err()
            .to_string();
        assert!(refused.contains("rally withdraw RAL-1"), "{refused}");

        for bad in [
            withdraw("claimed"),
            withdraw("verified"),
            json!({"change": "withdraw", "story": "RAL-1", "to": "dropped", "note": " "}),
            json!({"change": "withdraw", "story": "RAL-1", "to": "dropped", "note": "x", "extra": 1}),
            json!({"change": "withdraw", "story": "RAL-9", "to": "dropped", "note": "x"}),
        ] {
            assert!(
                ledger
                    .check(ledger.last_seq() + 1, &by(bad.clone()))
                    .is_err(),
                "{bad}"
            );
        }
        assert!(
            ledger
                .check(
                    ledger.last_seq() + 1,
                    &record(Kind::Verified, "lucid-stag", withdraw("dropped"))
                )
                .is_err(),
            "declared only"
        );

        apply(&mut ledger, by(withdraw("dropped"))).unwrap();
        let story = ledger.story("RAL-1").unwrap();
        assert_eq!(story.state, State::Dropped);
        assert_eq!(story.team, None);
        assert_eq!(story.submitted_by, None);
        assert!(story.requested_reads.is_empty());
        assert!(story.assigned.is_none());
        assert_eq!(
            story.merged_commit.as_deref(),
            Some(commit.as_str()),
            "the merge stays"
        );
        assert!(
            ledger
                .check(ledger.last_seq() + 1, &by(withdraw("dropped")))
                .is_err(),
            "already dropped"
        );

        // Terminal: nobody claims or submits it, and the refusals say how it reopens.
        let claim = json!({"change": "claim", "story": "RAL-1", "team": "bob"});
        let refused = ledger
            .check(ledger.last_seq() + 1, &team(claim.clone()))
            .unwrap_err()
            .to_string();
        assert!(refused.contains("--ready"), "{refused}");
        let submit =
            json!({"change": "submit", "story": "RAL-1", "team": "alice", "evidence": "abc"});
        let refused = ledger
            .check(ledger.last_seq() + 1, &team(submit))
            .unwrap_err()
            .to_string();
        assert!(refused.contains("withdrawn as dropped"), "{refused}");

        // Reopened as ready, anyone can claim it.
        apply(&mut ledger, by(withdraw("ready"))).unwrap();
        assert_eq!(ledger.story("RAL-1").unwrap().state, State::Ready);
        assert!(
            ledger
                .check(ledger.last_seq() + 1, &by(withdraw("ready")))
                .is_err(),
            "already ready"
        );
        apply(&mut ledger, team(claim)).unwrap();
        assert_eq!(ledger.story("RAL-1").unwrap().team.as_deref(), Some("bob"));

        // From verified, the verification goes with it.
        let mut ledger2 = Ledger::default();
        ledger2
            .apply(1, &team(json!({"change": "ready", "story": "RAL-1"})))
            .unwrap();
        ledger2
            .apply(
                2,
                &team(json!({"change": "claim", "story": "RAL-1", "team": "alice"})),
            )
            .unwrap();
        ledger2.apply(3, &team(json!({"change": "submit", "story": "RAL-1", "team": "alice", "evidence": "abc"}))).unwrap();
        ledger2
            .apply(
                4,
                &verifier(
                    json!({"change": "verify", "story": "RAL-1", "note": "ok", "commit": commit}),
                ),
            )
            .unwrap();
        ledger2.apply(5, &by(withdraw("dropped"))).unwrap();
        let story = ledger2.story("RAL-1").unwrap();
        assert_eq!(story.verified_commit, None);
        assert_eq!(story.history.len(), 5, "the history stays");
    }

    /// RAL-215: a team records its own claims, releases, submits, shelves and state; another name
    /// is refused unless the record says it's on the team's behalf, or the open rally confirms the
    /// name as a restart of the team's session. Other changes, and observed records, are left alone.
    #[test]
    fn a_name_records_only_for_its_own_team_or_says_on_behalf() {
        let as_ = |name: &str, body: serde_json::Value| record(Kind::Declared, name, body);
        let claim = json!({"change": "claim", "story": "RAL-1", "team": "jade-blenny"});
        let mut ledger = Ledger::default();
        ledger
            .apply(1, &as_("x", json!({"change": "ready", "story": "RAL-1"})))
            .unwrap();

        assert_eq!(
            ledger.check_own_team(&as_("jade-blenny", claim.clone())),
            Ok(())
        );
        assert_eq!(
            ledger.check_own_team(&as_(" Jade-Blenny ", claim.clone())),
            Ok(()),
            "folded"
        );
        let refused = ledger
            .check_own_team(&as_("lucid-stag", claim.clone()))
            .unwrap_err();
        assert_eq!(
            refused,
            LedgerError::NotOwnTeam {
                name: "lucid-stag".into(),
                team: "jade-blenny".into()
            }
        );
        assert!(refused.to_string().contains("--on-behalf"), "{refused}");
        for body in [
            json!({"change": "release", "story": "RAL-1", "team": "jade-blenny"}),
            json!({"change": "submit", "story": "RAL-1", "team": "jade-blenny", "evidence": "e"}),
            json!({"change": "shelve", "blocker": 1, "team": "jade-blenny", "window_ms": 1}),
            json!({"change": "team_state", "team": "jade-blenny", "status": "working"}),
            json!({"change": "backfill", "entered_at_ms": 1, "entered_by": "lucid-stag", "entry": claim}),
        ] {
            assert!(
                ledger
                    .check_own_team(&as_("lucid-stag", body.clone()))
                    .is_err(),
                "{body}"
            );
            let mut said = body.clone();
            match said.get_mut("entry") {
                Some(entry) => entry["on_behalf"] = json!(true),
                None => said["on_behalf"] = json!(true),
            }
            assert_eq!(
                ledger.check_own_team(&as_("lucid-stag", said.clone())),
                Ok(()),
                "{said}"
            );
        }
        // A backfill is checked as whoever entered it.
        let entered = json!({"change": "backfill", "entered_at_ms": 1, "entered_by": "jade-blenny", "entry": claim});
        assert_eq!(ledger.check_own_team(&as_("lucid-stag", entered)), Ok(()));
        // Other changes name other teams on purpose.
        let assign =
            json!({"change": "assign", "story": "RAL-1", "team": "jade-blenny", "note": "yours"});
        assert_eq!(ledger.check_own_team(&as_("lucid-stag", assign)), Ok(()));
        let observed = Record::new(
            Kind::Observed,
            Source {
                credential: "a1".into(),
                declared_name: None,
                request: None,
            },
            1_000,
            json!({"change": "team_state", "team": "jade-blenny", "status": "working"}),
        )
        .unwrap();
        assert_eq!(
            ledger.check_own_team(&observed),
            Ok(()),
            "no name to compare"
        );

        // A restart the open rally confirms records as the team it succeeds, through a chain.
        let by = |body: serde_json::Value| as_("lucid-stag", body);
        ledger
            .apply(
                2,
                &by(json!({"change": "open_rally", "name": "0xF", "projects": ["RAL"]})),
            )
            .unwrap();
        ledger.apply(3, &by(json!({"change": "rally_session", "session": "brave-otter", "succeeds": "jade-blenny", "note": "restarted"}))).unwrap();
        ledger.apply(4, &by(json!({"change": "rally_session", "session": "calm-heron", "succeeds": "brave-otter", "note": "again"}))).unwrap();
        assert_eq!(
            ledger.check_own_team(&as_("brave-otter", claim.clone())),
            Ok(())
        );
        assert_eq!(
            ledger.check_own_team(&as_("Calm-Heron", claim.clone())),
            Ok(())
        );
        let unconfirmed = json!({"change": "claim", "story": "RAL-1", "team": "brave-otter"});
        assert!(
            ledger
                .check_own_team(&as_("jade-blenny", unconfirmed))
                .is_err(),
            "a restart doesn't run backwards"
        );
    }

    /// RAL-262: the team holding a story records its merge, as today; another name is refused,
    /// with the --on-behalf hint, unless it says it's on the team's behalf (kept in the record) or
    /// the open rally confirms it as the team's restart. A story nobody holds is anyone's to
    /// merge, and a merge recorded on behalf is read-merged as any other.
    #[test]
    fn a_merge_is_the_holding_team_s_or_says_on_behalf() {
        let as_ = |name: &str, body: serde_json::Value| record(Kind::Declared, name, body);
        let merge = json!({"change": "merge", "story": STORY, "commit": OTHER_COMMIT});
        let mut ledger = ledger_with(&[ready(), claim(), submit(), verify()]);
        assert_eq!(ledger.story(STORY).unwrap().team.as_deref(), Some("rally"));

        // The holding team, as today.
        assert_eq!(ledger.check_own_team(&as_("rally", merge.clone())), Ok(()));
        assert_eq!(
            ledger.check_own_team(&as_(" Rally ", merge.clone())),
            Ok(()),
            "folded"
        );

        // Anyone else is refused, and told the flag.
        let refused = ledger
            .check_own_team(&as_("magenta-wrasse", merge.clone()))
            .unwrap_err();
        assert_eq!(
            refused,
            LedgerError::NotOwnMerge {
                name: "magenta-wrasse".into(),
                team: "rally".into(),
                story: STORY.into(),
            }
        );
        assert_eq!(refused.status(), 403);
        let said = refused.to_string();
        assert!(said.contains("add --on-behalf"), "{said}");
        assert!(
            said.contains(STORY) && said.contains("team rally holds"),
            "{said}"
        );

        // With the flag it's taken, and the record keeps it.
        let mut on_behalf = merge.clone();
        on_behalf["on_behalf"] = json!(true);
        let recorded = as_("magenta-wrasse", on_behalf);
        assert_eq!(ledger.check_own_team(&recorded), Ok(()));
        apply_next(&mut ledger, &recorded).unwrap();
        let story = ledger.story(STORY).unwrap();
        assert_eq!(story.merged_commit.as_deref(), Some(OTHER_COMMIT));
        assert_eq!(
            story.history.last().unwrap().change,
            Change::Merge {
                story: STORY.into(),
                commit: OTHER_COMMIT.into(),
                unconfirmed: false,
                not_on: None,
                on_behalf: true,
            }
        );
        // Without the flag, the record says nothing of it, as before.
        assert!(!serde_json::to_string(&merge).unwrap().contains("on_behalf"));

        // Then the watchman's read of that merged commit works as for any merge.
        let read = record(
            Kind::Verified,
            "watch",
            json!({"change": "read_merged", "story": STORY, "commit": OTHER_COMMIT,
                   "note": "a merge of main since", "team": "watchman"}),
        );
        apply_next(&mut ledger, &read).unwrap();

        // A story nobody holds, or one the ledger hasn't got, is anyone's to merge.
        let unheld = ledger_with(&[ready()]);
        assert_eq!(
            unheld.check_own_team(&as_("magenta-wrasse", merge.clone())),
            Ok(())
        );
        let other = json!({"change": "merge", "story": "RAL-99", "commit": OTHER_COMMIT});
        assert_eq!(ledger.check_own_team(&as_("magenta-wrasse", other)), Ok(()));

        // The team's confirmed restart records as the team.
        let by = |body: serde_json::Value| as_("lucid-stag", body);
        let mut ledger = ledger_with(&[ready(), claim(), submit(), verify()]);
        apply_next(
            &mut ledger,
            &by(json!({"change": "open_rally", "name": "0xF", "projects": ["RAL"]})),
        )
        .unwrap();
        apply_next(&mut ledger, &by(json!({"change": "rally_session", "session": "magenta-wrasse", "succeeds": "rally", "note": "restarted"}))).unwrap();
        assert_eq!(ledger.check_own_team(&as_("magenta-wrasse", merge)), Ok(()));
    }

    /// RAL-135: a project is added to or removed from the open rally, and only an open one; the
    /// rally's projects change from that record, what it opened with is kept, and so is each change.
    #[test]
    fn a_project_is_added_to_or_removed_from_the_open_rally() {
        let by = |body: serde_json::Value| record(Kind::Declared, "mellow-weevil", body);
        let add = |p: &str| json!({"change": "rally_project", "project": p, "note": "joins"});
        let remove = |p: &str| json!({"change": "rally_project", "project": p, "remove": true, "note": "leaves"});
        let mut ledger = Ledger::default();
        assert_eq!(
            ledger.check(1, &by(add("RAL"))),
            Err(LedgerError::NoRallyOpen)
        );
        let open = json!({"change": "open_rally", "name": "0x7", "projects": ["MAR", "ROO"]});
        ledger.apply(1, &by(open)).unwrap();
        for bad in [
            add("MAR"),
            add("ral"),
            add(""),
            remove("CAT"),
            json!({"change": "rally_project", "project": "RAL", "note": " "}),
        ] {
            assert!(ledger.check(2, &by(bad.clone())).is_err(), "{bad}");
        }
        assert!(
            ledger
                .check(2, &record(Kind::Verified, "x", add("RAL")))
                .is_err(),
            "declared only"
        );
        ledger.apply(2, &by(add("RAL"))).unwrap();
        let rally = ledger.open_rally().unwrap();
        assert_eq!(rally.projects, ["MAR", "ROO", "RAL"]);
        assert_eq!(
            rally.opened_with.as_deref(),
            Some(&["MAR".to_owned(), "ROO".to_owned()][..])
        );
        ledger.apply(3, &by(remove("MAR"))).unwrap();
        ledger.apply(4, &by(remove("ROO"))).unwrap();
        // The last project can't be removed: that's closing the rally.
        assert!(ledger.check(5, &by(remove("RAL"))).is_err());
        let rally = ledger.open_rally().unwrap();
        assert_eq!(rally.projects, ["RAL"]);
        assert_eq!(rally.project_changes.len(), 3);
        assert_eq!(
            (
                rally.project_changes[0].seq,
                rally.project_changes[0].remove
            ),
            (2, false)
        );
        assert_eq!(rally.project_changes[1].project, "MAR");
        // Kept with the rally once it closes, and the same records rebuild the same state.
        ledger
            .apply(5, &by(json!({"change": "close_rally", "note": "done"})))
            .unwrap();
        assert_eq!(ledger.rallies()[0].project_changes.len(), 3);
        assert_eq!(
            ledger.check(6, &by(add("CAT"))),
            Err(LedgerError::NoRallyOpen)
        );
    }

    /// RAL-301: worked out as each close is applied, so nothing that comes after changes it.
    #[test]
    fn a_closed_rally_knows_what_was_planned_and_never_started() {
        let mut ledger = Ledger::default();
        let mut apply = |body: serde_json::Value| {
            let seq = ledger.last_seq() + 1;
            ledger.apply(seq, &team(body)).unwrap();
            ledger.rallies().to_vec()
        };
        let ready = |story: &str| json!({"change": "ready", "story": story});
        let claim = |story: &str| json!({"change": "claim", "story": story, "team": "rally"});
        let open = json!({"change": "open_rally", "name": "x", "projects": ["APP"]});
        let close = json!({"change": "close_rally", "note": "done"});
        for story in ["APP-1", "APP-2", "WEB-1"] {
            apply(ready(story));
        }
        let opened = apply(open.clone());
        assert!(opened[0].planned_not_started.is_empty(), "it's still open");
        let first = apply(close.clone())[0].clone();
        assert_eq!(first.planned_not_started, ["APP-1", "APP-2"]);

        // The next rally does one of them, takes on a new one, and leaves the other alone.
        apply(ready("APP-3"));
        apply(open.clone());
        apply(claim("APP-1"));
        apply(ready("APP-10"));
        apply(ready("APP-4"));
        let rallies = apply(close.clone());
        assert_eq!(rallies[0], first, "a later rally changes nothing");
        assert_eq!(rallies[1].planned_not_started, ["APP-3", "APP-4", "APP-10"]);

        // Everything started: nothing to say, and nothing in what's served.
        apply(open);
        for story in ["APP-2", "APP-3", "APP-4", "APP-10"] {
            apply(claim(story));
        }
        let last = apply(close)[2].clone();
        assert!(json!(last).get("planned_not_started").is_none(), "{last:?}");
    }

    #[test]
    fn a_rally_opens_once_closes_once_and_keeps_what_came_before() {
        let rec = |kind: Kind, body: serde_json::Value| {
            let source = crate::record::Source {
                credential: "a1".into(),
                declared_name: (kind != Kind::Observed).then(|| "r".into()),
                request: None,
            };
            Record::new(kind, source, 1_000, body).unwrap()
        };
        let mut ledger = Ledger::default();
        ledger.apply(1, &ready()).unwrap();
        let close = json!({"change": "close_rally", "note": "done"});
        assert_eq!(
            ledger.check(2, &rec(Kind::Declared, close.clone())),
            Err(LedgerError::NoRallyOpen)
        );
        // A rally names projects by story prefix, and has a name.
        for body in [
            json!({"change": "open_rally", "name": "x", "projects": []}),
            json!({"change": "open_rally", "name": "x", "projects": ["ral"]}),
            json!({"change": "open_rally", "name": "x", "projects": ["RAL-1"]}),
            json!({"change": "open_rally", "name": " ", "projects": ["RAL"]}),
            json!({"change": "open_rally", "name": "x", "projects": ["RAL", "RAL"]}),
            json!({"change": "open_rally", "name": "x", "projects": ["RAL"], "teams": [""]}),
            json!({"change": "open_rally", "name": "x", "projects": ["RAL"], "teams": ["a", " A"]}),
        ] {
            assert!(
                ledger.check(2, &rec(Kind::Declared, body.clone())).is_err(),
                "{body}"
            );
        }
        let open = json!({"change": "open_rally", "name": "Friday", "projects": ["MUS", "RAL"],
                          "teams": ["rally", "muster"]});
        assert!(
            ledger.check(2, &rec(Kind::Observed, open.clone())).is_err(),
            "declared only"
        );
        ledger.check(2, &rec(Kind::Declared, open.clone())).unwrap();
        ledger.apply(2, &rec(Kind::Declared, open.clone())).unwrap();
        let rally = ledger.open_rally().unwrap();
        assert_eq!((rally.seq, rally.name.as_str()), (2, "Friday"));
        assert_eq!(rally.projects, ["MUS", "RAL"]);
        assert_eq!(rally.teams, ["rally", "muster"]);
        assert_eq!(
            ledger.check(3, &rec(Kind::Declared, open.clone())),
            Err(LedgerError::RallyAlreadyOpen(2))
        );
        ledger
            .check(3, &rec(Kind::Declared, close.clone()))
            .unwrap();
        ledger
            .apply(3, &rec(Kind::Declared, close.clone()))
            .unwrap();
        assert!(ledger.open_rally().is_none());
        assert_eq!(ledger.rallies()[0].closed.as_ref().unwrap().seq, 3);
        assert!(
            ledger.story(STORY).is_some(),
            "nothing before a rally is removed"
        );
        assert_eq!(
            ledger.check(4, &rec(Kind::Declared, close)),
            Err(LedgerError::NoRallyOpen)
        );
        ledger.check(4, &rec(Kind::Declared, open)).unwrap();
    }

    #[test]
    fn a_rallys_events_are_declared_belong_to_it_and_stay_with_it() {
        let rec = |kind: Kind, body: serde_json::Value| {
            let source = crate::record::Source {
                credential: "a1".into(),
                declared_name: (kind != Kind::Observed).then(|| "r".into()),
                request: None,
            };
            Record::new(kind, source, 1_000, body).unwrap()
        };
        let event = |headline: &str| {
            json!({"change": "event", "headline": headline, "severity": "incident",
                   "backing": ["record 1", "Castor-o7/rally#170"]})
        };
        let mut ledger = Ledger::default();
        // No rally is open, so there's nothing for it to belong to.
        assert_eq!(
            ledger.check(1, &rec(Kind::Declared, event("x"))),
            Err(LedgerError::NoRallyOpen)
        );
        let open = json!({"change": "open_rally", "name": "first", "projects": ["RAL"]});
        ledger.apply(1, &rec(Kind::Declared, open.clone())).unwrap();
        // One line, with its severity, and at most a few backings, none blank; declared only.
        for body in [
            event(" "),
            event("two\nlines"),
            json!({"change": "event", "headline": "x", "severity": "dire"}),
            json!({"change": "event", "headline": "x"}),
            json!({"change": "event", "headline": "x", "severity": "notice", "backing": [" "]}),
            json!({"change": "event", "headline": "x", "severity": "notice", "backing": ["a\nb"]}),
            json!({"change": "event", "headline": "x", "severity": "notice",
                   "backing": vec!["r"; MAX_EVENT_BACKING + 1]}),
            json!({"change": "event", "headline": "x".repeat(MAX_TITLE_CHARS + 1),
                   "severity": "notice"}),
        ] {
            assert!(
                ledger.check(2, &rec(Kind::Declared, body.clone())).is_err(),
                "{body}"
            );
        }
        assert!(matches!(
            ledger.check(2, &rec(Kind::Verified, event("x"))),
            Err(LedgerError::WrongKind { .. })
        ));
        // An event with nothing backing it is still an event: it's declared, and says so.
        let bare = json!({"change": "event", "headline": "the tmpfs filled", "severity": "notice"});
        ledger.check(2, &rec(Kind::Declared, bare.clone())).unwrap();
        ledger.apply(2, &rec(Kind::Declared, bare)).unwrap();
        ledger
            .apply(3, &rec(Kind::Declared, event("a sha that didn't exist")))
            .unwrap();
        let events = &ledger.open_rally().unwrap().events;
        assert_eq!(events.len(), 2);
        assert_eq!((events[0].seq, events[0].severity), (2, Severity::Notice));
        assert!(events[0].backing.is_empty());
        assert_eq!(events[0].kind, Kind::Declared);
        assert_eq!(events[1].backing, ["record 1", "Castor-o7/rally#170"]);

        // Closed, the rally keeps its events, and the next rally starts with none.
        let close = json!({"change": "close_rally", "note": "done"});
        ledger.apply(4, &rec(Kind::Declared, close)).unwrap();
        assert_eq!(
            ledger.check(5, &rec(Kind::Declared, event("late"))),
            Err(LedgerError::NoRallyOpen)
        );
        ledger.apply(5, &rec(Kind::Declared, open)).unwrap();
        assert!(ledger.open_rally().unwrap().events.is_empty());
        ledger
            .apply(6, &rec(Kind::Declared, event("second's")))
            .unwrap();
        assert_eq!(ledger.rallies()[0].events.len(), 2);
        assert_eq!(ledger.rallies()[1].events.len(), 1);
        assert_eq!(ledger.rallies()[1].events[0].headline, "second's");
    }

    #[test]
    fn follows_the_normal_path() {
        let ledger = ledger_with(&[ready(), claim(), submit(), verify()]);
        let story = ledger.story(STORY).unwrap();
        assert_eq!(story.state, State::Verified);
        assert_eq!(story.team.as_deref(), Some("rally"));
        assert_eq!(story.history.len(), 4);
    }

    fn also_read(credential: &str, name: &str, corrects: u64, commit: &str) -> Record {
        let source = Source {
            credential: credential.into(),
            declared_name: Some(name.into()),
            request: None,
        };
        let body = json!({"change": "annotate", "corrects": corrects, "team": "watchman",
                          "note": "also read #123's head", "also_read": [commit]});
        Record::new(Kind::Declared, source, 1_000, body).unwrap()
    }

    /// RAL-67: the verifier adds a commit read to their own verification in force, and only they
    /// can; a new verdict drops what was added.
    #[test]
    fn a_verifier_adds_commits_read_to_their_own_verification() {
        let base = [ready(), claim(), submit(), verify()];
        // The verifier, same credential and name: added, and shown with the story.
        let mut records = base.to_vec();
        records.push(also_read("a1", "Watch", 4, OTHER_COMMIT));
        let ledger = ledger_with(&records);
        let story = ledger.story(STORY).unwrap();
        assert_eq!(story.also_read, [OTHER_COMMIT]);
        assert_eq!(story.verified_commit.as_deref(), Some(COMMIT));

        let refused = |record: Record| {
            let ledger = ledger_with(&base);
            ledger.check(5, &record).unwrap_err().to_string()
        };
        // Another credential, though it declares the verifier's name.
        assert!(
            refused(also_read("murph", "watch", 4, OTHER_COMMIT)).contains("only the verifier")
        );
        // The same credential under another name.
        assert!(refused(also_read("a1", "alice", 4, OTHER_COMMIT)).contains("only the verifier"));
        // A record that isn't the verification.
        assert!(refused(also_read("a1", "watch", 3, OTHER_COMMIT)).contains("in force"));
        // A short hash.
        assert!(refused(also_read("a1", "watch", 4, "abc1234")).contains("full hash"));

        // Sent back and verified again: the first verification is no longer in force, and what
        // was added to it is dropped.
        let mut again = records.clone();
        let correct = json!({"change": "correct", "story": STORY, "corrects": 4,
                             "note": "re-read", "state": "sent_back"});
        again.push(verifier(correct));
        let ledger = ledger_with(&again);
        assert!(ledger.story(STORY).unwrap().also_read.is_empty());
        assert!(
            ledger
                .check(7, &also_read("a1", "watch", 4, COMMIT))
                .is_err()
        );
    }

    #[test]
    fn a_verification_records_the_commit_it_read() {
        let ledger = ledger_with(&[ready(), claim(), submit(), verify()]);
        let story = ledger.story(STORY).unwrap();
        assert_eq!(story.verified_commit.as_deref(), Some(COMMIT));
        assert_eq!(story.merged_commit, None);
        assert_eq!(story.commit_mismatch(), None);
    }

    #[test]
    fn a_new_verification_without_a_commit_is_refused_but_an_old_one_replays() {
        let old = verifier(json!({"change": "verify", "story": STORY, "note": "read the diff"}));
        let ledger = ledger_with(&[ready(), claim(), submit()]);
        assert_eq!(
            ledger.check(ledger.last_seq() + 1, &old),
            Err(LedgerError::MissingCommit)
        );
        // Written before RAL-31, so it's in the ledger and still replays.
        let replayed = ledger_with(&[ready(), claim(), submit(), old]);
        let story = replayed.story(STORY).unwrap();
        assert_eq!(story.state, State::Verified);
        assert_eq!(story.verified_commit, None);
    }

    #[test]
    fn a_commit_must_be_a_full_hash() {
        for bad in [
            "abc123",
            "",
            " ",
            &COMMIT[..39],
            &format!("{COMMIT}0"),
            &format!("g{}", &COMMIT[1..]),
        ] {
            let mut ledger = ledger_with(&[ready(), claim(), submit()]);
            let short = verifier(json!({
                "change": "verify", "story": STORY, "note": "fine", "commit": bad
            }));
            assert_eq!(
                apply_next(&mut ledger, &short),
                Err(LedgerError::InvalidCommit),
                "{bad:?}"
            );
            let merge = team(json!({"change": "merge", "story": STORY, "commit": bad}));
            assert_eq!(
                apply_next(&mut ledger, &merge),
                Err(LedgerError::InvalidCommit),
                "{bad:?}"
            );
            assert_eq!(state(&ledger), State::InReview);
        }
        // Upper case and a SHA-256 hash are hashes too.
        for good in [COMMIT.to_uppercase(), "ab".repeat(32)] {
            let mut ledger = ledger_with(&[ready()]);
            let merge = team(json!({"change": "merge", "story": STORY, "commit": good}));
            assert!(apply_next(&mut ledger, &merge).is_ok());
        }
    }

    #[test]
    fn a_merge_is_recorded_in_any_state_and_changes_none() {
        let paths: [&[Record]; 5] = [
            &[ready()],
            &[ready(), claim()],
            &[ready(), claim(), submit()],
            &[ready(), claim(), submit(), verify()],
            &[ready(), claim(), submit(), send_back()],
        ];
        for path in paths {
            let mut ledger = ledger_with(path);
            let before = ledger.story(STORY).unwrap().clone();
            let merge = team(json!({"change": "merge", "story": STORY, "commit": OTHER_COMMIT}));
            apply_next(&mut ledger, &merge).unwrap();
            let after = ledger.story(STORY).unwrap();
            assert_eq!(after.state, before.state);
            assert_eq!(after.team, before.team);
            assert_eq!(after.submitted_by, before.submitted_by);
            assert_eq!(after.verified_commit, before.verified_commit);
            assert_eq!(after.merged_commit.as_deref(), Some(OTHER_COMMIT));
            assert_eq!(after.history.len(), before.history.len() + 1);
            // The record says who recorded the merge, never who merged.
            let entry = after.history.last().unwrap();
            assert_eq!(entry.kind, Kind::Declared);
            assert_eq!(
                entry.change,
                Change::Merge {
                    story: STORY.into(),
                    commit: OTHER_COMMIT.into(),
                    unconfirmed: false,
                    not_on: None,
                    on_behalf: false,
                }
            );
        }
    }

    #[test]
    fn a_merge_needs_a_declared_record() {
        let mut ledger = ledger_with(&[ready()]);
        let merge = verifier(json!({"change": "merge", "story": STORY, "commit": COMMIT}));
        assert!(matches!(
            apply_next(&mut ledger, &merge),
            Err(LedgerError::WrongKind { .. })
        ));
    }

    #[test]
    fn a_merged_commit_that_differs_from_the_verified_one_is_observed() {
        let merge =
            |commit: &str| team(json!({"change": "merge", "story": STORY, "commit": commit}));
        // Merged before verification, as catapp#78 was: nothing to compare yet.
        let mut ledger = ledger_with(&[ready(), claim(), submit(), merge(OTHER_COMMIT)]);
        assert_eq!(ledger.story(STORY).unwrap().commit_mismatch(), None);
        apply_next(&mut ledger, &verify()).unwrap();
        assert_eq!(
            ledger.story(STORY).unwrap().commit_mismatch(),
            Some((COMMIT, OTHER_COMMIT))
        );
        // A later merge of the verified commit, in either case, clears it.
        apply_next(&mut ledger, &merge(&COMMIT.to_uppercase())).unwrap();
        assert_eq!(ledger.story(STORY).unwrap().commit_mismatch(), None);
        // Sending the story back and verifying another commit compares that one.
        let ledger = ledger_with(&[
            ready(),
            claim(),
            submit(),
            send_back(),
            merge(COMMIT),
            claim(),
            submit(),
        ]);
        assert_eq!(ledger.story(STORY).unwrap().commit_mismatch(), None);
    }

    #[test]
    fn a_correction_into_verified_names_its_commit_and_leaving_drops_it() {
        let correction = |state: &str, commit: Option<&str>| {
            let mut body = json!({
                "change": "correct", "story": STORY, "corrects": 4, "note": "x", "state": state
            });
            if let Some(commit) = commit {
                body["commit"] = json!(commit);
            }
            verifier(body)
        };
        let mut ledger = ledger_with(&[ready(), claim(), submit(), verify()]);
        apply_next(&mut ledger, &correction("in_review", None)).unwrap();
        assert_eq!(ledger.story(STORY).unwrap().verified_commit, None);
        assert_eq!(
            ledger.check(ledger.last_seq() + 1, &correction("verified", None)),
            Err(LedgerError::MissingCommit)
        );
        assert!(matches!(
            apply_next(&mut ledger, &correction("in_review", Some(OTHER_COMMIT))),
            Err(LedgerError::InvalidChange(_))
        ));
        apply_next(&mut ledger, &correction("verified", Some(OTHER_COMMIT))).unwrap();
        let story = ledger.story(STORY).unwrap();
        assert_eq!(story.state, State::Verified);
        assert_eq!(story.verified_commit.as_deref(), Some(OTHER_COMMIT));
    }

    fn request_read() -> Record {
        team(json!({
            "change": "request_read", "story": STORY, "commit": COMMIT, "note": "read before merge"
        }))
    }

    fn withdraw_as(name: &str, kind: Kind, request: u64) -> Record {
        record(
            kind,
            name,
            json!({"change": "withdraw_read", "story": STORY, "request": request, "note": "no need"}),
        )
    }

    #[test]
    fn a_requested_read_is_open_until_a_read_answers_it() {
        // Asked for while still Claimed, before the submission.
        let mut ledger = ledger_with(&[ready(), claim(), request_read()]);
        let story = ledger.story(STORY).unwrap();
        assert_eq!(story.state, State::Claimed);
        let read = &story.requested_reads[0];
        assert_eq!(
            (read.seq, read.commit.as_str(), read.requested_by.as_str()),
            (3, COMMIT, "alice")
        );
        assert_eq!(read.merged_before_read, None);
        apply_next(&mut ledger, &submit()).unwrap();
        assert_eq!(ledger.story(STORY).unwrap().requested_reads.len(), 1);
        apply_next(&mut ledger, &verify()).unwrap();
        assert!(ledger.story(STORY).unwrap().requested_reads.is_empty());
        // A send-back is a read too.
        let ledger = ledger_with(&[ready(), claim(), submit(), request_read(), send_back()]);
        assert!(ledger.story(STORY).unwrap().requested_reads.is_empty());
        // So is a verifier's correction into a verifier's state.
        let mut ledger = ledger_with(&[ready(), claim(), submit(), verify(), request_read()]);
        let correction = verifier(json!({
            "change": "correct", "story": STORY, "corrects": 4, "note": "x", "state": "sent_back"
        }));
        apply_next(&mut ledger, &correction).unwrap();
        assert!(ledger.story(STORY).unwrap().requested_reads.is_empty());
    }

    #[test]
    fn a_requested_read_is_withdrawn_by_its_requester_or_a_verifier() {
        let mut ledger = ledger_with(&[ready(), claim(), request_read()]);
        assert!(matches!(
            apply_next(&mut ledger, &withdraw_as("bob", Kind::Declared, 3)),
            Err(LedgerError::NotTheRequester { .. })
        ));
        assert!(matches!(
            apply_next(&mut ledger, &withdraw_as("alice", Kind::Declared, 2)),
            Err(LedgerError::InvalidRequestTarget { request: 2, .. })
        ));
        assert_eq!(ledger.story(STORY).unwrap().requested_reads.len(), 1);
        apply_next(&mut ledger, &withdraw_as(" Alice ", Kind::Declared, 3)).unwrap();
        assert!(ledger.story(STORY).unwrap().requested_reads.is_empty());
        // Withdrawn once; a second withdrawal has nothing to name.
        assert!(matches!(
            apply_next(&mut ledger, &withdraw_as("alice", Kind::Declared, 3)),
            Err(LedgerError::InvalidRequestTarget { request: 3, .. })
        ));
        let mut ledger = ledger_with(&[ready(), claim(), request_read()]);
        apply_next(&mut ledger, &withdraw_as("watch", Kind::Verified, 3)).unwrap();
        assert!(ledger.story(STORY).unwrap().requested_reads.is_empty());
    }

    #[test]
    fn a_merge_while_a_read_is_open_is_marked_on_the_request() {
        let merge = team(json!({"change": "merge", "story": STORY, "commit": OTHER_COMMIT}));
        let mut ledger = ledger_with(&[ready(), claim(), submit(), request_read(), merge]);
        let story = ledger.story(STORY).unwrap();
        assert_eq!(story.state, State::InReview);
        assert_eq!(
            story.requested_reads[0].merged_before_read.as_deref(),
            Some(OTHER_COMMIT)
        );
        apply_next(&mut ledger, &verify()).unwrap();
        let story = ledger.story(STORY).unwrap();
        assert!(story.requested_reads.is_empty());
        assert_eq!(story.commit_mismatch(), Some((COMMIT, OTHER_COMMIT)));
    }

    /// RAL-106: a story already Verified can't be verified again, so an also-read, or a read of
    /// the merged commit, answers an open request for a commit it now covers; a merge doesn't
    /// flag a request the verification already covers.
    #[test]
    fn an_also_read_answers_the_request_it_covers() {
        const THIRD: &str = "1111111111111111111111111111111111111111";
        let ask = |commit: &str| {
            team(json!({"change": "request_read", "story": STORY, "commit": commit, "note": "fmt"}))
        };
        let merge =
            |commit: &str| team(json!({"change": "merge", "story": STORY, "commit": commit}));
        // Requests at 5 (OTHER_COMMIT) and 6 (THIRD); the also-read covers only the first.
        let mut ledger = ledger_with(&[
            ready(),
            claim(),
            submit(),
            verify(),
            ask(OTHER_COMMIT),
            ask(THIRD),
        ]);
        apply_next(&mut ledger, &also_read("a1", "Watch", 4, OTHER_COMMIT)).unwrap();
        let story = ledger.story(STORY).unwrap();
        assert_eq!(story.requested_reads.len(), 1);
        assert_eq!(story.requested_reads[0].commit, THIRD);
        // A merge flags what's still unread, and nothing the verification covers.
        let ledger = ledger_with(&[
            ready(),
            claim(),
            submit(),
            verify(),
            ask(COMMIT),
            ask(THIRD),
            merge(COMMIT),
        ]);
        let story = ledger.story(STORY).unwrap();
        assert_eq!(story.requested_reads.len(), 2);
        assert_eq!(story.requested_reads[0].merged_before_read, None);
        assert_eq!(
            story.requested_reads[1].merged_before_read.as_deref(),
            Some(COMMIT)
        );
        // A read of the merged commit beside the verification answers a request for it.
        let mut ledger = ledger_with(&[
            ready(),
            claim(),
            submit(),
            verify(),
            ask(OTHER_COMMIT),
            merge(OTHER_COMMIT),
        ]);
        let read = record(
            Kind::Verified,
            "watch",
            json!({"change": "read_merged", "story": STORY, "commit": OTHER_COMMIT,
                   "note": "only a merge of main since", "team": "watchman"}),
        );
        apply_next(&mut ledger, &read).unwrap();
        assert!(ledger.story(STORY).unwrap().requested_reads.is_empty());
        // Before a verdict, an open request is untouched: an also-read needs one in force.
        let ledger = ledger_with(&[ready(), claim(), submit(), request_read()]);
        assert_eq!(ledger.story(STORY).unwrap().requested_reads.len(), 1);
    }

    #[test]
    fn a_request_needs_a_declared_record_a_full_commit_and_a_note() {
        let mut ledger = ledger_with(&[ready()]);
        let short = team(json!({
            "change": "request_read", "story": STORY, "commit": "abc123", "note": "x"
        }));
        assert_eq!(
            apply_next(&mut ledger, &short),
            Err(LedgerError::InvalidCommit)
        );
        let silent = team(json!({
            "change": "request_read", "story": STORY, "commit": COMMIT, "note": " "
        }));
        assert_eq!(
            apply_next(&mut ledger, &silent),
            Err(LedgerError::EmptyField("note"))
        );
        let verified = verifier(json!({
            "change": "request_read", "story": STORY, "commit": COMMIT, "note": "x"
        }));
        assert!(matches!(
            apply_next(&mut ledger, &verified),
            Err(LedgerError::WrongKind { .. })
        ));
        assert!(ledger.story(STORY).unwrap().requested_reads.is_empty());
    }

    fn backfilled(
        kind: Kind,
        backfiller: &str,
        entered_by: &str,
        entered_at_ms: i64,
        entry: serde_json::Value,
    ) -> Record {
        record(
            kind,
            backfiller,
            json!({
                "change": "backfill", "entered_at_ms": entered_at_ms, "entered_by": entered_by,
                "entry": entry
            }),
        )
    }

    #[test]
    fn a_backfilled_entry_keeps_the_records_own_time_beside_when_it_was_entered() {
        // Records are made at 1_000; the fallback board entry was at 400, by bob, and the
        // watchman backfills it.
        let claim = json!({"change": "claim", "story": STORY, "team": "rally"});
        let entry = backfilled(Kind::Declared, "watch", "bob", 400, claim.clone());
        let ledger = ledger_with(&[ready(), entry]);
        let story = ledger.story(STORY).unwrap();
        assert_eq!(story.state, State::Claimed);
        let live = &story.history[0];
        let back = &story.history[1];
        assert_eq!(live.backfilled, None);
        assert_eq!(back.at_ms, 1_000, "the record's own time, not the entry's");
        assert_eq!(back.source.declared_name.as_deref(), Some("watch"));
        assert_eq!(
            back.backfilled,
            Some(Backfill {
                entered_at_ms: 400,
                entered_by: "bob".into()
            })
        );
        assert_eq!(
            back.change,
            serde_json::from_value::<Change>(claim).unwrap()
        );
        // A team's state the same way.
        let state = json!({"change": "team_state", "team": "rally", "status": "working"});
        let ledger = ledger_with(&[backfilled(Kind::Declared, "watch", "bob", 400, state)]);
        let team = &ledger.teams()["rally"].current;
        assert_eq!(team.at_ms, 1_000);
        assert_eq!(team.backfilled.as_ref().unwrap().entered_by, "bob");
    }

    #[test]
    fn a_backfilled_entry_cannot_pass_for_a_live_one() {
        let claim = json!({"change": "claim", "story": STORY, "team": "rally"});
        for (entered_at_ms, reason) in [
            (1_000, "not before"),
            (1_001, "after"),
            (0, "epoch"),
            (-5, "before epoch"),
        ] {
            let mut ledger = ledger_with(&[ready()]);
            let entry = backfilled(Kind::Declared, "watch", "bob", entered_at_ms, claim.clone());
            assert_eq!(
                apply_next(&mut ledger, &entry),
                Err(LedgerError::BackfillNotEarlier {
                    entered_at_ms,
                    at_ms: 1_000
                }),
                "{reason}"
            );
            assert_eq!(state(&ledger), State::Ready);
        }
        let mut ledger = ledger_with(&[ready()]);
        let nobody = backfilled(Kind::Declared, "watch", " ", 400, claim.clone());
        assert_eq!(
            apply_next(&mut ledger, &nobody),
            Err(LedgerError::EmptyField("entered_by"))
        );
        let control = backfilled(Kind::Declared, "watch", "bob\u{7}", 400, claim.clone());
        assert_eq!(
            ledger.check(ledger.last_seq() + 1, &control),
            Err(LedgerError::ControlCharacter("entered_by"))
        );
        let hidden = backfilled(Kind::Declared, "watch", "b\u{200b}ob", 400, claim.clone());
        assert_eq!(
            ledger.check(ledger.last_seq() + 1, &hidden),
            Err(LedgerError::InvisibleCharacter("entered_by"))
        );
        let inner = json!({
            "change": "backfill", "entered_at_ms": 300, "entered_by": "bob", "entry": claim
        });
        let nested = backfilled(Kind::Declared, "watch", "bob", 400, inner);
        assert!(matches!(
            apply_next(&mut ledger, &nested),
            Err(LedgerError::InvalidChange(_))
        ));
        // The entry itself is still checked: a bad change inside is refused the same way.
        let short = json!({"change": "merge", "story": STORY, "commit": "abc"});
        let bad = backfilled(Kind::Declared, "watch", "bob", 400, short);
        assert_eq!(
            apply_next(&mut ledger, &bad),
            Err(LedgerError::InvalidCommit)
        );
        assert_eq!(ledger.story(STORY).unwrap().history.len(), 1);
    }

    #[test]
    fn a_backfilled_entry_is_checked_as_whoever_entered_it() {
        let verify = json!({"change": "verify", "story": STORY, "note": "fine", "commit": COMMIT});
        // The watchman backfills a verification the submitter wrote on the board: refused, as it
        // would have been live.
        let mut ledger = ledger_with(&[ready(), claim(), submit()]);
        let own = backfilled(Kind::Verified, "watch", "alice", 400, verify.clone());
        assert!(matches!(
            apply_next(&mut ledger, &own),
            Err(LedgerError::SelfVerification { .. })
        ));
        // The submitter backfills the watchman's verification: allowed, and the verifier is the
        // watchman. The record's kind is still what the entry needs.
        let theirs = backfilled(Kind::Verified, "alice", "watch", 400, verify.clone());
        apply_next(&mut ledger, &theirs).unwrap();
        assert_eq!(state(&ledger), State::Verified);
        let declared = backfilled(Kind::Declared, "alice", "watch", 400, verify.clone());
        let mut ledger = ledger_with(&[ready(), claim(), submit()]);
        assert!(matches!(
            apply_next(&mut ledger, &declared),
            Err(LedgerError::WrongKind { .. })
        ));
        // A backfilled submission makes whoever entered it an author, and the new rules apply to
        // the entry: a backfilled verification names its commit.
        let submit = json!({"change": "submit", "story": STORY, "team": "rally", "evidence": "x"});
        let mut ledger = ledger_with(&[ready(), claim()]);
        apply_next(
            &mut ledger,
            &backfilled(Kind::Declared, "watch", "bob", 400, submit),
        )
        .unwrap();
        assert_eq!(
            ledger.story(STORY).unwrap().submitted_by.as_deref(),
            Some("bob")
        );
        assert!(matches!(
            apply_next(&mut ledger, &verify_as("bob")),
            Err(LedgerError::SelfVerification { .. })
        ));
        let no_commit = json!({"change": "verify", "story": STORY, "note": "fine"});
        let old = backfilled(Kind::Verified, "watch", "watch", 400, no_commit);
        assert_eq!(
            ledger.check(ledger.last_seq() + 1, &old),
            Err(LedgerError::MissingCommit)
        );
    }

    fn block(body: serde_json::Value) -> Record {
        let mut full = json!({"change": "block", "team": "rally", "note": "waiting"});
        full.as_object_mut()
            .unwrap()
            .extend(body.as_object().unwrap().clone());
        team(full)
    }

    /// A declared record from `alice` at a given time, for the operator's window (RAL-56).
    fn timed(at_ms: i64, body: serde_json::Value) -> Record {
        let source = Source {
            credential: "a1".into(),
            declared_name: Some("alice".into()),
            request: None,
        };
        Record::new(Kind::Declared, source, at_ms, body).unwrap()
    }

    const HOUR_MS: u64 = 3_600_000;

    /// A question to the operator about STORY, asked at 1,000 ms, as record 2.
    fn asked_operator() -> Vec<Record> {
        vec![
            ready(),
            timed(
                1_000,
                json!({
                    "change": "block", "team": "rally", "story": STORY, "on_team": "operator",
                    "note": "may Rally read the token file?"
                }),
            ),
        ]
    }

    fn shelve(at_ms: i64, blocker: u64, team: &str) -> Record {
        timed(
            at_ms,
            json!({"change": "shelve", "blocker": blocker, "team": team, "window_ms": HOUR_MS}),
        )
    }

    #[test]
    fn a_story_is_shelved_only_after_the_operators_window() {
        let ledger = ledger_with(&asked_operator());
        let early = shelve(1_000 + HOUR_MS as i64 - 1, 2, "rally");
        assert_eq!(
            ledger.check(3, &early),
            Err(LedgerError::InvalidShelf(
                2,
                "the operator's window hasn't passed since the question was asked"
            ))
        );
        let due = shelve(1_000 + HOUR_MS as i64, 2, "rally");
        let mut shelved = ledger.clone();
        shelved.apply(3, &due).unwrap();
        let shelf = shelved.blockers()[&2].shelves.last().unwrap();
        assert_eq!((shelf.seq, shelf.window_ms), (3, HOUR_MS));
        // Once is enough.
        assert_eq!(
            shelved.check(4, &shelve(9 * HOUR_MS as i64, 2, "rally")),
            Err(LedgerError::InvalidShelf(2, "it's already shelved"))
        );
        // The answer closes the question, and the shelf stays as history.
        let answer = timed(
            2 * HOUR_MS as i64,
            json!({"change": "unblock", "blocker": 2, "note": "yes", "answer": {"from": "direct"}}),
        );
        shelved.check(4, &answer).unwrap();
        shelved.apply(4, &answer).unwrap();
        let blocker = &shelved.blockers()[&2];
        assert!(blocker.closed.is_some() && !blocker.shelves.is_empty());
        assert_eq!(
            blocker.closed.as_ref().unwrap().answer,
            Some(Answer::Direct)
        );
    }

    #[test]
    fn only_the_waiting_team_shelves_an_open_question_to_the_operator() {
        let mut records = asked_operator();
        records.push(timed(
            1_000,
            json!({"change": "block", "team": "rally", "story": STORY, "on_team": "muster",
                   "note": "waiting on MUS-44"}),
        ));
        records.push(timed(
            1_000,
            json!({"change": "block", "team": "rally", "on_team": "operator", "note": "a login"}),
        ));
        let ledger = ledger_with(&records);
        let late = 1_000 + HOUR_MS as i64;
        for (blocker, team, why) in [
            (2, "muster", "another team is waiting on it"),
            (3, "rally", "it doesn't wait on the operator"),
            (4, "rally", "it blocks a team, not a story"),
        ] {
            assert_eq!(
                ledger.check(5, &shelve(late, blocker, team)),
                Err(LedgerError::InvalidShelf(blocker, why))
            );
        }
        assert_eq!(
            ledger.check(5, &shelve(late, 1, "rally")),
            Err(LedgerError::InvalidBlockerTarget(1))
        );
        let zero = timed(
            late,
            json!({"change": "shelve", "blocker": 2, "team": "rally", "window_ms": 0}),
        );
        assert_eq!(
            ledger.check(5, &zero),
            Err(LedgerError::InvalidShelf(
                2,
                "the window must be longer than nothing"
            ))
        );
    }

    #[test]
    fn closing_a_question_to_the_operator_says_where_the_answer_came_from() {
        let mut records = asked_operator();
        records.push(block(json!({"on_team": "muster"})));
        let ledger = ledger_with(&records);
        let close = |blocker: u64, answer: serde_json::Value| {
            let mut body = json!({"change": "unblock", "blocker": blocker, "note": "answered"});
            if !answer.is_null() {
                body["answer"] = answer;
            }
            timed(5_000, body)
        };
        assert!(matches!(
            ledger.check(4, &close(2, serde_json::Value::Null)),
            Err(LedgerError::AnswerSource(_))
        ));
        assert!(
            ledger
                .check(4, &close(2, json!({"from": "direct"})))
                .is_ok()
        );
        assert!(
            ledger
                .check(
                    4,
                    &close(2, json!({"from": "relayed", "by": "grand-photon"}))
                )
                .is_ok()
        );
        assert_eq!(
            ledger.check(4, &close(2, json!({"from": "relayed", "by": " "}))),
            Err(LedgerError::EmptyField("relayed by"))
        );
        assert!(
            ledger
                .check(4, &close(2, json!({"from": "rumour"})))
                .is_err()
        );
        // Another blocker's closing doesn't claim to be the operator's answer.
        assert!(matches!(
            ledger.check(4, &close(3, json!({"from": "direct"}))),
            Err(LedgerError::AnswerSource(_))
        ));
        assert!(ledger.check(4, &close(3, serde_json::Value::Null)).is_ok());
        // Written before RAL-56, a question to the operator closed without one still replays.
        records.push(close(2, serde_json::Value::Null));
        assert!(Ledger::replay(&records).is_ok());
    }

    /// Questions to the operator about RAL-2, RAL-3 and RAL-4, asked at 0, as records 1 to 3.
    fn three_questions() -> Vec<Record> {
        ["RAL-2", "RAL-3", "RAL-4"]
            .into_iter()
            .map(|story| {
                timed(
                    1,
                    json!({"change": "block", "team": "rally", "story": story,
                           "on_team": "operator", "note": "may we?"}),
                )
            })
            .collect()
    }

    fn away(at_ms: i64, ends_at_ms: i64, shelves: &[u64]) -> Record {
        let source = Source {
            credential: "rally".into(),
            declared_name: None,
            request: None,
        };
        let body = json!({"change": "operator_away", "entered_at_ms": at_ms,
                          "ends_at_ms": ends_at_ms, "shelves": shelves});
        Record::new(Kind::Observed, source, at_ms, body).unwrap()
    }

    fn answer(at_ms: i64, blocker: u64) -> Record {
        timed(
            at_ms,
            json!({"change": "unblock", "blocker": blocker, "note": "yes",
                   "answer": {"from": "direct"}}),
        )
    }

    fn push(ledger: &mut Ledger, record: &Record) {
        let seq = ledger.last_seq() + 1;
        ledger.check(seq, record).unwrap();
        ledger.apply(seq, record).unwrap();
    }

    const W: i64 = HOUR_MS as i64;

    #[test]
    fn the_operator_is_away_after_a_run_of_unanswered_shelves() {
        let mut ledger = ledger_with(&three_questions());
        push(&mut ledger, &shelve(1 + W, 1, "rally"));
        push(&mut ledger, &shelve(1 + W, 2, "rally"));
        assert_eq!(ledger.unanswered_shelves(1 + W), [4, 5]);
        // Not on the second: the run must be all the unanswered shelves, and the third isn't yet.
        assert_eq!(
            ledger.check(6, &away(2 * W, 3 * W, &[4, 5, 6])),
            Err(LedgerError::InvalidAway(
                "its shelves must be the run of unanswered shelves"
            ))
        );
        push(&mut ledger, &shelve(1 + W, 3, "rally"));
        assert_eq!(ledger.unanswered_shelves(1 + W), [4, 5, 6]);
        // Only Rally records it, as observed.
        let declared = timed(
            2 * W,
            json!({"change": "operator_away", "entered_at_ms": 2 * W, "ends_at_ms": 3 * W,
                   "shelves": [4, 5, 6]}),
        );
        assert!(matches!(
            ledger.check(7, &declared),
            Err(LedgerError::WrongKind { .. })
        ));
        push(&mut ledger, &away(2 * W, 3 * W, &[4, 5, 6]));
        let entered = ledger.operator_away().unwrap();
        assert_eq!((entered.seq, entered.shelves.clone()), (7, vec![4, 5, 6]));
        assert!(entered.active_at(3 * W - 1) && !entered.active_at(3 * W));
        // The run starts again, and a second away can't start inside the first.
        assert!(ledger.unanswered_shelves(2 * W).is_empty());
        assert_eq!(
            ledger.check(8, &away(2 * W + 5, 4 * W, &[])),
            Err(LedgerError::InvalidAway(
                "its shelves must be the run of unanswered shelves"
            ))
        );
    }

    #[test]
    fn an_answer_ends_the_away_hour_early_by_the_services_time_only() {
        let mut ledger = ledger_with(&three_questions());
        for blocker in 1..=3 {
            push(&mut ledger, &shelve(1 + W, blocker, "rally"));
        }
        push(&mut ledger, &away(2 * W, 3 * W, &[4, 5, 6]));
        // Recorded after the hour, though it declares it was entered during it: doesn't count.
        let late = timed(
            3 * W + 1,
            json!({"change": "backfill", "entered_at_ms": 2 * W + 10, "entered_by": "alice",
                   "entry": {"change": "unblock", "blocker": 1, "note": "yes",
                             "answer": {"from": "direct"}}}),
        );
        let mut backdated = ledger.clone();
        push(&mut backdated, &late);
        assert_eq!(backdated.operator_away().unwrap().ended_early_by, None);
        // Recorded during the hour: ends it.
        push(&mut ledger, &answer(2 * W + 10, 2));
        let ended = ledger.operator_away().unwrap();
        assert_eq!(ended.ended_early_by, Some(8));
        assert_eq!(ended.ended_early_at_ms, Some(2 * W + 10));
        assert!(!ended.active_at(2 * W + 11));
        // The operator is back, so the other shelves are asked again from the answer's time,
        // as when the hour runs out: shelvable again a window after it, not before.
        assert_eq!(
            ledger.check(9, &shelve(3 * W + 9, 3, "rally")),
            Err(LedgerError::InvalidShelf(
                3,
                "the operator's window hasn't passed since the question was asked"
            ))
        );
        push(&mut ledger, &shelve(3 * W + 10, 3, "rally"));
        assert_eq!(ledger.blockers()[&3].shelves.len(), 2);
    }

    #[test]
    fn after_the_hour_questions_are_asked_again_and_the_run_starts_from_nothing() {
        let mut ledger = ledger_with(&three_questions());
        for blocker in 1..=3 {
            push(&mut ledger, &shelve(1 + W, blocker, "rally"));
        }
        push(&mut ledger, &away(2 * W, 3 * W, &[4, 5, 6]));
        // During the hour the shelves stand.
        assert_eq!(
            ledger.check(8, &shelve(3 * W - 1, 1, "rally")),
            Err(LedgerError::InvalidShelf(1, "it's already shelved"))
        );
        // After it, each is asked again, with the window counted from the hour's end.
        assert_eq!(
            ledger.check(8, &shelve(4 * W - 1, 1, "rally")),
            Err(LedgerError::InvalidShelf(
                1,
                "the operator's window hasn't passed since the question was asked"
            ))
        );
        assert!(ledger.unanswered_shelves(3 * W).is_empty());
        push(&mut ledger, &shelve(4 * W, 1, "rally"));
        push(&mut ledger, &shelve(4 * W, 2, "rally"));
        assert_eq!(ledger.blockers()[&1].shelves.len(), 2);
        // Two after the hour aren't a run of three; a third is.
        assert_eq!(ledger.unanswered_shelves(4 * W), [8, 9]);
        push(&mut ledger, &shelve(4 * W, 3, "rally"));
        assert_eq!(ledger.unanswered_shelves(4 * W), [8, 9, 10]);
        push(&mut ledger, &away(4 * W + 1, 5 * W, &[8, 9, 10]));
    }

    #[test]
    fn an_answer_at_any_time_starts_the_run_again() {
        let mut ledger = ledger_with(&three_questions());
        push(&mut ledger, &shelve(1 + W, 1, "rally"));
        push(&mut ledger, &shelve(1 + W, 2, "rally"));
        push(&mut ledger, &answer(1 + W, 1));
        assert!(ledger.unanswered_shelves(1 + W).is_empty());
        push(&mut ledger, &shelve(1 + W, 3, "rally"));
        assert_eq!(ledger.unanswered_shelves(1 + W), [7]);
    }

    #[test]
    fn a_read_names_the_readers_team_but_never_the_storys_own() {
        let ledger = ledger_with(&[ready(), claim(), submit()]);
        let read = |team: &str| {
            verifier(
                json!({"change": "verify", "story": STORY, "note": "read it",
                            "commit": COMMIT, "team": team}),
            )
        };
        assert_eq!(
            ledger.check(4, &read("Rally")),
            Err(LedgerError::ReaderIsAuthor("Rally".into()))
        );
        assert_eq!(
            ledger.check(4, &read("operator")),
            Err(LedgerError::ReservedTeam)
        );
        assert_eq!(
            ledger.check(4, &read(" ")),
            Err(LedgerError::EmptyField("team"))
        );
        assert!(ledger.check(4, &read("muster")).is_ok());
        let back = verifier(
            json!({"change": "send_back", "story": STORY, "note": "no test",
                                    "team": "rally"}),
        );
        assert_eq!(
            ledger.check(4, &back),
            Err(LedgerError::ReaderIsAuthor("rally".into()))
        );
        // Without one, as before RAL-57.
        assert!(ledger.check(4, &verify()).is_ok());
    }

    #[test]
    fn a_new_story_takes_a_number_above_every_one_its_prefix_has() {
        let new =
            |story: &str| team(json!({"change": "new_story", "story": story, "title": "A title"}));
        // STORY is RAL-3.
        let mut ledger = ledger_with(&[ready()]);
        assert_eq!(ledger.highest_number("RAL"), 3);
        // Taken, or below the highest: refused, so two teams can't share one.
        for story in ["RAL-3", "RAL-1"] {
            assert_eq!(
                ledger.check(2, &new(story)),
                Err(LedgerError::NumberTaken {
                    story: story.into(),
                    highest: 3
                })
            );
        }
        push(&mut ledger, &new("RAL-4"));
        assert_eq!(ledger.story("RAL-4").unwrap().state, State::Ready);
        assert_eq!(
            ledger.check(3, &new("RAL-4")),
            Err(LedgerError::NumberTaken {
                story: "RAL-4".into(),
                highest: 4
            })
        );
        // Another prefix has its own numbers, a skip ahead is allowed, and IDs by hand still work.
        push(&mut ledger, &new("MUS-1"));
        push(&mut ledger, &new("RAL-9"));
        push(
            &mut ledger,
            &team(json!({"change": "ready", "story": "RAL-5"})),
        );
        assert_eq!(ledger.highest_number("RAL"), 9);
        assert_eq!(ledger.highest_number("MUS"), 1);
        let blank = team(json!({"change": "new_story", "story": "RAL-10", "title": " "}));
        assert_eq!(
            ledger.check(ledger.last_seq() + 1, &blank),
            Err(LedgerError::EmptyField("title"))
        );
    }

    /// RAL-149: at the service's start, every submission with no evidence check since checks
    /// began is checked, whatever its story's state now, and marked late with that state; one
    /// from before the first check isn't, nor one an amendment replaced, nor one already checked.
    #[test]
    fn a_submission_a_restart_left_unchecked_is_checked_late_whatever_its_state() {
        let commit = "0123456789abcdef0123456789abcdef01234567";
        let ev = format!("o/r@{commit}");
        let author = |body: serde_json::Value| record(Kind::Declared, "alice", body);
        let reader = |body: serde_json::Value| record(Kind::Verified, "bob", body);
        let mut ledger = Ledger::default();
        let submitted = |ledger: &mut Ledger, story: &str| {
            push(ledger, &author(json!({"change": "ready", "story": story})));
            push(
                ledger,
                &author(json!({"change": "claim", "story": story, "team": "rally"})),
            );
            push(
                ledger,
                &author(json!({"change": "submit", "story": story, "team": "rally",
                                         "evidence": ev})),
            );
            ledger.last_seq()
        };
        let verified = |ledger: &mut Ledger, story: &str| {
            push(
                ledger,
                &reader(json!({"change": "verify", "story": story, "note": "read",
                                         "commit": commit})),
            );
        };
        let observed = |body: serde_json::Value| {
            let source = Source {
                credential: crate::store::RALLY_ITSELF.into(),
                declared_name: None,
                request: None,
            };
            Record::new(Kind::Observed, source, 1_000, body).unwrap()
        };
        let check = |ledger: &mut Ledger, story: &str, submit: u64| {
            push(
                ledger,
                &observed(json!({"change": "evidence_check", "story": story,
                                           "submit": submit, "outcome": {"checkable": true}})),
            );
        };
        // From before checks existed: never checked, and not checked now.
        submitted(&mut ledger, "RAL-1");
        verified(&mut ledger, "RAL-1");
        // The first check.
        let two = submitted(&mut ledger, "RAL-2");
        check(&mut ledger, "RAL-2", two);
        // A restart cut RAL-3's check short, and it was verified and merged before the start.
        let three = submitted(&mut ledger, "RAL-3");
        verified(&mut ledger, "RAL-3");
        push(
            &mut ledger,
            &author(json!({"change": "merge", "story": "RAL-3", "commit": commit})),
        );
        // RAL-4 was sent back unchecked.
        let four = submitted(&mut ledger, "RAL-4");
        push(
            &mut ledger,
            &reader(json!({"change": "send_back", "story": "RAL-4",
                                          "note": "missing"})),
        );
        // RAL-5 was amended before its check: only the amendment is checked, and it's in review.
        submitted(&mut ledger, "RAL-5");
        let other = format!("o/r@{}", "f".repeat(40));
        push(
            &mut ledger,
            &author(
                json!({"change": "submit", "story": "RAL-5", "team": "rally",
                                          "evidence": other, "amend": true}),
            ),
        );
        let five = ledger.last_seq();

        let jobs = crate::evidence::unchecked(&ledger);
        let found: Vec<(&str, u64)> = jobs.iter().map(|j| (j.story.as_str(), j.submit)).collect();
        assert_eq!(found, [("RAL-3", three), ("RAL-4", four), ("RAL-5", five)]);
        let late = |i: usize| jobs[i].late.as_deref().unwrap();
        assert_eq!(
            late(0),
            "checked late, after a service restart: by then the story was verified and the story \
             merged"
        );
        assert!(
            late(1).ends_with("by then the story was sent back"),
            "{}",
            late(1)
        );
        assert!(
            late(2).ends_with("by then the story was in review"),
            "{}",
            late(2)
        );
        // The reason recorded starts with the phrase, before what the check found.
        let outcome = crate::evidence::Outcome {
            reason: Some("CI passed".into()),
            ..serde_json::from_value(json!({"checkable": true})).unwrap()
        }
        .for_job(&jobs[0]);
        assert!(outcome.reason.unwrap().starts_with(crate::evidence::LATE));

        // Once checked, it isn't queued again.
        check(&mut ledger, "RAL-3", three);
        let jobs = crate::evidence::unchecked(&ledger);
        assert!(jobs.iter().all(|j| j.submit != three));
        // And a second check of it is refused.
        let again = observed(json!({"change": "evidence_check", "story": "RAL-3",
                                    "submit": three, "outcome": {"checkable": true}}));
        assert!(ledger.check(ledger.last_seq() + 1, &again).is_err());
    }

    /// RAL-157: a batch's start needs 1 to 30 cars whose stories exist (verified or not), full
    /// shas, and a batch it's built on that exists; its end names an open batch, and only a
    /// landing names the sha it landed at. Neither changes any story's state.
    #[test]
    fn a_batch_is_started_and_ended_as_the_watchman_gates() {
        let sha = |c: char| c.to_string().repeat(40);
        let w = |body: serde_json::Value| record(Kind::Declared, "watch", body);
        let mut ledger = Ledger::default();
        push(
            &mut ledger,
            &w(json!({"change": "ready", "story": "DSM-1"})),
        );
        push(
            &mut ledger,
            &w(json!({"change": "claim", "story": "DSM-1", "team": "t"})),
        );
        let start = |cars: serde_json::Value, extra: serde_json::Value| {
            let mut body = json!({"change": "batch_start", "project": "DSM", "cars": cars,
                                  "base": sha('b'), "tip": sha('c'), "note": "train 53"});
            body.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            w(body)
        };
        let car = json!([{"story": "DSM-1", "commit": sha('1'), "picked": sha('2')}]);
        let refused = |ledger: &Ledger, rec: &Record| {
            ledger
                .check(ledger.last_seq() + 1, rec)
                .unwrap_err()
                .to_string()
        };
        // Refused: no cars, too many, a story not in the ledger, a short sha, a missing base batch.
        assert!(refused(&ledger, &start(json!([]), json!({}))).contains("1 to 30"));
        let many: Vec<_> = (0..31).map(|_| car[0].clone()).collect();
        assert!(refused(&ledger, &start(json!(many), json!({}))).contains("1 to 30"));
        let ghost = json!([{"story": "DSM-9", "commit": sha('1')}]);
        assert!(refused(&ledger, &start(ghost, json!({}))).contains("isn't in the ledger"));
        let short = json!([{"story": "DSM-1", "commit": "abc123"}]);
        assert!(!refused(&ledger, &start(short, json!({}))).is_empty());
        assert!(
            refused(&ledger, &start(car.clone(), json!({"on_batch": 99})))
                .contains("isn't a batch")
        );

        // A claimed story rides; the story is unchanged.
        let first = start(
            car.clone(),
            json!({"expect_minutes": 50, "log": "/x/train53.out"}),
        );
        ledger.check(ledger.last_seq() + 1, &first).unwrap();
        push(&mut ledger, &first);
        let one = ledger.last_seq();
        assert_eq!(ledger.story("DSM-1").unwrap().state, State::Claimed);
        // Another built on it, gating in parallel.
        let second = start(car.clone(), json!({"on_batch": one}));
        push(&mut ledger, &second);
        let two = ledger.last_seq();
        assert_eq!(ledger.batches()[&two].on_batch, Some(one));

        let end = |batch: u64, outcome: &str, landed: Option<String>| {
            let mut body = json!({"change": "batch_end", "batch": batch, "outcome": outcome,
                                  "note": "done"});
            if let Some(sha) = landed {
                body["landed"] = json!(sha);
            }
            w(body)
        };
        assert!(!refused(&ledger, &end(one, "landed", None)).is_empty());
        assert!(
            refused(&ledger, &end(one, "failed", Some(sha('d'))))
                .contains("only a batch that landed")
        );
        assert!(refused(&ledger, &end(77, "failed", None)).contains("isn't a batch still gating"));
        push(&mut ledger, &end(one, "failed", None));
        assert!(refused(&ledger, &end(one, "failed", None)).contains("isn't a batch still gating"));
        // RAL-162: a gate log is refused unless it ran on the batch's tip.
        let with_log = |commit: char| {
            let mut rec = end(two, "landed", Some(sha('d')));
            let mut body = rec.body().clone();
            body["gate_log"] = json!({"path": "/x/c.log", "sha256": "f".repeat(64),
                                      "bytes": 10, "commit": sha(commit), "tree": sha('e'),
                                      "quick": "QUICK OK",
                                      "scenes": [{"scene": "ui_flow", "passed": 3, "failed": 0}]});
            rec = w(body);
            rec
        };
        assert!(refused(&ledger, &with_log('a')).contains("not batch"));
        push(&mut ledger, &with_log('c'));
        let landed = ledger.batches()[&two].ended.clone().unwrap();
        assert_eq!(landed.outcome, BatchOutcome::Landed);
        assert_eq!(landed.landed, Some(sha('d')));
        assert_eq!(landed.gate_log.unwrap().scenes[0].passed, Some(3));
        assert_eq!(ledger.story("DSM-1").unwrap().state, State::Claimed);
    }

    #[test]
    fn the_submitter_amends_evidence_while_in_review_and_history_keeps_both() {
        let amend = |name: &str, team: &str| {
            record(
                Kind::Declared,
                name,
                json!({"change": "submit", "story": STORY, "team": team,
                       "evidence": format!("o/r@{COMMIT}"), "amend": true}),
            )
        };
        // Not before a submission: there's nothing to amend.
        let mut ledger = ledger_with(&[ready(), claim()]);
        assert_eq!(
            ledger.check(3, &amend("alice", "rally")),
            Err(LedgerError::NotInReview {
                story: STORY.into(),
                from: State::Claimed
            })
        );
        push(&mut ledger, &submit());
        // A second plain submit is refused, and the error says to amend.
        assert_eq!(
            ledger.check(4, &submit()),
            Err(LedgerError::AlreadyInReview(STORY.into()))
        );
        assert!(
            LedgerError::AlreadyInReview(STORY.into())
                .to_string()
                .contains("rally amend RAL-3")
        );
        // Only the holding team, and only the submitter.
        assert!(matches!(
            ledger.check(4, &amend("alice", "other")),
            Err(LedgerError::WrongTeam { .. })
        ));
        assert_eq!(
            ledger.check(4, &amend("bob", "rally")),
            Err(LedgerError::NotTheSubmitter {
                story: STORY.into(),
                submitter: "alice".into()
            })
        );
        assert!(matches!(
            ledger.check(
                4,
                &verifier(json!({"change": "submit", "story": STORY,
                "team": "rally", "evidence": "x", "amend": true}))
            ),
            Err(LedgerError::WrongKind { .. })
        ));
        push(&mut ledger, &amend("Alice", "rally"));
        let story = ledger.story(STORY).unwrap();
        assert_eq!(story.state, State::InReview);
        assert_eq!(story.submitted_by.as_deref(), Some("alice"));
        let evidence: Vec<(&str, bool)> = story
            .history
            .iter()
            .filter_map(|entry| match &entry.change {
                Change::Submit {
                    evidence, amend, ..
                } => Some((evidence.as_str(), *amend)),
                _ => None,
            })
            .collect();
        let fixed = format!("o/r@{COMMIT}");
        assert_eq!(evidence, [("abc123", false), (fixed.as_str(), true)]);
        // The amendment is the submission Rally checks next.
        let jobs = crate::evidence::unchecked(&ledger);
        assert_eq!(jobs.len(), 1);
        assert_eq!(
            (jobs[0].submit, jobs[0].evidence.as_str()),
            (4, fixed.as_str())
        );
        // The same evidence again changes nothing, so it's refused.
        assert_eq!(
            ledger.check(5, &amend("alice", "rally")),
            Err(LedgerError::NothingAmended(STORY.into()))
        );
        // A read of another commit than the amended evidence's is refused, verify or send-back,
        // saying which record amended it; a send-back naming no commit still stands.
        let stale = |change: &str| {
            verifier(json!({"change": change, "story": STORY, "note": "read it",
                            "commit": OTHER_COMMIT}))
        };
        for change in ["verify", "send_back"] {
            assert_eq!(
                ledger.check(5, &stale(change)),
                Err(LedgerError::ReadBeforeAmendment {
                    story: STORY.into(),
                    amended_at: 4,
                    commit: COMMIT.into()
                })
            );
        }
        assert!(ledger.check(5, &send_back()).is_ok());
        // The amended commit, in any case, is read.
        let upper = verifier(
            json!({"change": "verify", "story": STORY, "note": "read it",
                                    "commit": COMMIT.to_ascii_uppercase()}),
        );
        assert!(ledger.check(5, &upper).is_ok());
        push(&mut ledger, &verify());
        assert_eq!(state(&ledger), State::Verified);
        assert!(matches!(
            ledger.check(6, &amend("alice", "rally")),
            Err(LedgerError::NotInReview { .. })
        ));
        // A plain submit leaves `amend` out of the record, so older readers see no change.
        let plain = Change::Submit {
            story: STORY.into(),
            team: "rally".into(),
            evidence: "e".into(),
            untested: None,
            amend: false,
            on_behalf: false,
            part: None,
            of: None,
            diff: None,
        };
        let plain = serde_json::to_value(&plain).unwrap();
        assert!(plain.get("amend").is_none());
        // Nor `part` or `of` (RAL-79): a story without parts writes what it always wrote.
        assert!(plain.get("part").is_none() && plain.get("of").is_none());
        // Nor `diff` (RAL-226).
        assert!(plain.get("diff").is_none());
    }

    /// RAL-85: a reader who isn't an author records reading a merged commit the verification
    /// doesn't cover, as its own read beside it, which clears the mismatch; also-reads count too.
    #[test]
    fn a_read_of_the_merged_commit_is_its_own_record_and_clears_the_mismatch() {
        let merged =
            |commit: &str| team(json!({"change": "merge", "story": STORY, "commit": commit}));
        let read = |name: &str, commit: &str| {
            record(
                Kind::Verified,
                name,
                json!({"change": "read_merged", "story": STORY, "commit": commit,
                       "note": "only a merge of main since", "team": "watchman"}),
            )
        };
        // Not before the story is verified.
        let mut ledger = ledger_with(&[ready(), claim(), submit()]);
        assert!(matches!(
            ledger.check(4, &read("successor", OTHER_COMMIT)),
            Err(LedgerError::InvalidTransition { .. })
        ));
        push(&mut ledger, &verify());
        // Not without a merge, and only the latest recorded merge.
        assert_eq!(
            ledger.check(5, &read("successor", OTHER_COMMIT)),
            Err(LedgerError::NotTheMergedCommit {
                story: STORY.into(),
                merged: None
            })
        );
        push(&mut ledger, &merged(COMMIT));
        // A merge of the verified commit is covered already.
        assert_eq!(
            ledger.check(6, &read("successor", COMMIT)),
            Err(LedgerError::AlreadyCovered(STORY.into()))
        );
        push(&mut ledger, &merged(OTHER_COMMIT));
        assert_eq!(
            ledger.story(STORY).unwrap().commit_mismatch(),
            Some((COMMIT, OTHER_COMMIT))
        );
        assert!(matches!(
            ledger.check(7, &read("successor", COMMIT)),
            Err(LedgerError::NotTheMergedCommit {
                merged: Some(_),
                ..
            })
        ));
        // Not by an author, and not as a declared record.
        assert!(matches!(
            ledger.check(7, &read("alice", OTHER_COMMIT)),
            Err(LedgerError::SelfVerification { .. })
        ));
        let declared = team(json!({"change": "read_merged", "story": STORY,
                                   "commit": OTHER_COMMIT, "note": "n"}));
        assert!(matches!(
            ledger.check(7, &declared),
            Err(LedgerError::WrongKind { .. })
        ));
        // A successor under its own name, not the verifier's, in any case.
        push(
            &mut ledger,
            &read("successor", &OTHER_COMMIT.to_ascii_uppercase()),
        );
        let story = ledger.story(STORY).unwrap();
        assert_eq!(story.commit_mismatch(), None);
        assert_eq!(story.verified_commits(), [COMMIT, OTHER_COMMIT]);
        assert_eq!(story.verified_commit.as_deref(), Some(COMMIT));
        let kept = &story.merged_reads[0];
        assert_eq!((kept.seq, kept.commit.as_str()), (7, OTHER_COMMIT));
        assert_eq!(kept.source.declared_name.as_deref(), Some("successor"));
        assert_eq!(
            ledger.check(8, &read("watch", OTHER_COMMIT)),
            Err(LedgerError::AlreadyCovered(STORY.into()))
        );
        // A later merge differs again, and the original verifier can read it too.
        let third = "1".repeat(40);
        push(&mut ledger, &merged(&third));
        assert!(ledger.story(STORY).unwrap().commit_mismatch().is_some());
        push(&mut ledger, &read("watch", &third));
        assert_eq!(ledger.story(STORY).unwrap().commit_mismatch(), None);
        // A correction out of Verified drops the reads with the verification.
        let reopen = verifier(json!({"change": "correct", "story": STORY, "corrects": 4,
                                     "note": "reopen", "state": "in_review"}));
        push(&mut ledger, &reopen);
        assert!(ledger.story(STORY).unwrap().merged_reads.is_empty());
    }

    /// RAL-85: a verifier's also-read of the merged commit (RAL-67) clears the mismatch too.
    #[test]
    fn an_also_read_of_the_merged_commit_clears_the_mismatch() {
        let mut ledger = ledger_with(&[ready(), claim(), submit(), verify()]);
        push(
            &mut ledger,
            &team(json!({"change": "merge", "story": STORY, "commit": OTHER_COMMIT})),
        );
        assert!(ledger.story(STORY).unwrap().commit_mismatch().is_some());
        let also = record(
            Kind::Declared,
            "watch",
            json!({"change": "annotate", "corrects": 4, "team": "watchman",
                   "note": "read the merge too", "also_read": [OTHER_COMMIT]}),
        );
        push(&mut ledger, &also);
        assert_eq!(ledger.story(STORY).unwrap().commit_mismatch(), None);
    }

    #[test]
    fn rally_records_one_evidence_check_per_submission_as_observed() {
        let observed = |submit: u64| {
            let source = Source {
                credential: "rally".into(),
                declared_name: None,
                request: None,
            };
            let body = json!({"change": "evidence_check", "story": STORY, "submit": submit,
                              "outcome": {"checkable": true, "exists": false}});
            Record::new(Kind::Observed, source, 1_000, body).unwrap()
        };
        let mut ledger = ledger_with(&[ready(), claim(), submit()]);
        // Only of a submission of this story, and only by Rally.
        assert_eq!(
            ledger.check(4, &observed(2)),
            Err(LedgerError::InvalidEvidenceCheck(
                2,
                "it isn't a submission of this story"
            ))
        );
        let declared = team(
            json!({"change": "evidence_check", "story": STORY, "submit": 3,
                                    "outcome": {"checkable": true}}),
        );
        assert!(matches!(
            ledger.check(4, &declared),
            Err(LedgerError::WrongKind { .. })
        ));
        push(&mut ledger, &observed(3));
        // It changes no state, and there's one per submission.
        assert_eq!(state(&ledger), State::InReview);
        assert_eq!(
            ledger.check(5, &observed(3)),
            Err(LedgerError::InvalidEvidenceCheck(3, "it's already checked"))
        );
        // What wasn't tested is its own field, limited like a note.
        let mut claimed = ledger_with(&[ready(), claim()]);
        let with_untested = team(json!({"change": "submit", "story": STORY, "team": "rally",
                                         "evidence": "r@1", "untested": "the Windows build"}));
        push(&mut claimed, &with_untested);
        let too_long = team(json!({"change": "submit", "story": STORY, "team": "rally",
                                    "evidence": "r@1", "untested": "x".repeat(4_001)}));
        assert_eq!(
            ledger_with(&[ready(), claim()]).check(3, &too_long),
            Err(LedgerError::TooLong("note", 4_000))
        );
    }

    #[test]
    fn no_team_can_be_named_operator() {
        let ledger = ledger_with(&[ready()]);
        for name in ["operator", "Operator", " OPERATOR "] {
            for body in [
                json!({"change": "claim", "story": STORY, "team": name}),
                json!({"change": "team_state", "team": name, "status": "working"}),
                json!({"change": "block", "team": name, "note": "waiting"}),
            ] {
                assert_eq!(
                    ledger.check(2, &team(body.clone())),
                    Err(LedgerError::ReservedTeam),
                    "{body}"
                );
            }
        }
        // Waiting on the operator is what the name is for.
        let body = json!({"change": "block", "team": "rally", "on_team": "operator", "note": "n"});
        assert!(ledger.check(2, &team(body)).is_ok());
    }

    fn unblock(blocker: u64) -> Record {
        record(
            Kind::Declared,
            "bob",
            json!({"change": "unblock", "blocker": blocker, "note": "MUS-44 merged"}),
        )
    }

    #[test]
    fn a_blocker_stays_open_until_someone_closes_it_with_who_and_why() {
        let mut ledger = ledger_with(&[
            ready(),
            block(json!({"story": STORY, "on_story": "MUS-44", "on_team": "muster"})),
        ]);
        let open = &ledger.blockers()[&2];
        assert_eq!(open.team, "rally");
        assert_eq!(open.story.as_deref(), Some(STORY));
        assert_eq!(
            open.on_story.as_deref(),
            Some("MUS-44"),
            "another team's story"
        );
        assert_eq!(open.source.declared_name.as_deref(), Some("alice"));
        assert_eq!(open.closed, None);
        // A blocker is apart from the story: its state doesn't move.
        assert_eq!(state(&ledger), State::Ready);
        apply_next(&mut ledger, &unblock(2)).unwrap();
        let closed = ledger.blockers()[&2].closed.as_ref().unwrap();
        assert_eq!(closed.seq, 3);
        assert_eq!(closed.source.declared_name.as_deref(), Some("bob"));
        assert_eq!(closed.note, "MUS-44 merged");
        // Closed once: it's no longer open to close, and nothing else is either.
        assert_eq!(
            apply_next(&mut ledger, &unblock(2)),
            Err(LedgerError::InvalidBlockerTarget(2))
        );
        assert_eq!(
            apply_next(&mut ledger, &unblock(1)),
            Err(LedgerError::InvalidBlockerTarget(1))
        );
    }

    #[test]
    fn a_blocked_story_and_a_blocked_team_are_recorded_separately() {
        let ledger = ledger_with(&[block(json!({})), block(json!({"story": "RAL-9"}))]);
        assert_eq!(ledger.blockers()[&1].story, None, "the whole team");
        assert_eq!(ledger.blockers()[&2].story.as_deref(), Some("RAL-9"));
        // Neither touches the team's declared state.
        assert!(ledger.teams().is_empty());
    }

    #[test]
    fn a_blocker_is_checked_like_other_text() {
        let mut ledger = Ledger::default();
        for (body, expected) in [
            (json!({"note": " "}), LedgerError::EmptyField("note")),
            (json!({"team": ""}), LedgerError::EmptyField("team")),
            (
                json!({"story": "ral-1"}),
                LedgerError::InvalidStoryId("ral-1".into()),
            ),
            (
                json!({"on_story": "MUS"}),
                LedgerError::InvalidStoryId("MUS".into()),
            ),
            (json!({"on_team": " "}), LedgerError::EmptyField("on_team")),
            (
                json!({"story": "RAL-2", "on_story": "RAL-2"}),
                LedgerError::BlockedOnItself("RAL-2".into()),
            ),
        ] {
            assert_eq!(
                apply_next(&mut ledger, &block(body.clone())),
                Err(expected),
                "{body}"
            );
        }
        let zero = block(json!({"on_story": "MUS-044"}));
        assert_eq!(
            ledger.check(1, &zero),
            Err(LedgerError::InvalidStoryId("MUS-044".into()))
        );
        let verified = record(
            Kind::Verified,
            "watch",
            json!({"change": "block", "team": "rally", "note": "x"}),
        );
        assert!(matches!(
            apply_next(&mut ledger, &verified),
            Err(LedgerError::WrongKind { .. })
        ));
        assert!(ledger.blockers().is_empty());
    }

    #[test]
    fn checking_an_unblock_needs_only_its_blocker() {
        let ledger = ledger_with(&[block(json!({}))]);
        assert!(ledger.check(2, &unblock(1)).is_ok());
        assert_eq!(
            ledger.check(2, &unblock(7)),
            Err(LedgerError::InvalidBlockerTarget(7))
        );
        // A verifier can close one too, and a backfilled close keeps both times.
        let mut ledger = ledger_with(&[block(json!({}))]);
        let backfilled = record(
            Kind::Declared,
            "watch",
            json!({
                "change": "backfill", "entered_at_ms": 400, "entered_by": "bob",
                "entry": {"change": "unblock", "blocker": 1, "note": "done"}
            }),
        );
        assert!(ledger.check(2, &backfilled).is_ok());
        apply_next(&mut ledger, &backfilled).unwrap();
        let closed = ledger.blockers()[&1].closed.as_ref().unwrap();
        assert_eq!(closed.backfilled.as_ref().unwrap().entered_by, "bob");
        assert_eq!(closed.at_ms, 1_000);
    }

    #[test]
    fn a_sent_back_story_returns_to_its_team() {
        let mut ledger = ledger_with(&[ready(), claim(), submit(), send_back()]);
        assert_eq!(state(&ledger), State::SentBack);
        let other = team(json!({"change": "claim", "story": STORY, "team": "muster"}));
        assert!(matches!(
            apply_next(&mut ledger, &other),
            Err(LedgerError::WrongTeam { .. })
        ));
        apply_next(&mut ledger, &claim()).unwrap();
        assert_eq!(state(&ledger), State::Claimed);
    }

    #[test]
    fn a_released_story_can_go_to_another_team() {
        let mut ledger = ledger_with(&[ready(), claim(), release()]);
        assert_eq!(state(&ledger), State::Ready);
        let other = team(json!({"change": "claim", "story": STORY, "team": "muster"}));
        apply_next(&mut ledger, &other).unwrap();
        assert_eq!(ledger.story(STORY).unwrap().team.as_deref(), Some("muster"));
    }

    #[test]
    fn refuses_each_invalid_transition_and_changes_nothing() {
        let ready_only = vec![ready()];
        let claimed = vec![ready(), claim()];
        let in_review = vec![ready(), claim(), submit()];
        let verified = vec![ready(), claim(), submit(), verify()];
        let sent_back = vec![ready(), claim(), submit(), send_back()];
        let cases: Vec<(&Vec<Record>, Vec<Record>)> = vec![
            (
                &ready_only,
                vec![release(), submit(), verify(), send_back()],
            ),
            (&claimed, vec![claim(), verify(), send_back()]),
            (&in_review, vec![claim(), release(), submit()]),
            (
                &verified,
                vec![claim(), release(), submit(), verify(), send_back()],
            ),
            (&sent_back, vec![release(), submit(), verify(), send_back()]),
        ];
        for (start, refused) in cases {
            for change in refused {
                let mut ledger = ledger_with(start);
                let before = ledger.clone();
                let result = apply_next(&mut ledger, &change);
                assert!(
                    // A resubmit in review, and one without a claim, have their own errors
                    // (RAL-71, RAL-72).
                    matches!(
                        result,
                        Err(LedgerError::InvalidTransition { .. }
                            | LedgerError::AlreadyInReview(_)
                            | LedgerError::ClaimLapsed { .. })
                    ),
                    "{change:?} from {:?} gave {result:?}",
                    before.story(STORY).unwrap().state
                );
                assert_eq!(ledger, before);
            }
        }
    }

    #[test]
    fn refuses_changes_to_an_unknown_story() {
        let mut ledger = Ledger::default();
        assert_eq!(
            apply_next(&mut ledger, &claim()),
            Err(LedgerError::UnknownStory(STORY.into()))
        );
    }

    #[test]
    fn refuses_a_story_added_twice() {
        let mut ledger = ledger_with(&[ready()]);
        assert_eq!(
            apply_next(&mut ledger, &ready()),
            Err(LedgerError::AlreadyExists(STORY.into()))
        );
    }

    #[test]
    fn only_the_holder_can_submit_or_release() {
        for change in ["submit", "release"] {
            let mut ledger = ledger_with(&[ready(), claim()]);
            let body = json!({"change": change, "story": STORY, "team": "muster", "evidence": "x"});
            let mut body = body;
            if change == "release" {
                body.as_object_mut().unwrap().remove("evidence");
            }
            assert!(matches!(
                apply_next(&mut ledger, &team(body)),
                Err(LedgerError::WrongTeam { .. })
            ));
        }
    }

    #[test]
    fn refuses_a_verifier_with_the_submitters_name() {
        for change in ["verify", "send_back"] {
            let mut ledger = ledger_with(&[ready(), claim(), submit()]);
            let own = record(
                Kind::Verified,
                "alice",
                json!({
                    "change": change, "story": STORY, "note": "looks good to me", "commit": COMMIT
                }),
            );
            assert!(matches!(
                apply_next(&mut ledger, &own),
                Err(LedgerError::SelfVerification { .. })
            ));
        }
    }

    #[test]
    fn verifying_needs_a_verified_record() {
        let mut ledger = ledger_with(&[ready(), claim(), submit()]);
        let declared = record(
            Kind::Declared,
            "watch",
            json!({"change": "verify", "story": STORY, "note": "fine", "commit": COMMIT}),
        );
        assert!(matches!(
            apply_next(&mut ledger, &declared),
            Err(LedgerError::WrongKind { .. })
        ));
    }

    #[test]
    fn team_changes_need_a_declared_record() {
        let mut ledger = ledger_with(&[ready()]);
        let verified = record(
            Kind::Verified,
            "alice",
            json!({"change": "claim", "story": STORY, "team": "rally"}),
        );
        assert!(matches!(
            apply_next(&mut ledger, &verified),
            Err(LedgerError::WrongKind { .. })
        ));
    }

    #[test]
    fn refuses_bad_changes() {
        let mut ledger = ledger_with(&[ready(), claim()]);
        let cases = [
            (
                json!({"change": "promote", "story": STORY}),
                "unknown change",
            ),
            (json!({"story": STORY}), "no change"),
            (json!({"change": "claim", "story": STORY}), "no team"),
            (
                json!({"change": "ready", "story": STORY, "points": 10}),
                "unknown field",
            ),
        ];
        for (body, why) in cases {
            assert!(
                matches!(
                    apply_next(&mut ledger, &team(body)),
                    Err(LedgerError::InvalidChange(_) | LedgerError::UnknownToBuild { .. })
                ),
                "{why}"
            );
        }
    }

    #[test]
    fn refuses_empty_fields_and_bad_ids() {
        let mut ledger = ledger_with(&[ready(), claim()]);
        let empty = json!({"change": "submit", "story": STORY, "team": "rally", "evidence": " "});
        assert_eq!(
            apply_next(&mut ledger, &team(empty)),
            Err(LedgerError::EmptyField("evidence"))
        );
        for id in ["", "RAL", "RAL-", "-3", "ral-3", "RAL-3a", "RAL-3-4"] {
            let body = json!({"change": "ready", "story": id});
            assert_eq!(
                apply_next(&mut ledger, &team(body)),
                Err(LedgerError::InvalidStoryId(id.into()))
            );
        }
    }

    #[test]
    fn a_correction_keeps_what_it_corrects() {
        let mut ledger = ledger_with(&[ready(), claim(), submit()]);
        let original = ledger.story(STORY).unwrap().history[2].change.clone();
        let correction = team(json!({
            "change": "correct", "story": STORY, "corrects": 3,
            "note": "wrong commit; it was def456", "state": "claimed", "team": "rally"
        }));
        apply_next(&mut ledger, &correction).unwrap();

        let story = ledger.story(STORY).unwrap();
        assert_eq!(story.state, State::Claimed);
        assert_eq!(story.history.len(), 4);
        assert_eq!(story.history[2].change, original);
        assert_eq!(story.history[2].corrected_by, vec![4]);
    }

    #[test]
    fn a_correction_can_leave_the_state_alone() {
        let mut ledger = ledger_with(&[ready(), claim()]);
        let correction = team(json!({
            "change": "correct", "story": STORY, "corrects": 2, "note": "typo in the note"
        }));
        apply_next(&mut ledger, &correction).unwrap();
        assert_eq!(state(&ledger), State::Claimed);
    }

    #[test]
    fn a_correction_must_name_an_earlier_record_of_the_same_story() {
        let other = team(json!({"change": "ready", "story": "RAL-4"}));
        let mut ledger = ledger_with(&[ready(), other]);
        for corrects in [2, 3, 99] {
            let correction = team(json!({
                "change": "correct", "story": STORY, "corrects": corrects, "note": "x"
            }));
            assert!(matches!(
                apply_next(&mut ledger, &correction),
                Err(LedgerError::InvalidCorrectionTarget { .. })
            ));
        }
    }

    #[test]
    fn a_team_cannot_correct_its_way_into_or_out_of_a_verifiers_state() {
        let into = team(json!({
            "change": "correct", "story": STORY, "corrects": 3, "note": "x", "state": "verified"
        }));
        let mut ledger = ledger_with(&[ready(), claim(), submit()]);
        assert!(matches!(
            apply_next(&mut ledger, &into),
            Err(LedgerError::WrongKind { .. })
        ));

        let out = team(json!({
            "change": "correct", "story": STORY, "corrects": 4, "note": "x", "state": "ready"
        }));
        let mut ledger = ledger_with(&[ready(), claim(), submit(), send_back()]);
        assert!(matches!(
            apply_next(&mut ledger, &out),
            Err(LedgerError::WrongKind { .. })
        ));
    }

    #[test]
    fn a_correction_to_ready_clears_the_team_and_past_ready_needs_one() {
        let mut ledger = ledger_with(&[ready(), claim()]);
        let to_ready = team(json!({
            "change": "correct", "story": STORY, "corrects": 2, "note": "x", "state": "ready",
            "team": "rally"
        }));
        apply_next(&mut ledger, &to_ready).unwrap();
        assert_eq!(ledger.story(STORY).unwrap().team, None);

        let to_claimed = team(json!({
            "change": "correct", "story": STORY, "corrects": 2, "note": "x", "state": "claimed",
            "team": "rally"
        }));
        assert!(matches!(
            apply_next(&mut ledger, &to_claimed),
            Err(LedgerError::InvalidTransition { .. })
        ));
    }

    #[test]
    fn an_observed_record_cannot_correct() {
        let mut ledger = ledger_with(&[ready(), claim()]);
        let source = Source {
            credential: "github".into(),
            declared_name: None,
            request: None,
        };
        for body in [
            json!({"change": "correct", "story": STORY, "corrects": 2, "note": "x"}),
            json!({"change": "correct", "story": STORY, "corrects": 2, "note": "x",
                   "state": "ready"}),
        ] {
            let observed = Record::new(Kind::Observed, source.clone(), 1_000, body).unwrap();
            assert!(matches!(
                apply_next(&mut ledger, &observed),
                Err(LedgerError::WrongKind { .. })
            ));
        }
    }

    #[test]
    fn a_correction_cannot_skip_submission_to_self_verify() {
        let mut ledger = ledger_with(&[ready(), claim()]);
        let skip = team(json!({
            "change": "correct", "story": STORY, "corrects": 2, "note": "x", "state": "in_review"
        }));
        let _ = apply_next(&mut ledger, &skip);
        let own = record(
            Kind::Verified,
            "alice",
            json!({"change": "verify", "story": STORY, "note": "fine", "commit": COMMIT}),
        );
        assert!(apply_next(&mut ledger, &own).is_err());
        assert_eq!(state(&ledger), State::Claimed);
    }

    #[test]
    fn another_team_cannot_move_a_claim_by_correcting_it() {
        for target in ["ready", "in_review", "claimed"] {
            let mut ledger = ledger_with(&[ready(), claim()]);
            let before = ledger.clone();
            let body = json!({
                "change": "correct", "story": STORY, "corrects": 2, "note": "x",
                "state": target
            });
            assert!(apply_next(&mut ledger, &team(body)).is_err(), "{target}");
            assert_eq!(ledger, before);
        }
    }

    #[test]
    fn a_correction_with_a_state_must_name_the_holding_team() {
        for (extra, missing) in [(None, true), (Some("muster"), false)] {
            let mut ledger = ledger_with(&[ready(), claim()]);
            let mut body = json!({
                "change": "correct", "story": STORY, "corrects": 2, "note": "x", "state": "ready"
            });
            if let Some(extra) = extra {
                body["team"] = json!(extra);
            }
            let result = apply_next(&mut ledger, &team(body));
            if missing {
                assert_eq!(result, Err(LedgerError::EmptyField("team")));
            } else {
                assert!(matches!(result, Err(LedgerError::WrongTeam { .. })));
            }
        }
    }

    #[test]
    fn the_holder_cannot_correct_into_review_without_a_submission() {
        let mut ledger = ledger_with(&[ready(), claim()]);
        let body = json!({
            "change": "correct", "story": STORY, "corrects": 2, "note": "x",
            "state": "in_review", "team": "rally"
        });
        assert!(matches!(
            apply_next(&mut ledger, &team(body)),
            Err(LedgerError::InvalidTransition { .. })
        ));
    }

    #[test]
    fn a_verifier_cannot_correct_an_unsubmitted_story_into_a_verifiers_state() {
        for target in ["verified", "sent_back", "in_review"] {
            let mut ledger = ledger_with(&[ready(), claim()]);
            let body = json!({
                "change": "correct", "story": STORY, "corrects": 2, "note": "x", "state": target
            });
            assert!(matches!(
                apply_next(&mut ledger, &verifier(body)),
                Err(LedgerError::InvalidTransition { .. })
            ));
        }
    }

    /// RAL-129: a cleared roadmap is claimed again to revise it, by any team, and goes back for
    /// clearance; an ordinary verified story still can't be claimed.
    #[test]
    fn a_cleared_roadmap_can_be_claimed_again_to_revise_it() {
        let body = |change: &str, story: &str| json!({"change": change, "story": story});
        let claim_as = |story: &str, team_name: &str| {
            team(json!({"change": "claim", "story": story, "team": team_name}))
        };
        let submit_of = |story: &str| {
            team(
                json!({"change": "submit", "story": story, "team": "rustdaw",
                        "evidence": format!("Castor-o7/RootyRoopsDAW@{COMMIT}")}),
            )
        };
        let verify_of = |story: &str, commit: &str| {
            record(
                Kind::Verified,
                "watch",
                json!({"change": "verify", "story": story, "note": "cleared", "commit": commit}),
            )
        };
        assert!(is_roadmap_story("ROO-0"));
        assert!(!is_roadmap_story("ROO-10") && !is_roadmap_story("roo-0"));
        assert_eq!(roadmap_story("ROO"), "ROO-0");

        let mut ledger = Ledger::default();
        for r in [
            team(body("ready", "ROO-0")),
            claim_as("ROO-0", "rustdaw"),
            submit_of("ROO-0"),
            verify_of("ROO-0", COMMIT),
        ] {
            apply_next(&mut ledger, &r).unwrap();
        }
        assert_eq!(ledger.stories()["ROO-0"].state, State::Verified);
        // Another team takes up the revision.
        apply_next(&mut ledger, &claim_as("ROO-0", "rootyroops")).unwrap();
        let story = &ledger.stories()["ROO-0"];
        assert_eq!(story.state, State::Claimed);
        assert_eq!(story.verified_commit, None);
        assert_eq!(story.team.as_deref(), Some("rootyroops"));

        // An ordinary story stays as it was.
        let mut ledger = Ledger::default();
        for r in [
            team(body("ready", "ROO-3")),
            claim_as("ROO-3", "rustdaw"),
            submit_of("ROO-3"),
            verify_of("ROO-3", COMMIT),
        ] {
            apply_next(&mut ledger, &r).unwrap();
        }
        assert!(matches!(
            apply_next(&mut ledger, &claim_as("ROO-3", "rustdaw")),
            Err(LedgerError::InvalidTransition { .. })
        ));
    }

    /// RAL-130: an assignment is declared, claims nothing, is replaced by a newer one, ended only
    /// for the team it names, and ended by the story's merge.
    #[test]
    fn a_story_is_assigned_replaced_ended_and_done_at_its_merge() {
        let assign = |team_name: &str, end: bool| {
            team(
                json!({"change": "assign", "story": STORY, "team": team_name, "end": end,
                        "note": "from the cleared roadmap"}),
            )
        };
        let mut ledger = ledger_with(&[ready()]);
        apply_next(&mut ledger, &assign("rally", false)).unwrap();
        let story = ledger.story(STORY).unwrap();
        assert_eq!(story.state, State::Ready, "an assignment claims nothing");
        assert_eq!(story.assigned.as_ref().unwrap().team, "rally");
        apply_next(&mut ledger, &assign("muster", false)).unwrap();
        assert_eq!(
            ledger.story(STORY).unwrap().assigned.as_ref().unwrap().team,
            "muster"
        );
        assert!(apply_next(&mut ledger, &assign("rally", true)).is_err());
        apply_next(&mut ledger, &assign("muster", true)).unwrap();
        assert!(ledger.story(STORY).unwrap().assigned.is_none());
        // Only declared: an assignment is somebody's say-so, not a reader's check.
        let observed = record(
            Kind::Verified,
            "rally",
            json!({"change": "assign", "story": STORY, "team": "rally", "note": "x"}),
        );
        assert!(apply_next(&mut ledger, &observed).is_err());
        apply_next(&mut ledger, &assign("rally", false)).unwrap();
        let merge = team(json!({"change": "merge", "story": STORY, "commit": COMMIT}));
        apply_next(&mut ledger, &merge).unwrap();
        assert!(ledger.story(STORY).unwrap().assigned.is_none());
    }

    #[test]
    fn a_verifier_can_reassign_a_claim() {
        let mut ledger = ledger_with(&[ready(), claim()]);
        let body = json!({
            "change": "correct", "story": STORY, "corrects": 2, "note": "session ended",
            "state": "ready"
        });
        apply_next(&mut ledger, &verifier(body)).unwrap();
        assert_eq!(state(&ledger), State::Ready);
    }

    #[test]
    fn a_new_claim_needs_its_own_submission() {
        let mut ledger = ledger_with(&[ready(), claim(), submit(), send_back(), claim()]);
        let body = json!({
            "change": "correct", "story": STORY, "corrects": 5, "note": "x",
            "state": "in_review", "team": "rally"
        });
        assert!(matches!(
            apply_next(&mut ledger, &team(body)),
            Err(LedgerError::InvalidTransition { .. })
        ));
    }

    fn verify_as(name: &str) -> Record {
        record(
            Kind::Verified,
            name,
            json!({"change": "verify", "story": STORY, "note": "fine", "commit": COMMIT}),
        )
    }

    fn correct_to(target: &str, corrects: u64) -> serde_json::Value {
        json!({
            "change": "correct", "story": STORY, "corrects": corrects, "note": "x",
            "state": target, "team": "rally"
        })
    }

    /// Applies `n` corrections to one story, each naming the newest record, which is the slowest
    /// one to find by searching from the start. Verified ones with a state also check authorship.
    fn time_corrections(n: u64) -> std::time::Duration {
        let mut ledger = ledger_with(&[ready(), claim(), submit()]);
        let started = std::time::Instant::now();
        for _ in 0..n {
            let newest = ledger.last_seq();
            let body = if newest.is_multiple_of(2) {
                json!({"change": "correct", "story": STORY, "corrects": newest, "note": "x"})
            } else {
                json!({"change": "correct", "story": STORY, "corrects": newest, "note": "x",
                       "state": "in_review"})
            };
            apply_next(&mut ledger, &verifier(body)).unwrap();
        }
        started.elapsed()
    }

    #[test]
    fn corrections_replay_in_linear_time() {
        // Measured before the fix, in a release build: 4 times the corrections took 9 times as long.
        let time = |n| (0..3).map(|_| time_corrections(n)).min().unwrap();
        let (small, large) = (time(3_000), time(12_000));
        let ratio = large.as_secs_f64() / small.as_secs_f64();
        assert!(
            ratio < 8.0,
            "4 times the corrections took {ratio:.1} times as long ({small:?}, {large:?})"
        );
    }

    #[test]
    fn a_submitter_cannot_add_a_verified_annotation_to_their_own_story() {
        let ledger = ledger_with(&[ready(), claim(), submit()]);
        let note =
            json!({"change": "correct", "story": STORY, "corrects": 3, "note": "looks good"});
        for author in ["alice", "rally"] {
            let own = record(Kind::Verified, author, note.clone());
            assert!(
                matches!(
                    ledger.check(4, &own),
                    Err(LedgerError::SelfVerification { .. })
                ),
                "{author}"
            );
        }
        // Someone else's verified note, and the author's declared one, are fine.
        assert!(ledger.check(4, &verifier(note.clone())).is_ok());
        assert!(ledger.check(4, &team(note)).is_ok());
    }

    #[test]
    fn a_new_story_id_with_a_leading_zero_is_refused_but_an_old_one_still_replays() {
        let padded = [
            team(json!({"change": "ready", "story": "RAL-01"})),
            team(
                json!({"change": "team_state", "team": "rally", "status": "working",
                        "story": "RAL-007"}),
            ),
        ];
        for record in &padded {
            assert!(
                matches!(
                    Ledger::default().check(1, record),
                    Err(LedgerError::InvalidStoryId(_))
                ),
                "{record:?}"
            );
            // A ledger written before the rule still replays.
            assert!(Ledger::replay([record]).is_ok());
        }
        for id in ["RAL-1", "RAL-10", "RAL-0"] {
            let record = team(json!({"change": "ready", "story": id}));
            assert!(Ledger::default().check(1, &record).is_ok(), "{id}");
        }
    }

    /// `check` agrees with `apply` on every record outside the rules for new records only, which
    /// `check_new_rules` adds; the two shapes those refuse are tested at the end, where `check`
    /// refuses what `apply` would still accept on replay.
    #[test]
    fn checking_a_record_agrees_with_applying_it_and_changes_nothing() {
        let candidates = [
            ready(),
            claim(),
            release(),
            submit(),
            verify(),
            send_back(),
            verify_as("alice"),
            verify_as("rally"),
            verifier(correct_to("claimed", 2)),
            team(correct_to("in_review", 3)),
            team(json!({"change": "correct", "story": STORY, "corrects": 99, "note": "x"})),
            team(json!({"change": "claim", "story": "RAL-9", "team": "rally"})),
            team(json!({"change": "team_state", "team": "rally", "status": "working"})),
            team(json!({"change": "nonsense"})),
        ];
        let prefixes: [&[Record]; 5] = [
            &[],
            &[ready()],
            &[ready(), claim()],
            &[ready(), claim(), submit()],
            &[ready(), claim(), submit(), send_back()],
        ];
        for prefix in prefixes {
            let ledger = ledger_with(prefix);
            for record in &candidates {
                let before = ledger.clone();
                let checked = ledger.check(ledger.last_seq() + 1, record);
                assert_eq!(ledger, before);
                let mut applied = ledger.clone();
                let result = apply_next(&mut applied, record);
                assert_eq!(
                    checked,
                    result,
                    "after {} records: {record:?}",
                    prefix.len()
                );
            }
            assert!(ledger.check(ledger.last_seq() + 2, &ready()).is_err());
        }
        // Where they're meant to disagree: rules for new records only.
        let submitted = ledger_with(&[ready(), claim(), submit()]);
        let own_note = record(
            Kind::Verified,
            "alice",
            json!({"change": "correct", "story": STORY, "corrects": 3, "note": "fine"}),
        );
        let padded = team(json!({"change": "ready", "story": "RAL-01"}));
        let leaked = team(json!({
            "change": "team_state", "team": "rally", "status": "working",
            "note": format!("pasted ghp_{}", "a".repeat(36)),
        }));
        for (ledger, record) in [
            (&submitted, &own_note),
            (&Ledger::default(), &padded),
            (&Ledger::default(), &leaked),
        ] {
            assert!(ledger.check(ledger.last_seq() + 1, record).is_err());
            assert!(ledger.clone().apply(ledger.last_seq() + 1, record).is_ok());
        }
    }

    #[test]
    fn a_secret_in_any_text_is_refused_by_name_not_by_value() {
        let token = format!("AKIA{}", "Q".repeat(16));
        let cases = [
            (
                team(
                    json!({"change": "team_state", "team": "rally", "status": "working", "note": token}),
                ),
                "note",
            ),
            (
                team(json!({"change": "claim", "story": STORY, "team": token})),
                "team",
            ),
            (
                record(
                    Kind::Declared,
                    &token,
                    json!({"change": "ready", "story": STORY}),
                ),
                "declared name",
            ),
        ];
        for (rec, field) in cases {
            let err = Ledger::default().check(1, &rec).unwrap_err();
            assert!(
                matches!(&err, LedgerError::SecretLike { field: f, format: "AWS access key" } if f == field),
                "{field}: {err:?}"
            );
            assert!(
                !err.to_string().contains(&token),
                "the refusal mustn't echo the secret"
            );
        }
        let mut ledger = ledger_with(&[ready(), claim()]);
        let evidence = team(json!({
            "change": "submit", "story": STORY, "team": "rally",
            "evidence": format!("token: {}", "0123456789abcdef".repeat(3)),
        }));
        assert!(matches!(
            ledger.check(ledger.last_seq() + 1, &evidence),
            Err(LedgerError::SecretLike { .. })
        ));
        // A plain commit hash is evidence, not a secret.
        let commit = team(json!({
            "change": "submit", "story": STORY, "team": "rally",
            "evidence": format!("Castor-o7/rally {}", "0123456789abcdef".repeat(3)),
        }));
        assert!(ledger.check(ledger.last_seq() + 1, &commit).is_ok());
        assert!(apply_next(&mut ledger, &commit).is_ok());
    }

    #[test]
    fn a_team_cannot_verify_under_its_own_team_name() {
        let mut ledger = ledger_with(&[ready(), claim(), submit()]);
        assert!(matches!(
            apply_next(&mut ledger, &verify_as("rally")),
            Err(LedgerError::SelfVerification { .. })
        ));
    }

    #[test]
    fn going_back_to_claimed_needs_a_new_submission() {
        let mut ledger = ledger_with(&[ready(), claim(), submit()]);
        apply_next(&mut ledger, &team(correct_to("claimed", 3))).unwrap();
        assert!(matches!(
            apply_next(&mut ledger, &team(correct_to("in_review", 3))),
            Err(LedgerError::InvalidTransition { .. })
        ));
        let to_verified = verifier(json!({
            "change": "correct", "story": STORY, "corrects": 3, "note": "x", "state": "verified"
        }));
        assert!(matches!(
            apply_next(&mut ledger, &to_verified),
            Err(LedgerError::InvalidTransition { .. })
        ));
        apply_next(&mut ledger, &submit()).unwrap();
        assert_eq!(state(&ledger), State::InReview);
    }

    #[test]
    fn a_verifier_reopening_a_story_needs_a_new_submission() {
        let mut ledger = ledger_with(&[ready(), claim(), submit(), verify()]);
        let reopen = verifier(json!({
            "change": "correct", "story": STORY, "corrects": 4, "note": "x", "state": "claimed"
        }));
        apply_next(&mut ledger, &reopen).unwrap();
        assert!(matches!(
            apply_next(&mut ledger, &team(correct_to("in_review", 3))),
            Err(LedgerError::InvalidTransition { .. })
        ));
    }

    #[test]
    fn anyone_who_ever_submitted_cannot_verify() {
        let mut ledger = ledger_with(&[ready(), claim(), submit(), send_back(), claim()]);
        let bob = record(
            Kind::Declared,
            "bob",
            json!({"change": "submit", "story": STORY, "team": "rally", "evidence": "def"}),
        );
        apply_next(&mut ledger, &bob).unwrap();
        assert!(matches!(
            apply_next(&mut ledger, &verify_as("alice")),
            Err(LedgerError::SelfVerification { .. })
        ));
    }

    #[test]
    fn names_compare_without_case_or_surrounding_space() {
        for name in ["Alice", "alice ", " ALICE", "Rally"] {
            let mut ledger = ledger_with(&[ready(), claim(), submit()]);
            assert!(
                matches!(
                    apply_next(&mut ledger, &verify_as(name)),
                    Err(LedgerError::SelfVerification { .. })
                ),
                "{name:?}"
            );
        }
        let mut ledger = ledger_with(&[ready(), claim()]);
        let body = json!({"change": "release", "story": STORY, "team": " RALLY "});
        apply_next(&mut ledger, &team(body)).unwrap();
        assert_eq!(state(&ledger), State::Ready);
    }

    #[test]
    fn a_correction_without_a_state_only_annotates() {
        let mut ledger = ledger_with(&[ready(), claim()]);
        let before = ledger.story(STORY).unwrap().clone();
        let note = record(
            Kind::Declared,
            "someone-else",
            json!({"change": "correct", "story": STORY, "corrects": 2, "note": "I disagree"}),
        );
        apply_next(&mut ledger, &note).unwrap();
        let story = ledger.story(STORY).unwrap();
        assert_eq!(story.state, before.state);
        assert_eq!(story.team, before.team);
        assert_eq!(story.history[1].corrected_by, vec![3]);
    }

    #[test]
    fn whoever_claimed_a_story_cannot_verify_it() {
        let bob_claims = record(
            Kind::Declared,
            "bob",
            json!({"change": "claim", "story": STORY, "team": "rally"}),
        );
        let mut ledger = ledger_with(&[ready(), bob_claims, submit()]);
        assert!(matches!(
            apply_next(&mut ledger, &verify_as("Bob")),
            Err(LedgerError::SelfVerification { .. })
        ));
    }

    fn team_state(body: serde_json::Value) -> Record {
        team(body)
    }

    #[test]
    fn a_team_sets_its_state_and_keeps_its_history() {
        let mut ledger = Ledger::default();
        let bodies = [
            json!({"change": "team_state", "team": "Rally", "status": "working", "story": "RAL-2"}),
            json!({"change": "team_state", "team": "rally ", "status": "blocked",
                   "story": "RAL-2", "note": "waiting on MUS-44"}),
        ];
        for body in bodies {
            apply_next(&mut ledger, &team_state(body)).unwrap();
        }
        assert_eq!(ledger.teams().len(), 1);
        let rally = &ledger.teams()["rally"];
        assert_eq!(rally.current.status, TeamStatus::Blocked);
        assert_eq!(rally.current.kind, Kind::Declared);
        assert_eq!(rally.current.at_ms, 1_000);
        assert_eq!(rally.current.source.credential, "a1");
        assert_eq!(rally.history.len(), 2);
        assert_eq!(rally.history[0].status, TeamStatus::Working);
    }

    #[test]
    fn team_state_is_labelled_declared_when_read() {
        let body = json!({"change": "team_state", "team": "rally", "status": "available"});
        let ledger = ledger_with(&[team_state(body)]);
        let shown = serde_json::to_value(&ledger.teams()["rally"].current).unwrap();
        assert_eq!(shown["kind"], "declared");
    }

    #[test]
    fn team_state_can_only_be_declared() {
        let mut ledger = Ledger::default();
        let body = json!({"change": "team_state", "team": "rally", "status": "working"});
        let verified = record(Kind::Verified, "watch", body.clone());
        assert!(matches!(
            apply_next(&mut ledger, &verified),
            Err(LedgerError::WrongKind { .. })
        ));
        let source = Source {
            credential: "muster".into(),
            declared_name: None,
            request: None,
        };
        let observed = Record::new(Kind::Observed, source, 1_000, body).unwrap();
        assert!(matches!(
            apply_next(&mut ledger, &observed),
            Err(LedgerError::WrongKind { .. })
        ));
    }

    #[test]
    fn being_blocked_needs_a_note() {
        let mut ledger = Ledger::default();
        for note in [None, Some(" ")] {
            let mut body = json!({"change": "team_state", "team": "rally", "status": "blocked"});
            if let Some(note) = note {
                body["note"] = json!(note);
            }
            assert_eq!(
                apply_next(&mut ledger, &team_state(body)),
                Err(LedgerError::EmptyField("note"))
            );
        }
    }

    #[test]
    fn refuses_a_bad_team_state() {
        let mut ledger = Ledger::default();
        let bad = [
            (
                json!({"change": "team_state", "team": " ", "status": "working"}),
                LedgerError::EmptyField("team"),
            ),
            (
                json!({"change": "team_state", "team": "rally", "status": "working", "story": "x"}),
                LedgerError::InvalidStoryId("x".into()),
            ),
        ];
        for (body, error) in bad {
            assert_eq!(apply_next(&mut ledger, &team_state(body)), Err(error));
        }
        let unknown = json!({"change": "team_state", "team": "rally", "status": "asleep"});
        assert!(matches!(
            apply_next(&mut ledger, &team_state(unknown)),
            Err(LedgerError::UnknownToBuild { .. })
        ));
        assert_eq!(ledger, Ledger::default());
    }

    #[test]
    fn replay_rebuilds_team_state_as_of_a_past_record() {
        let records = [
            team_state(json!({"change": "team_state", "team": "rally", "status": "working"})),
            team_state(json!({"change": "team_state", "team": "rally", "status": "available"})),
        ];
        let then = ledger_with(&records[..1]);
        assert_eq!(then.teams()["rally"].current.status, TeamStatus::Working);
        let now = ledger_with(&records);
        assert_eq!(now.teams()["rally"].current.status, TeamStatus::Available);
    }

    #[test]
    fn refuses_text_over_its_limit() {
        let ledger = ledger_with(&[ready(), claim()]);
        let next = ledger.last_seq() + 1;
        let long = "x".repeat(4_001);
        let body = json!({"change": "correct", "story": STORY, "corrects": 2, "note": long});
        assert_eq!(
            ledger.check(next, &team(body)),
            Err(LedgerError::TooLong("note", 4_000))
        );
        let long = "x".repeat(1_001);
        let body = json!({"change": "submit", "story": STORY, "team": "rally", "evidence": long});
        assert_eq!(
            ledger.check(next, &team(body)),
            Err(LedgerError::TooLong("evidence", 1_000))
        );
        let long = "x".repeat(65);
        let body = json!({"change": "team_state", "team": long, "status": "working"});
        assert_eq!(
            ledger.check(next, &team(body)),
            Err(LedgerError::TooLong("team", 64))
        );
        let long = "x".repeat(65);
        let body = json!({"change": "block", "team": "rally", "on_team": long, "note": "n"});
        assert_eq!(
            ledger.check(next, &team(body)),
            Err(LedgerError::TooLong("team", 64))
        );
    }

    #[test]
    fn refuses_control_characters_in_team_names() {
        let ledger = Ledger::default();
        let body = json!({"change": "team_state", "team": "ral\nly", "status": "working"});
        assert_eq!(
            ledger.check(1, &team(body)),
            Err(LedgerError::ControlCharacter("team"))
        );
    }

    #[test]
    fn refuses_invisible_and_direction_characters_in_new_names() {
        let ledger = ledger_with(&[ready()]);
        // A zero-width space, a right-to-left override, a word joiner, a tag character.
        for name in [
            "al\u{200b}ice",
            "\u{202e}ecila",
            "ali\u{2060}ce",
            "alice\u{e0041}",
        ] {
            let next = ledger.last_seq() + 1;
            let body = json!({"change": "claim", "story": STORY, "team": name});
            assert_eq!(
                ledger.check(next, &team(body)),
                Err(LedgerError::InvisibleCharacter("team")),
                "{name:?}"
            );
            let body = json!({"change": "team_state", "team": "rally", "status": "working"});
            let declared = record(Kind::Declared, name, body.clone());
            assert_eq!(
                ledger.check(next, &declared),
                Err(LedgerError::InvisibleCharacter("declared name")),
                "{name:?}"
            );
            let source = Source {
                credential: name.into(),
                declared_name: Some("alice".into()),
                request: None,
            };
            let machine = Record::new(Kind::Declared, source, 1_000, body).unwrap();
            assert_eq!(
                ledger.check(next, &machine),
                Err(LedgerError::InvisibleCharacter("source.credential")),
                "{name:?}"
            );
            let body = json!({
                "change": "block", "team": "rally", "on_team": name, "note": "waiting"
            });
            assert_eq!(
                ledger.check(next, &team(body)),
                Err(LedgerError::InvisibleCharacter("team")),
                "{name:?}"
            );
        }
        // Letters from other scripts are names like any other.
        let body = json!({"change": "claim", "story": STORY, "team": "équipe-東京"});
        assert!(ledger.check(ledger.last_seq() + 1, &team(body)).is_ok());
    }

    #[test]
    fn an_old_ledger_replays_after_its_limits_tighten() {
        // Records written before a limit, or a refused character, still replay: those rules are
        // for new records only (RAL-41).
        let long = "x".repeat(4_001);
        let hidden = "ral\u{200b}ly";
        let records = [
            ready(),
            team(json!({"change": "claim", "story": STORY, "team": hidden})),
            record(
                Kind::Declared,
                "ali\u{202e}ce",
                json!({"change": "submit", "story": STORY, "team": hidden, "evidence": long}),
            ),
        ];
        let ledger = ledger_with(&records);
        assert_eq!(ledger.story(STORY).unwrap().state, State::InReview);
        for (seq, record) in records.iter().enumerate().skip(1) {
            let before = ledger_with(&records[..seq]);
            assert!(
                before.check(seq as u64 + 1, record).is_err(),
                "record {seq}"
            );
        }
    }

    #[test]
    fn a_verifier_can_correct_a_verification() {
        let mut ledger = ledger_with(&[ready(), claim(), submit(), verify()]);
        let correction = verifier(json!({
            "change": "correct", "story": STORY, "corrects": 4,
            "note": "verified the wrong commit", "state": "in_review"
        }));
        apply_next(&mut ledger, &correction).unwrap();
        assert_eq!(state(&ledger), State::InReview);
    }

    #[test]
    fn the_submitter_cannot_correct_as_a_verifier() {
        let mut ledger = ledger_with(&[ready(), claim(), submit()]);
        let own = record(
            Kind::Verified,
            "alice",
            json!({"change": "correct", "story": STORY, "corrects": 3, "note": "x",
                   "state": "verified"}),
        );
        assert!(matches!(
            apply_next(&mut ledger, &own),
            Err(LedgerError::SelfVerification { .. })
        ));
    }

    #[test]
    fn refuses_records_out_of_order() {
        let mut ledger = ledger_with(&[ready()]);
        for seq in [0, 1, 3] {
            assert_eq!(
                ledger.apply(seq, &claim()),
                Err(LedgerError::OutOfOrder {
                    expected: 2,
                    found: seq
                })
            );
        }
    }

    /// A record from credential `a1` at `at_ms`, with an idempotency key (RAL-224).
    fn keyed(key: &str, at_ms: i64, body: serde_json::Value) -> Record {
        let source = Source {
            credential: "a1".into(),
            declared_name: Some("alice".into()),
            request: Some(key.into()),
        };
        Record::new(Kind::Declared, source, at_ms, body).unwrap()
    }

    // RAL-224: a keyed write is remembered for a day, by credential and key, and a retry of it
    // is its record, after a replay as well; the same key for something else is refused.
    #[test]
    fn a_retry_with_the_same_key_is_the_first_record() {
        const KEY: &str = "0123456789abcdef0123456789abcdef";
        let first = keyed(KEY, 1_000, json!({"change": "ready", "story": STORY}));
        let mut ledger = Ledger::default();
        assert_eq!(ledger.repeat_of(&first), None, "a new key");
        ledger.check(1, &first).unwrap();
        ledger.apply(1, &first).unwrap();

        let retry = keyed(KEY, 5_000, json!({"change": "ready", "story": STORY}));
        assert_eq!(ledger.repeat_of(&retry), Some(Ok(1)));
        let other = keyed(KEY, 5_000, json!({"change": "ready", "story": "RAL-9"}));
        assert_eq!(
            ledger.repeat_of(&other),
            Some(Err(LedgerError::RequestKeyReused { seq: 1 }))
        );
        // The ledger's own check never lets either become a second record.
        assert!(ledger.check(2, &retry).is_err());
        let refused = ledger.check(2, &other).unwrap_err().to_string();
        assert!(
            refused.contains("already used for a different record, 1"),
            "{refused}"
        );

        // Another credential's key is its own, and an unkeyed write is never a repeat.
        let mut elsewhere = retry.clone();
        elsewhere = Record::new(
            elsewhere.kind(),
            Source {
                credential: "b2".into(),
                ..elsewhere.source().clone()
            },
            elsewhere.at_ms(),
            elsewhere.body().clone(),
        )
        .unwrap();
        assert_eq!(ledger.repeat_of(&elsewhere), None);
        assert_eq!(ledger.repeat_of(&claim()), None);

        // A restart replays the ledger, and the retry is still known.
        let replayed = Ledger::replay_stored(std::slice::from_ref(&first)).unwrap();
        assert_eq!(replayed.repeat_of(&retry), Some(Ok(1)));

        // A day later the key is forgotten: the retry is a new write, and later records prune it.
        let late = keyed(
            KEY,
            1_000 + REQUEST_WINDOW_MS,
            json!({"change": "ready", "story": STORY}),
        );
        assert_eq!(ledger.repeat_of(&late), None);
        let next = keyed(
            "fedcba9876543210",
            2_000 + REQUEST_WINDOW_MS,
            json!({"change": "ready", "story": "RAL-8"}),
        );
        ledger.apply(2, &next).unwrap();
        assert_eq!(ledger.requests.len(), 1, "the old key went");

        // A key's form is checked on new records.
        for bad in ["short", &"x".repeat(65), "has space in it!!"] {
            let record = keyed(bad, 9_000, json!({"change": "ready", "story": "RAL-7"}));
            assert_eq!(
                ledger.check(3, &record),
                Err(LedgerError::InvalidRequestKey),
                "{bad}"
            );
        }
    }

    // RAL-224, extending RAL-213: a field this build doesn't know in a record's source makes it
    // newer, not corrupt, and the ledger takes no writes until a deploy.
    #[test]
    fn a_source_field_this_build_doesnt_know_is_newer() {
        let mut text: serde_json::Value = serde_json::from_str(&claim().to_json()).unwrap();
        text["source"]["signed_by"] = json!("someone");
        let newer = Record::parse(&text.to_string()).unwrap();
        let ledger = Ledger::replay_stored(&[ready(), newer]).unwrap();
        assert_eq!(ledger.last_seq(), 2);
        assert_eq!(ledger.stories()[STORY].state, State::Ready, "not applied");
        assert_eq!(ledger.newer()[0].change, "claim");
        assert!(
            ledger.newer()[0].reason.contains("signed_by"),
            "{:?}",
            ledger.newer()
        );
        assert!(matches!(
            ledger.check(3, &claim()),
            Err(LedgerError::OlderThanLedger(_))
        ));
    }

    // RAL-226: a submit may carry its diff against the default branch, kept small and checked;
    // the waiting list shows it, declared.
    #[test]
    fn a_submit_carries_its_diff_against_the_default_branch() {
        let diff = json!({"branch": "main", "base": "a".repeat(40), "added": 4, "deleted": 30,
            "files": [{"path": "src/app.rs", "added": 0, "deleted": 30, "reverts": ["abc1234"]},
                      {"path": "logo.png"}, {"path": "src/new.rs", "added": 4, "deleted": 0}]});
        let with = |diff: serde_json::Value| {
            team(json!({"change": "submit", "story": STORY, "team": "rally",
                        "evidence": "abc123", "diff": diff}))
        };
        let mut ledger = ledger_with(&[ready(), claim()]);
        let submitted = with(diff.clone());
        push(&mut ledger, &submitted);
        assert_eq!(ledger.stories()[STORY].state, State::InReview);
        let waiting = crate::views::waiting(&ledger);
        let row = &waiting["waiting"][0];
        assert_eq!(row["diff"]["kind"], "declared");
        assert_eq!(row["diff"]["diff"], diff);
        // It replays as written.
        assert_eq!(
            Ledger::replay(&[ready(), claim(), submitted])
                .unwrap()
                .stories()[STORY]
                .state,
            State::InReview
        );

        let ledger = ledger_with(&[ready(), claim()]);
        let mut bad = diff.clone();
        bad["base"] = json!("main");
        let mut many = diff.clone();
        many["files"] = json!(vec![json!({"path": "x"}); SUBMIT_DIFF_FILES + 1]);
        let mut odd = diff.clone();
        odd["files"][0]["reverts"] = json!(["not a commit"]);
        for (bad, why) in [(bad, "full commit"), (many, "100 files"), (odd, "reverted")] {
            let refused = ledger.check(3, &with(bad)).unwrap_err().to_string();
            assert!(refused.contains(why), "{refused}");
        }
        // A field it doesn't know is a newer client's, as any is.
        let mut newer = diff;
        newer["colour"] = json!("red");
        assert!(ledger.check(3, &with(newer)).is_err());
    }

    // RAL-213: a ledger newer than this build stays readable, and takes no writes.
    #[test]
    fn a_change_kind_this_build_doesnt_know_is_skipped_on_replay_and_noted() {
        let unknown = team(json!({"change": "time_travel", "story": "RAL-9", "when": 1}));
        let ledger = Ledger::replay_stored(&[ready(), unknown, claim()]).unwrap();
        assert_eq!(ledger.last_seq(), 3);
        assert_eq!(ledger.stories()[STORY].state, State::Claimed);
        let newer = ledger.newer();
        assert_eq!(newer.len(), 1);
        assert_eq!((newer[0].seq, newer[0].change.as_str()), (2, "time_travel"));
        assert_eq!(newer[0].reason, "unknown variant `time_travel`");
        // The strict replay, for what this build writes itself, still refuses it.
        assert!(Ledger::replay(&[ready(), team(json!({"change": "time_travel"}))]).is_err());
    }

    #[test]
    fn a_field_this_build_doesnt_know_is_skipped_too() {
        let newer_ready = team(json!({"change": "ready", "story": STORY, "colour": "blue"}));
        let ledger = Ledger::replay_stored(&[newer_ready]).unwrap();
        assert!(ledger.stories().is_empty());
        assert_eq!(ledger.newer()[0].reason, "unknown field `colour`");
    }

    #[test]
    fn after_a_newer_record_a_refusal_is_skipped_but_before_one_it_fails_the_replay() {
        let unknown = team(json!({"change": "time_travel", "story": STORY}));
        // The claim needs the story the newer record would have made.
        let ledger = Ledger::replay_stored(&[unknown.clone(), claim()]).unwrap();
        assert_eq!(ledger.newer().len(), 2);
        assert!(
            ledger.newer()[1]
                .reason
                .starts_with("refused after a newer record: ")
        );
        // With nothing newer before it, a refusal is the rules' and fails as it always has.
        assert!(Ledger::replay_stored(&[claim(), unknown]).is_err());
        // So does a body that isn't newer, only wrong.
        let malformed = team(json!({"change": "ready", "story": 7}));
        assert!(Ledger::replay_stored(&[malformed]).is_err());
    }

    #[test]
    fn a_ledger_with_newer_records_refuses_every_write() {
        let unknown = team(json!({"change": "time_travel", "story": "RAL-9"}));
        let ledger = Ledger::replay_stored(&[ready(), unknown]).unwrap();
        match ledger.check(3, &claim()) {
            Err(LedgerError::OlderThanLedger(first)) => assert_eq!(first.seq, 2),
            other => panic!("{other:?}"),
        }
        let refusal = ledger.check(3, &claim()).unwrap_err().to_string();
        assert!(
            refusal.starts_with("this build is older than the ledger: record 2, a `time_travel`")
        );
    }

    #[test]
    fn a_write_of_a_change_this_build_doesnt_know_is_named_as_a_newer_clients() {
        let ledger = Ledger::replay(&[ready()]).unwrap();
        let refusal = ledger
            .check(2, &team(json!({"change": "time_travel", "story": STORY})))
            .unwrap_err();
        assert_eq!(
            refusal,
            LedgerError::UnknownToBuild {
                change: "time_travel".into(),
                reason: "unknown variant `time_travel`".into(),
            }
        );
        assert!(refusal.to_string().contains("a newer client sent it"));
    }

    #[test]
    fn replay_gives_identical_state_every_time() {
        let records = [
            team(json!({"change": "ready", "story": "RAL-9"})),
            ready(),
            team(json!({"change": "ready", "story": "CAT-1"})),
            claim(),
            submit(),
            send_back(),
            claim(),
        ];
        let first = serde_json::to_string(&ledger_with(&records)).unwrap();
        for _ in 0..20 {
            assert_eq!(
                serde_json::to_string(&ledger_with(&records)).unwrap(),
                first
            );
        }
    }

    #[test]
    fn state_as_of_any_past_record_can_be_rebuilt() {
        let records = [
            ready(),
            claim(),
            submit(),
            send_back(),
            claim(),
            submit(),
            verify(),
        ];
        let expected = [
            State::Ready,
            State::Claimed,
            State::InReview,
            State::SentBack,
            State::Claimed,
            State::InReview,
            State::Verified,
        ];
        let mut live = Ledger::default();
        for (index, record) in records.iter().enumerate() {
            apply_next(&mut live, record).unwrap();
            let rebuilt = ledger_with(&records[..=index]);
            assert_eq!(rebuilt, live, "as of record {}", index + 1);
            assert_eq!(state(&rebuilt), expected[index]);
        }
    }

    /// RAL-63: a v3 add names a watchman, credential and scope; an end only a watchman; and
    /// only a v3 add has a scope, which must be one of the three forms.
    #[test]
    fn a_v3_designation_has_the_fields_its_action_needs() {
        let base = || {
            json!({"change": "designate", "watchman": "w", "after_seq": 0,
                   "after_hash": "a".repeat(64), "key_fingerprint": "SHA256:abc",
                   "signature": "-----BEGIN SSH SIGNATURE-----\nx\n-----END SSH SIGNATURE-----"})
        };
        let with = |fields: serde_json::Value| {
            let mut body = base();
            for (k, v) in fields.as_object().unwrap() {
                if v.is_null() {
                    body.as_object_mut().unwrap().remove(k);
                } else {
                    body[k] = v.clone();
                }
            }
            let change: Change = serde_json::from_value(body).unwrap();
            check_fields(&change)
        };
        assert!(with(json!({"action": "add", "credential": "a1-w", "scope": "all"})).is_ok());
        for scope in ["team:rally", "machine:a1", "machine:a1-watch.2@x"] {
            assert!(
                with(json!({"action": "add", "credential": "c", "scope": scope})).is_ok(),
                "{scope}"
            );
        }
        assert!(with(json!({"action": "end"})).is_ok());
        for (fields, why) in [
            (json!({"action": "add", "credential": "c"}), "no scope"),
            (json!({"action": "add", "scope": "all"}), "no credential"),
            (
                json!({"action": "add", "credential": "c", "scope": "all", "watchman": null}),
                "no watchman",
            ),
            (
                json!({"action": "end", "credential": "c"}),
                "an end binds nothing",
            ),
            (
                json!({"action": "end", "scope": "all"}),
                "an end has no scope",
            ),
            (
                json!({"action": "end", "watchman": null}),
                "an end names its watchman",
            ),
            (json!({"scope": "all"}), "a scope without v3"),
            (
                json!({"action": "add", "credential": "c", "scope": "host:a1"}),
                "unknown kind",
            ),
            (
                json!({"action": "add", "credential": "c", "scope": "team:"}),
                "empty name",
            ),
            (
                json!({"action": "add", "credential": "c", "scope": "team:a b"}),
                "a space",
            ),
            (
                json!({"action": "add", "credential": "c", "scope": "machine:a1\u{200b}"}),
                "invisible",
            ),
        ] {
            assert!(
                matches!(with(fields), Err(LedgerError::InvalidDesignation(_))),
                "{why}"
            );
        }
    }

    /// 0xF triage J10: one full-hash rule, SHA-1 or SHA-256, either case.
    #[test]
    fn a_full_commit_is_40_or_64_hex_digits() {
        assert!(is_full_commit(&"a".repeat(40)));
        assert!(is_full_commit(&"A".repeat(64)));
        assert!(!is_full_commit(&"a".repeat(39)));
        assert!(!is_full_commit(&"a".repeat(41)));
        assert!(!is_full_commit(&"g".repeat(40)));
        assert!(!is_full_commit("abc1234"));
        assert!(!is_full_commit(""));
    }

    /// 0xF triage J9: each refusal's HTTP status by its kind.
    #[test]
    fn each_refusal_has_the_status_of_its_kind() {
        assert_eq!(LedgerError::EmptyField("note").status(), 422);
        assert_eq!(LedgerError::ControlCharacter("note").status(), 422);
        assert_eq!(LedgerError::InvalidChange("x".into()).status(), 422);
        assert_eq!(LedgerError::InvalidRequestKey.status(), 422);
        assert_eq!(LedgerError::InvalidItemTarget(9).status(), 409);
        assert_eq!(LedgerError::NoRallyOpen.status(), 409);
    }
}
