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

use crate::ledger::{FileDiff, SUBMIT_DIFF_FILES, SubmitDiff};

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

/// The checkout at `dir`, if its `origin` is `repo` (or any repository, when `repo` is `None`):
/// fetch the default branch, then ask whether `commit` is an ancestor of it.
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

/// The checkout at `dir`'s default branch, as `origin/<branch>` and `<branch>`, fetched, if its
/// `origin` is `repo` (or any repository, when `repo` is `None`).
fn fetched_default(dir: &Path, repo: Option<&str>) -> Result<(String, String), String> {
    let (head, branch) = default_of(dir, repo)?;
    crate::web::run_with_timeout(git(dir, &["fetch", "-q", "origin", &branch]), FETCH_LIMIT)
        .map_err(|e| format!("fetching origin/{branch} failed ({e})"))?;
    Ok((head, branch))
}

/// [`fetched_default`] without the fetch.
fn default_of(dir: &Path, repo: Option<&str>) -> Result<(String, String), String> {
    // As configured, before any `insteadOf`, which names the repository the remote stands for.
    let url = git_text(dir, &["config", "--get", "remote.origin.url"])
        .ok_or("this folder isn't a git checkout with an origin")?;
    let origin = repo_of_remote(&url).ok_or("this checkout's origin isn't on GitHub")?;
    if let Some(repo) = repo
        && !origin.eq_ignore_ascii_case(repo)
    {
        return Err(format!("this checkout is {origin}, not {repo}"));
    }
    // The default branch as origin says it; `origin/HEAD` is set by a clone.
    let head = git_text(
        dir,
        &["symbolic-ref", "--short", "refs/remotes/origin/HEAD"],
    )
    .ok_or("this checkout doesn't know origin's default branch")?;
    let branch = head.strip_prefix("origin/").unwrap_or(&head).to_owned();
    Ok((head, branch))
}

/// How far back "lately" reaches, for lines the default branch added (RAL-226).
pub const RECENT: &str = "14.days";

/// At most this many mostly-deleting files are read line by line (RAL-226).
const CANDIDATES: usize = 50;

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
    let base = git_text(dir, &["merge-base", &head, commit])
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
        assert!(elsewhere.contains("not o/other"), "{elsewhere}");
        let unknown = local(&work, Some("o/r"), &"f".repeat(40)).unwrap_err();
        assert!(unknown.contains("doesn't have"), "{unknown}");
        assert!(local(dir.path(), None, &pushed).is_err(), "not a checkout");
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
                .contains("not o/other")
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
}
