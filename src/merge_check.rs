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
    crate::web::run_with_timeout(git(dir, &["fetch", "-q", "origin", &branch]), FETCH_LIMIT)
        .map_err(|e| format!("fetching origin/{branch} failed ({e})"))?;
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
