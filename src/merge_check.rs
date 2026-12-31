//! Whether a commit `rally merge` is about to record is on the repository's default branch
//! (RAL-220). A merge recorded at a commit that was never pushed, or that GitHub refused to merge,
//! reads as landed work, and the digest asks after its CI for ever (0xF triage item 7; W1, J3).
//!
//! The local checkout answers first, when its `origin` is the story's repository: after a fetch,
//! `git merge-base --is-ancestor`. Where it can't, GitHub's compare API does, through `gh`. Either
//! saying "not on it" is the answer; neither answering is "unconfirmed", never "on it".

use std::path::Path;
use std::process::Command;
use std::time::Duration;

use serde_json::{Value, json};

use crate::ledger::{FileDiff, SUBMIT_DIFF_FILES, SubmitDiff, WORKTREE_START};

/// How long a fetch of the default branch may take before the local answer is given up.
const FETCH_LIMIT: Duration = Duration::from_secs(30);

/// What a check found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reach {
    /// The commit is the default branch's tip or an ancestor of it.
    OnDefault { branch: String, how: &'static str },
    /// The commit isn't reachable from the default branch, or doesn't exist there.
    NotOnDefault { branch: String, how: &'static str },
    /// Neither check could say, and why.
    Unknown(String),
}

impl Reach {
    /// What `rally merge` prints about it.
    pub fn note(&self) -> Value {
        match self {
            Self::OnDefault { branch, how } => {
                json!({"kind": "observed", "on_default_branch": true, "branch": branch, "read_with": how})
            }
            Self::NotOnDefault { branch, how } => {
                json!({"kind": "observed", "on_default_branch": false, "branch": branch, "read_with": how})
            }
            Self::Unknown(why) => {
                json!({"kind": "observed", "on_default_branch": null, "unread": why})
            }
        }
    }
}

/// What one way of asking said: `Some` is an answer, `None` passes to the next way.
pub type Answer = Result<Reach, String>;

/// Local first, then GitHub. The first answer that isn't an error stands.
pub fn reach(local: impl FnOnce() -> Answer, github: impl FnOnce() -> Answer) -> Reach {
    let local = match local() {
        Ok(reach) => return reach,
        Err(why) => why,
    };
    match github() {
        Ok(reach) => reach,
        Err(why) => Reach::Unknown(format!("locally, {local}; on GitHub, {why}")),
    }
}

/// `owner/repo` from a GitHub remote URL, in any of its usual forms, case kept.
pub fn repo_of_remote(url: &str) -> Option<String> {
    let url = url.trim().trim_end_matches('/');
    let path = url
        .strip_prefix("git@github.com:")
        .or_else(|| url.strip_prefix("ssh://git@github.com/"))
        .or_else(|| url.strip_prefix("https://github.com/"))
        .or_else(|| url.strip_prefix("http://github.com/"))?;
    let path = path.strip_suffix(".git").unwrap_or(path);
    let mut parts = path.split('/');
    match (parts.next(), parts.next(), parts.next()) {
        (Some(owner), Some(name), None) if !owner.is_empty() && !name.is_empty() => {
            Some(format!("{owner}/{name}"))
        }
        _ => None,
    }
}

fn git(dir: &Path, args: &[&str]) -> Command {
    let mut command = Command::new("git");
    command.arg("-C").arg(dir).args(args);
    command.env("GIT_TERMINAL_PROMPT", "0");
    command
}

fn git_text(dir: &Path, args: &[&str]) -> Option<String> {
    let out = git(dir, args).output().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

/// The checkout at `dir`, if a remote of it is `repo` (or, when `repo` is `None`, by `rally head`'s
/// rule, RAL-250): fetch the default branch, then ask whether `commit` is an ancestor of it.
pub fn local(dir: &Path, repo: Option<&str>, commit: &str) -> Answer {
    let (head, branch) = fetched_default(dir, repo)?;
    let status = git(dir, &["merge-base", "--is-ancestor", commit, &head])
        .output()
        .map_err(|e| format!("git can't run: {e}"))?
        .status;
    match status.code() {
        Some(0) => Ok(Reach::OnDefault {
            branch,
            how: "git merge-base, after a fetch",
        }),
        Some(1) => Ok(Reach::NotOnDefault {
            branch,
            how: "git merge-base, after a fetch",
        }),
        // Not a commit this checkout has: GitHub may know it.
        _ => Err(format!("this checkout doesn't have {commit}")),
    }
}

/// The branch finished work goes to in a repository with no remote to say (RAL-280): the one its
/// `init.defaultBranch` names, else `main`, else `master`, else the one checked out in the
/// repository's own folder, whichever worktree `dir` is.
fn own_default(dir: &Path) -> Option<String> {
    let set = git_text(dir, &["config", "--get", "init.defaultBranch"]);
    let known = set
        .into_iter()
        .chain(["main".to_owned(), "master".to_owned()])
        .find(|branch| {
            let name = format!("refs/heads/{branch}");
            git_text(dir, &["rev-parse", "--verify", "-q", &name]).is_some()
        });
    known.or_else(|| project_branch(dir))
}

/// [`local`] for work named by a local commit (RAL-278), against [`own_default`], with no remote
/// read.
pub fn local_only(dir: &Path, commit: &str) -> Answer {
    if git_text(dir, &["rev-parse", "--git-dir"]).is_none() {
        return Err("this folder isn't a git checkout".to_owned());
    }
    let branch = own_default(dir).ok_or("this repository's default branch can't be told")?;
    let head = format!("refs/heads/{branch}");
    let how = "git merge-base, in this local repository";
    match git(dir, &["merge-base", "--is-ancestor", commit, &head])
        .output()
        .map_err(|e| format!("git can't run: {e}"))?
        .status
        .code()
    {
        Some(0) => Ok(Reach::OnDefault { branch, how }),
        Some(1) => Ok(Reach::NotOnDefault { branch, how }),
        _ => Err(format!("this checkout doesn't have {commit}")),
    }
}

/// [`local_only`], when the checkout at `dir` has no GitHub remote (RAL-366): work there lands on its
/// own default branch, whatever repository the evidence names. `None` for any other folder.
pub fn local_project(dir: &Path, commit: &str) -> Option<Answer> {
    git_text(dir, &["rev-parse", "--git-dir"])?;
    (!on_github(dir)).then(|| local_only(dir, commit))
}

/// Whether the repository at `dir` has `commit` (RAL-278).
pub fn has_commit(dir: &Path, commit: &str) -> bool {
    git_text(dir, &["cat-file", "-e", &format!("{commit}^{{commit}}")]).is_some()
}

/// Whether `commit` is `submitted` or built on it, by the repository at `dir`, or `None` when it doesn't have
/// both (RAL-373).
pub fn built_on(dir: &Path, submitted: &str, commit: &str) -> Option<bool> {
    if commit.eq_ignore_ascii_case(submitted) {
        return Some(true);
    }
    (has_commit(dir, submitted) && has_commit(dir, commit))
        .then(|| git_text(dir, &["merge-base", "--is-ancestor", submitted, commit]).is_some())
}

/// The checkout at `dir`'s default branch, as `<remote>/<branch>` and `<branch>`, fetched, from
/// the remote that is `repo` (or `rally head`'s remote, when `repo` is `None`).
fn fetched_default(dir: &Path, repo: Option<&str>) -> Result<(String, String), String> {
    let (remote, head, branch) = default_of(dir, repo)?;
    crate::web::run_with_timeout(git(dir, &["fetch", "-q", &remote, &branch]), FETCH_LIMIT)
        .map_err(|e| format!("fetching {remote}/{branch} failed ({e})"))?;
    Ok((head, branch))
}

/// A remote's GitHub repository, as configured, before any `insteadOf`, which names the repository
/// the remote stands for.
fn remote_repo(dir: &Path, remote: &str) -> Option<String> {
    repo_of_remote(&git_text(
        dir,
        &["config", "--get", &format!("remote.{remote}.url")],
    )?)
}

/// Which remote of the checkout at `dir` to read (RAL-250). With `repo`: the remote whose URL is
/// that repository, `origin` first if several are; teams name it `origin` or `castor`. Without:
/// `rally head`'s rule (the branch's upstream, else the one remote of an owner in the projects list).
fn remote_for(dir: &Path, repo: Option<&str>) -> Result<String, String> {
    let Some(repo) = repo else {
        let branch = git_text(dir, &["rev-parse", "--abbrev-ref", "HEAD"])
            .ok_or("this folder isn't a git checkout")?;
        return crate::head::choose_remote(dir, &branch, None);
    };
    let remotes = git_text(dir, &["remote"]).ok_or("this folder isn't a git checkout")?;
    let mut matching: Vec<&str> = remotes
        .lines()
        .filter(|remote| remote_repo(dir, remote).is_some_and(|r| r.eq_ignore_ascii_case(repo)))
        .collect();
    matching.sort_by_key(|remote| *remote != "origin");
    match matching.first() {
        Some(remote) => Ok((*remote).to_owned()),
        None if remotes.trim().is_empty() => Err("this checkout has no remote".to_owned()),
        None => Err(format!("no remote of this checkout is {repo}")),
    }
}

/// [`fetched_default`] without the fetch: the remote, `<remote>/<branch>` and `<branch>`.
fn default_of(dir: &Path, repo: Option<&str>) -> Result<(String, String, String), String> {
    let remote = remote_for(dir, repo)?;
    if remote_repo(dir, &remote).is_none() {
        return Err(format!("this checkout's {remote} isn't on GitHub"));
    }
    // The default branch as the remote says it: `<remote>/HEAD`, which a clone sets and
    // `git remote set-head <remote> --auto` sets for a remote added later.
    let head = git_text(
        dir,
        &[
            "symbolic-ref",
            "--short",
            &format!("refs/remotes/{remote}/HEAD"),
        ],
    )
    .ok_or_else(|| {
        format!(
            "this checkout doesn't know {remote}'s default branch (`git remote set-head {remote} \
             --auto` sets it)"
        )
    })?;
    let branch = head
        .strip_prefix(&format!("{remote}/"))
        .unwrap_or(&head)
        .to_owned();
    Ok((remote, head, branch))
}

/// How far back "lately" reaches, for lines the default branch added (RAL-226).
pub const RECENT: &str = "14.days";

/// At most this many mostly-deleting files are read line by line (RAL-226).
const CANDIDATES: usize = 50;

/// The diff of the commit `evidence` names, for a submission (RAL-226, RAL-365): on GitHub, against
/// the default branch there; in a local repository, against its own. `None` when it names no commit.
/// `worktrees` is where Rally keeps its teams' worktrees.
pub fn submission_diff(
    dir: &Path,
    evidence: &str,
    worktrees: Option<&Path>,
) -> Option<Result<SubmitDiff, String>> {
    let (read, commit) = match crate::evidence::parse(evidence) {
        // An agent can make up an owner for a project that isn't on GitHub.
        Ok((_, commit)) if !on_github(dir) => (local_submit_diff(dir, &commit), commit),
        Ok((repo, commit)) => (submit_diff(dir, &repo, &commit), commit),
        Err(_) => {
            let (_, commit) = crate::evidence::parse_local(evidence)?;
            (local_submit_diff(dir, &commit), commit)
        }
    };
    // Only a team's own worktree: work done in the project's folder is on its branch by then, and a
    // worktree a person makes may start at a branch that has the work.
    if !worktrees.is_some_and(|all| in_worktrees(dir, all)) {
        return Some(read);
    }
    let none = |branch: String| SubmitDiff {
        branch,
        base: commit.clone(),
        added: 0,
        deleted: 0,
        files: Vec::new(),
        more_files: 0,
    };
    if team_start(dir).as_ref() == Some(&commit) {
        return Some(Ok(none(WORKTREE_START.to_owned())));
    }
    // The project may be on a branch other than the default one, and the worktree moved along it.
    if !read.as_ref().is_ok_and(|diff| diff.files.is_empty())
        && let Some(branch) = project_branch(dir)
        && git_text(
            dir,
            &[
                "merge-base",
                "--is-ancestor",
                &commit,
                &format!("refs/heads/{branch}"),
            ],
        )
        .is_some()
    {
        return Some(Ok(none(branch)));
    }
    Some(read)
}

/// Whether any remote of the checkout at `dir` is a GitHub repository.
pub fn on_github(dir: &Path) -> bool {
    let remotes = git_text(dir, &["remote"]).unwrap_or_default();
    remotes
        .lines()
        .any(|remote| remote_repo(dir, remote).is_some())
}

/// Whether the checkout at `dir` is one of the worktrees Rally keeps for its teams, in `worktrees`.
fn in_worktrees(dir: &Path, worktrees: &Path) -> bool {
    let top = git_text(dir, &["rev-parse", "--show-toplevel"]);
    let top = top.and_then(|top| Path::new(&top).canonicalize().ok());
    top.zip(worktrees.canonicalize().ok())
        .is_some_and(|(top, all)| top.starts_with(all))
}

/// The branch checked out in the project's own folder, whichever worktree `dir` is.
fn project_branch(dir: &Path) -> Option<String> {
    let common = git_text(
        dir,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    git_text(
        Path::new(&common),
        &["symbolic-ref", "-q", "--short", "HEAD"],
    )
}

/// The commit the team's worktree at `dir` was made at, from the first line of its own log of HEAD.
fn team_start(dir: &Path) -> Option<String> {
    let own = git_text(dir, &["rev-parse", "--absolute-git-dir"])?;
    let log = std::fs::read_to_string(Path::new(&own).join("logs/HEAD")).ok()?;
    let mut first = log.lines().next()?.split(' ');
    // Git drops old lines in time. The one that made it comes from no commit.
    let made = first.next()?.bytes().all(|b| b == b'0');
    first.next().filter(|_| made).map(str::to_owned)
}

/// How many files in the checkout at `dir` aren't committed, those Git ignores left out.
pub fn uncommitted(dir: &Path) -> usize {
    git_text(dir, &["status", "--porcelain", "--untracked-files=all"])
        .map_or(0, |out| out.lines().count())
}

/// [`submit_diff`] for a commit in a local repository (RAL-365), against [`own_default`], with no
/// remote read.
fn local_submit_diff(dir: &Path, commit: &str) -> Result<SubmitDiff, String> {
    if !has_commit(dir, commit) {
        return Err(format!("this checkout doesn't have {commit}"));
    }
    let branch = own_default(dir).ok_or("this repository's default branch can't be told")?;
    diff_against(dir, &format!("refs/heads/{branch}"), branch, commit)
}

/// The evidence commit's diff against its merge base with the default branch, read in the checkout
/// at `dir` after a fetch (RAL-226). A file whose change is mostly deletions, most of them of lines
/// the default branch's own commits added within [`RECENT`], names those commits: a branch rebuilt
/// on a newer default branch by a soft reset deletes what landed meanwhile, and looks like that.
pub fn submit_diff(dir: &Path, repo: &str, commit: &str) -> Result<SubmitDiff, String> {
    // The commit first: a checkout without it has nothing to fetch for.
    default_of(dir, Some(repo))?;
    if git_text(dir, &["cat-file", "-e", &format!("{commit}^{{commit}}")]).is_none() {
        return Err(format!("this checkout doesn't have {commit}"));
    }
    let (head, branch) = fetched_default(dir, Some(repo))?;
    diff_against(dir, &head, branch, commit)
}

/// [`submit_diff`]'s reading, against `head`, called `branch`.
fn diff_against(
    dir: &Path,
    head: &str,
    branch: String,
    commit: &str,
) -> Result<SubmitDiff, String> {
    let base = git_text(dir, &["merge-base", head, commit])
        .ok_or_else(|| format!("{commit} shares no history with {head}"))?;
    let numstat = git_text(dir, &["diff", "--numstat", "--no-renames", &base, commit])
        .ok_or("git diff failed")?;
    let mut files: Vec<FileDiff> = numstat.lines().filter_map(numstat_line).collect();
    let (mut added, mut deleted) = (0, 0);
    for file in &files {
        added += file.added.unwrap_or(0);
        deleted += file.deleted.unwrap_or(0);
    }
    let mut read = 0;
    for file in &mut files {
        let (Some(a), Some(d)) = (file.added, file.deleted) else {
            continue;
        };
        if d <= a || read == CANDIDATES {
            continue;
        }
        read += 1;
        let removed = git_text(
            dir,
            &[
                "diff",
                "-U0",
                "--no-renames",
                &base,
                commit,
                "--",
                &file.path,
            ],
        )
        .unwrap_or_default();
        let since = format!("--since={RECENT}");
        let recent = git_text(
            dir,
            &[
                "log",
                "--first-parent",
                "--diff-merges=first-parent",
                &since,
                "-p",
                "-U0",
                "--format=%x01%h",
                &base,
                "--",
                &file.path,
            ],
        )
        .unwrap_or_default();
        file.reverts = reverted_by(&removed, &recent);
    }
    // Flagged files first, then as git listed them.
    files.sort_by_key(|f| f.reverts.is_empty());
    let more_files = files.len().saturating_sub(SUBMIT_DIFF_FILES) as u64;
    files.truncate(SUBMIT_DIFF_FILES);
    Ok(SubmitDiff {
        branch,
        base,
        added,
        deleted,
        files,
        more_files,
    })
}

/// One line of `git diff --numstat`: added, deleted and path, `-` for a binary file's counts.
fn numstat_line(line: &str) -> Option<FileDiff> {
    let mut parts = line.splitn(3, '\t');
    let (added, deleted, path) = (parts.next()?, parts.next()?, parts.next()?);
    Some(FileDiff {
        path: path.to_owned(),
        added: added.parse().ok(),
        deleted: deleted.parse().ok(),
        reverts: Vec::new(),
    })
}

/// A line worth matching: not blank, a lone brace or the like, which any two changes share.
fn telling(line: &str) -> Option<&str> {
    let line = line.trim();
    (line.len() >= 4 && line.chars().any(char::is_alphanumeric)).then_some(line)
}

/// The commits in `recent` (`git log -p -U0 --format=%x01%h`) whose added lines make up most of
/// the lines `removed` (`git diff -U0`) deletes, or none when they don't, or too few lines match
/// to say.
pub fn reverted_by(removed: &str, recent: &str) -> Vec<String> {
    let deleted: Vec<&str> = removed
        .lines()
        .filter(|l| l.starts_with('-') && !l.starts_with("---"))
        .filter_map(|l| telling(&l[1..]))
        .collect();
    let mut added_by: std::collections::HashMap<&str, Vec<&str>> = std::collections::HashMap::new();
    let mut commit = "";
    for line in recent.lines() {
        if let Some(sha) = line.strip_prefix('\u{1}') {
            commit = sha.trim();
        } else if line.starts_with('+')
            && !line.starts_with("+++")
            && !commit.is_empty()
            && let Some(text) = telling(&line[1..])
        {
            added_by.entry(text).or_default().push(commit);
        }
    }
    let mut commits: Vec<String> = Vec::new();
    let mut matched = 0;
    for line in &deleted {
        if let Some(by) = added_by.get(line) {
            matched += 1;
            for c in by {
                if !commits.iter().any(|k| k == c) {
                    commits.push((*c).to_owned());
                }
            }
        }
    }
    if matched < 2 || matched * 2 <= deleted.len() {
        return Vec::new();
    }
    commits.truncate(10);
    commits
}

/// GitHub's compare API, through `gh`: `default...commit` is `behind` or `identical` when the
/// commit is on the default branch.
pub fn github(repo: &str, commit: &str) -> Answer {
    let branch = crate::web::run_gh(&["api", &format!("repos/{repo}"), "--jq", ".default_branch"])?;
    let branch = branch.trim().to_owned();
    if branch.is_empty() || branch.contains(char::is_whitespace) {
        return Err("gh gave no default branch".into());
    }
    let status = crate::web::run_gh(&[
        "api",
        &format!("repos/{repo}/compare/{branch}...{commit}"),
        "--jq",
        ".status",
    ])
    .map_err(|e| {
        format!("the compare of {branch}...{commit} failed ({e}); is the commit pushed?")
    })?;
    from_compare(status.trim(), branch)
}

/// The compare's status as an answer.
pub fn from_compare(status: &str, branch: String) -> Answer {
    let how = "GitHub's compare API";
    match status {
        "behind" | "identical" => Ok(Reach::OnDefault { branch, how }),
        "ahead" | "diverged" => Ok(Reach::NotOnDefault { branch, how }),
        other => Err(format!("the compare said {other:?}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_answers_first_and_github_only_when_it_cannot() {
        let on = || {
            Ok(Reach::OnDefault {
                branch: "main".into(),
                how: "x",
            })
        };
        assert!(matches!(
            reach(on, || panic!("not asked")),
            Reach::OnDefault { .. }
        ));
        let not = Reach::NotOnDefault {
            branch: "main".into(),
            how: "y",
        };
        assert_eq!(reach(|| Err("no checkout".into()), || Ok(not.clone())), not);
        let unknown = reach(|| Err("no checkout".into()), || Err("offline".into()));
        assert_eq!(
            unknown,
            Reach::Unknown("locally, no checkout; on GitHub, offline".into())
        );
        assert_eq!(unknown.note()["on_default_branch"], Value::Null);
    }

    #[test]
    fn a_remote_url_gives_its_repository() {
        for url in [
            "git@github.com:Castor-o7/rally.git",
            "https://github.com/Castor-o7/rally",
            "https://github.com/Castor-o7/rally.git/",
            "ssh://git@github.com/Castor-o7/rally.git",
        ] {
            assert_eq!(
                repo_of_remote(url).as_deref(),
                Some("Castor-o7/rally"),
                "{url}"
            );
        }
        assert_eq!(repo_of_remote("https://gitlab.com/a/b"), None);
        assert_eq!(repo_of_remote("https://github.com/a"), None);
    }

    /// A real checkout whose origin stands for github.com/o/r but fetches from a bare folder.
    #[test]
    fn a_checkout_of_the_repository_answers_after_a_fetch() {
        let dir = tempfile::tempdir().unwrap();
        let run = |at: &Path, args: &[&str]| {
            let out = Command::new("git")
                .arg("-C")
                .arg(at)
                .args(args)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        let bare = dir.path().join("bare.git");
        let work = dir.path().join("work");
        run(
            dir.path(),
            &["init", "-q", "--bare", "-b", "main", bare.to_str().unwrap()],
        );
        run(
            dir.path(),
            &["init", "-q", "-b", "main", work.to_str().unwrap()],
        );
        run(
            &work,
            &[
                "config",
                &format!("url.{}.insteadOf", bare.display()),
                "https://github.com/o/r",
            ],
        );
        run(
            &work,
            &["remote", "add", "origin", "https://github.com/o/r"],
        );
        run(&work, &["commit", "-q", "--allow-empty", "-m", "one"]);
        let pushed = run(&work, &["rev-parse", "HEAD"]);
        run(&work, &["push", "-q", "origin", "main"]);
        run(&work, &["remote", "set-head", "origin", "main"]);
        run(&work, &["commit", "-q", "--allow-empty", "-m", "two"]);
        let unpushed = run(&work, &["rev-parse", "HEAD"]);

        assert!(matches!(
            local(&work, Some("O/R"), &pushed),
            Ok(Reach::OnDefault { .. })
        ));
        assert!(matches!(
            local(&work, None, &pushed),
            Ok(Reach::OnDefault { .. })
        ));
        assert!(matches!(
            local(&work, Some("o/r"), &unpushed),
            Ok(Reach::NotOnDefault { .. })
        ));
        let elsewhere = local(&work, Some("o/other"), &pushed).unwrap_err();
        assert!(
            elsewhere.contains("no remote of this checkout is o/other"),
            "{elsewhere}"
        );
        let unknown = local(&work, Some("o/r"), &"f".repeat(40)).unwrap_err();
        assert!(unknown.contains("doesn't have"), "{unknown}");
        assert!(local(dir.path(), None, &pushed).is_err(), "not a checkout");
    }

    /// RAL-250: a team's checkout whose Castor-o7 remote is named `castor`, beside an `upstream`
    /// for another repository, is read through `castor`: by the evidence's repository, or by
    /// `rally head`'s rule without one. It used to say "this folder isn't a git checkout with an
    /// origin".
    #[test]
    fn a_remote_named_other_than_origin_is_read() {
        let dir = tempfile::tempdir().unwrap();
        let run = |at: &Path, args: &[&str]| {
            let out = Command::new("git")
                .arg("-C")
                .arg(at)
                .args(args)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        let bare = dir.path().join("bare.git");
        let work = dir.path().join("work");
        run(
            dir.path(),
            &["init", "-q", "--bare", "-b", "main", bare.to_str().unwrap()],
        );
        run(
            dir.path(),
            &["init", "-q", "-b", "main", work.to_str().unwrap()],
        );
        run(
            &work,
            &[
                "config",
                &format!("url.{}.insteadOf", bare.display()),
                "https://github.com/Castor-o7/marshal",
            ],
        );
        run(
            &work,
            &[
                "remote",
                "add",
                "castor",
                "https://github.com/Castor-o7/marshal",
            ],
        );
        run(
            &work,
            &[
                "remote",
                "add",
                "upstream",
                "https://github.com/someone/marshal",
            ],
        );
        run(&work, &["commit", "-q", "--allow-empty", "-m", "one"]);
        let pushed = run(&work, &["rev-parse", "HEAD"]);
        run(&work, &["push", "-q", "castor", "main"]);
        run(&work, &["remote", "set-head", "castor", "main"]);
        // A story branch with no upstream, as teams cut them.
        run(&work, &["checkout", "-q", "-b", "mar-1/story"]);
        std::fs::write(work.join("a.txt"), "a\n").unwrap();
        run(&work, &["add", "a.txt"]);
        run(&work, &["commit", "-q", "-m", "story"]);
        let story = run(&work, &["rev-parse", "HEAD"]);

        assert_eq!(
            remote_for(&work, Some("castor-o7/MARSHAL")).as_deref(),
            Ok("castor")
        );
        // With no evidence, `rally head`'s rule: two remotes, no upstream and no projects list to
        // say which is ours, so it's refused rather than guessed (RAL-280).
        let err = remote_for(&work, None).unwrap_err();
        assert!(err.contains("there are 2 remotes"), "{err}");
        assert!(matches!(
            local(&work, Some("Castor-o7/marshal"), &pushed),
            Ok(Reach::OnDefault { .. })
        ));
        assert!(matches!(
            local(&work, Some("Castor-o7/marshal"), &story),
            Ok(Reach::NotOnDefault { .. })
        ));
        let diff = submit_diff(&work, "Castor-o7/marshal", &story).unwrap();
        assert_eq!(
            (diff.branch.as_str(), diff.added, diff.deleted),
            ("main", 1, 0)
        );
        let other = local(&work, Some("o/r"), &pushed).unwrap_err();
        assert_eq!(other, "no remote of this checkout is o/r");
    }

    /// RAL-365: a commit with no work in it is told by its diff: one on the default branch already, an
    /// empty one, and, in a project on another branch, the one a team's worktree was made at. A
    /// worktree a person makes at a branch that has the work isn't taken for one.
    #[test]
    fn a_commit_with_no_work_in_it_is_told() {
        let top = tempfile::tempdir().unwrap();
        let work = top.path().join("app");
        let run = |at: &Path, args: &[&str]| -> String {
            let out = Command::new("git")
                .arg("-C")
                .arg(at)
                .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        let commit = |at: &Path, name: &str| {
            std::fs::write(at.join(name), "text\n").unwrap();
            run(at, &["add", "."]);
            run(at, &["commit", "-q", "-m", name]);
            run(at, &["rev-parse", "HEAD"])
        };
        let all = top.path().join("home/worktrees");
        std::fs::create_dir_all(all.join("app")).unwrap();
        run(
            top.path(),
            &["init", "-q", "-b", "main", work.to_str().unwrap()],
        );
        commit(&work, "one");
        let on_main = commit(&work, "two");
        let said = |at: &Path, evidence: &str| {
            let read = submission_diff(at, evidence, Some(&all)).expect("it names a commit");
            let said = read.unwrap().nothing_new(evidence);
            said.map(|(name, said)| format!("{name}: {said}"))
        };
        let local = |commit: &str| format!("local:app@{commit}");
        let already = |branch: &str| {
            let said = format!("this commit is already on {branch}: it adds nothing to it");
            Some(format!("already_on: {said}"))
        };
        assert_eq!(said(&work, &local(&on_main)), already("main"));

        run(&work, &["switch", "-q", "-c", "develop"]);
        run(&work, &["commit", "-q", "--allow-empty", "-m", "nothing"]);
        let empty = run(&work, &["rev-parse", "HEAD"]);
        let nothing = "no_work: this commit changes no file against";
        assert_eq!(said(&work, &local(&empty)), Some(format!("{nothing} main")));

        // The team's worktree starts at a commit that main hasn't got.
        let start = commit(&work, "three");
        let add = |at: &Path, from: &[&str]| {
            let args = ["worktree", "add", "-q", "--detach", at.to_str().unwrap()];
            run(&work, &[&args[..], from].concat());
        };
        let team = all.join("app/team-1");
        add(&team, &["HEAD"]);
        let its_start = Some(format!("{nothing} its worktree's start"));
        assert_eq!(said(&team, &local(&start)), its_start);
        // Moved to a newer commit of the project's branch, which isn't main; in the project's own
        // folder that's how finished work looks.
        let newer = commit(&work, "newer");
        run(&team, &["switch", "-q", "--detach", "develop"]);
        assert_eq!(said(&team, &local(&newer)), already("develop"));
        assert_eq!(said(&work, &local(&newer)), None);
        run(&team, &["switch", "-q", "-c", "team-1/APP-1"]);
        let done = commit(&team, "four");
        assert_eq!(said(&team, &local(&done)), None);
        assert_eq!(uncommitted(&team), 0);
        std::fs::write(team.join("five"), "").unwrap();
        assert_eq!(uncommitted(&team), 1);

        // Someone's own worktree, made where the work already is.
        let theirs = top.path().join("theirs");
        add(&theirs, &["team-1/APP-1"]);
        assert_eq!(said(&theirs, &local(&done)), None);

        // With no GitHub remote, an owner that was made up.
        assert_eq!(
            said(&work, &format!("owner/app@{on_main}")),
            already("main")
        );
        assert_eq!(said(&work, &format!("owner/app@{done}")), None);

        // On GitHub, a commit already on main.
        let bare = top.path().join("hub.git");
        let url = "https://github.com/o/app.git";
        run(
            top.path(),
            &["init", "-q", "--bare", bare.to_str().unwrap()],
        );
        run(&work, &["remote", "add", "origin", url]);
        let instead = format!("url.{}.insteadOf", bare.display());
        run(&work, &["config", &instead, url]);
        run(&work, &["push", "-q", "origin", "main"]);
        run(&work, &["remote", "set-head", "origin", "main"]);
        assert_eq!(said(&work, &format!("o/app@{on_main}")), already("main"));
        assert_eq!(said(&work, &format!("o/app@{done}")), None);

        assert!(submission_diff(&work, "a file on my desk", Some(&all)).is_none());
        let missing = submission_diff(&work, &local(&"f".repeat(40)), None).unwrap();
        assert!(missing.unwrap_err().contains("doesn't have"));
    }

    /// RAL-226: a branch rebuilt on a newer main by a soft reset deletes what landed meanwhile,
    /// and is flagged with main's merge that added it; the same work left on its old base, and a
    /// branch deleting old lines, aren't.
    #[test]
    fn a_submission_that_reverts_mains_recent_merge_is_flagged() {
        let dir = tempfile::tempdir().unwrap();
        let old = "2020-01-01T00:00:00Z";
        let run_at = |at: &Path, date: Option<&str>, args: &[&str]| {
            let mut command = Command::new("git");
            command
                .arg("-C")
                .arg(at)
                .args(args)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@example.invalid");
            if let Some(date) = date {
                command
                    .env("GIT_AUTHOR_DATE", date)
                    .env("GIT_COMMITTER_DATE", date);
            }
            let out = command.output().unwrap();
            assert!(
                out.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        let run = |at: &Path, args: &[&str]| run_at(at, None, args);
        let bare = dir.path().join("bare.git");
        let work = dir.path().join("work");
        run(
            dir.path(),
            &["init", "-q", "--bare", "-b", "main", bare.to_str().unwrap()],
        );
        run(
            dir.path(),
            &["init", "-q", "-b", "main", work.to_str().unwrap()],
        );
        run(
            &work,
            &[
                "config",
                &format!("url.{}.insteadOf", bare.display()),
                "https://github.com/o/r",
            ],
        );
        run(
            &work,
            &["remote", "add", "origin", "https://github.com/o/r"],
        );
        let write = |name: &str, text: &str| std::fs::write(work.join(name), text).unwrap();
        let old_lines = "fn old_one() {}\nfn old_two() {}\nfn old_three() {}\n";
        write("app.rs", old_lines);
        run(&work, &["add", "."]);
        run_at(&work, Some(old), &["commit", "-q", "-m", "a long time ago"]);
        run(&work, &["push", "-q", "origin", "main"]);
        run(&work, &["remote", "set-head", "origin", "main"]);
        let start = run(&work, &["rev-parse", "HEAD"]);

        // Another team's work lands on main, by a merge.
        run(&work, &["checkout", "-q", "-b", "theirs"]);
        let theirs = format!(
            "{old_lines}fn their_new_one() {{}}\nfn their_new_two() {{}}\nfn their_new_three() {{}}\n"
        );
        write("app.rs", &theirs);
        run(&work, &["commit", "-q", "-am", "their work"]);
        run(&work, &["checkout", "-q", "main"]);
        run(
            &work,
            &["merge", "-q", "--no-ff", "-m", "Merge their work", "theirs"],
        );
        let merge = run(&work, &["rev-parse", "--short", "HEAD"]);
        run(&work, &["push", "-q", "origin", "main"]);

        // Our story, started before it landed.
        run(&work, &["checkout", "-q", "-b", "ours", &start]);
        write("other.rs", "fn our_work() {}\n");
        run(&work, &["add", "."]);
        run(&work, &["commit", "-q", "-m", "our work"]);
        let stale = run(&work, &["rev-parse", "HEAD"]);
        let diff = submit_diff(&work, "o/r", &stale).unwrap();
        assert_eq!(diff.base, start, "{diff:?}");
        assert_eq!((diff.added, diff.deleted, diff.files.len()), (1, 0, 1));
        assert_eq!(
            diff.flagged().count(),
            0,
            "a stale base merges cleanly: {diff:?}"
        );

        // Squashed onto the newer main by a soft reset: their lines go.
        run(&work, &["reset", "-q", "--soft", "origin/main"]);
        run(&work, &["commit", "-q", "-m", "our work, squashed"]);
        let reset = run(&work, &["rev-parse", "HEAD"]);
        let diff = submit_diff(&work, "o/r", &reset).unwrap();
        assert_eq!((diff.added, diff.deleted), (1, 3), "{diff:?}");
        let flagged: Vec<&FileDiff> = diff.flagged().collect();
        assert_eq!(flagged.len(), 1, "{diff:?}");
        assert_eq!(flagged[0].path, "app.rs");
        assert_eq!(flagged[0].reverts, std::slice::from_ref(&merge));
        assert_eq!(diff.files[0].path, "app.rs", "flagged files first");

        // Deleting lines main has had for long is ordinary work.
        run(&work, &["checkout", "-q", "-b", "tidy", "origin/main"]);
        write("app.rs", &theirs.replace(old_lines, ""));
        run(&work, &["commit", "-q", "-am", "drop the old ones"]);
        let tidy = run(&work, &["rev-parse", "HEAD"]);
        let diff = submit_diff(&work, "o/r", &tidy).unwrap();
        assert_eq!(diff.deleted, 3);
        assert_eq!(diff.flagged().count(), 0, "{diff:?}");

        assert!(
            submit_diff(&work, "o/other", &tidy)
                .unwrap_err()
                .contains("no remote of this checkout is o/other")
        );
        assert!(
            submit_diff(&work, "o/r", &"f".repeat(40))
                .unwrap_err()
                .contains("doesn't have")
        );
    }

    #[test]
    fn a_deletion_names_the_recent_commits_only_when_most_of_it_is_theirs() {
        let recent = "\u{1}abc1234\n\ndiff --git a/x b/x\n+++ b/x\n+let alpha = 1;\n+let beta = 2;\n+}\n\
                      \u{1}def5678\n+let gamma = 3;\n";
        // Two of three telling lines are theirs; a lone brace counts for nothing.
        let removed = "--- a/x\n-let alpha = 1;\n-let beta = 2;\n-let mine = 9;\n-}\n";
        assert_eq!(reverted_by(removed, recent), ["abc1234"]);
        // Half isn't most.
        let removed = "-let alpha = 1;\n-let gamma = 3;\n-let mine = 9;\n-let ours = 8;\n";
        assert!(reverted_by(removed, recent).is_empty());
        // One line is too few to say.
        assert!(reverted_by("-let gamma = 3;\n", recent).is_empty());
        let removed = "-let alpha = 1;\n-let gamma = 3;\n";
        assert_eq!(reverted_by(removed, recent), ["abc1234", "def5678"]);
    }

    #[test]
    fn the_compare_says_whether_the_commit_is_on_the_branch() {
        let on = |s: &str| from_compare(s, "main".into());
        assert!(matches!(on("behind"), Ok(Reach::OnDefault { .. })));
        assert!(matches!(on("identical"), Ok(Reach::OnDefault { .. })));
        assert!(matches!(on("ahead"), Ok(Reach::NotOnDefault { .. })));
        assert!(matches!(on("diverged"), Ok(Reach::NotOnDefault { .. })));
        assert!(on("").is_err());
    }

    /// RAL-280: a repository with no remote may call its default branch anything.
    #[test]
    fn a_local_default_branch_may_have_any_name() {
        let run = |at: &Path, args: &[&str]| {
            let out = Command::new("git")
                .arg("-C")
                .arg(at)
                .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        let top = tempfile::tempdir().unwrap();
        let work = top.path().join("app");
        std::fs::create_dir(&work).unwrap();
        run(&work, &["init", "-q", "-b", "trunk"]);
        run(&work, &["commit", "-q", "--allow-empty", "-m", "one"]);
        let tree = top.path().join("team-1");
        run(
            &work,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "app-1",
                tree.to_str().unwrap(),
            ],
        );
        run(&tree, &["commit", "-q", "--allow-empty", "-m", "two"]);
        let story = run(&tree, &["rev-parse", "HEAD"]);
        let on = |dir: &Path| match local_only(dir, &story).unwrap() {
            Reach::OnDefault { branch, .. } => (branch, true),
            Reach::NotOnDefault { branch, .. } => (branch, false),
            Reach::Unknown(why) => panic!("{why}"),
        };
        assert_eq!(on(&tree), ("trunk".to_owned(), false));
        run(&work, &["merge", "-q", "--ff-only", "app-1"]);
        assert_eq!(on(&tree), ("trunk".to_owned(), true));
        // Its own setting wins over what's checked out.
        run(&work, &["config", "init.defaultBranch", "app-1"]);
        assert_eq!(on(&work).0, "app-1");
    }
}
