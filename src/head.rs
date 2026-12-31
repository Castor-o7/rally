//! `rally head` (RAL-242): the pushed head of the current branch, as `owner/repo@<full sha>`, to
//! paste into `--evidence` or a message instead of typing a sha. On 12-18 three teams each sent a
//! head typed before their push had returned, and each was caught only because the watchman's
//! check couldn't resolve it. This reads the head from the remote itself (`git ls-remote`) and
//! refuses when the branch here and the branch there differ, so what it prints is always the
//! commit GitHub has. Read-only: it never fetches, pushes or writes.

use std::path::Path;
use std::process::Command;
use std::sync::OnceLock;

use crate::merge_check::repo_of_remote;

fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .map_err(|e| format!("couldn't run git: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_owned())
    }
}

/// A remote's GitHub repository, from its URL as configured (not as `insteadOf` rewrites it).
fn repo_of(dir: &Path, remote: &str) -> Option<String> {
    let url = git(dir, &["config", "--get", &format!("remote.{remote}.url")]).ok()?;
    repo_of_remote(&url)
}

/// The GitHub owners of the projects list's repositories, set once at the start of a command.
static OWN: OnceLock<Vec<String>> = OnceLock::new();

/// Sets whose repositories are the person's own (RAL-280), from the projects list: in a checkout
/// with several remotes and no upstream, theirs is the one read.
pub fn set_owners(projects: &[crate::web::Project]) {
    let owners = projects
        .iter()
        .filter_map(|project| Some(project.repo.split_once('/')?.0.to_ascii_lowercase()))
        .collect();
    let _ = OWN.set(owners);
}

/// Which remote to read, by [`choose_remote_for`], with the owners [`set_owners`] was given.
pub(crate) fn choose_remote(
    dir: &Path,
    branch: &str,
    named: Option<&str>,
) -> Result<String, String> {
    choose_remote_for(dir, branch, named, OWN.get().map_or(&[], Vec::as_slice))
}

/// Which remote to read: `--remote`; else the branch's upstream; else the one remote whose GitHub
/// owner is in `owners`, refusing if there are two; else the only remote there is (RAL-278). With
/// several and nothing to tell them apart it refuses, `origin` or not: in a fork's checkout
/// `origin` may be the project it was forked from (RAL-280).
pub(crate) fn choose_remote_for(
    dir: &Path,
    branch: &str,
    named: Option<&str>,
    owners: &[String],
) -> Result<String, String> {
    if let Some(remote) = named {
        return Ok(remote.to_owned());
    }
    if let Ok(remote) = git(
        dir,
        &["config", "--get", &format!("branch.{branch}.remote")],
    ) && !remote.is_empty()
        && remote != "."
    {
        return Ok(remote);
    }
    let remotes: Vec<String> = git(dir, &["remote"])?.lines().map(str::to_owned).collect();
    let own: Vec<&String> = remotes
        .iter()
        .filter(|remote| {
            repo_of(dir, remote).is_some_and(|repo| {
                repo.split_once('/')
                    .is_some_and(|(owner, _)| owners.contains(&owner.to_ascii_lowercase()))
            })
        })
        .collect();
    match own.as_slice() {
        [one] => Ok((*one).clone()),
        [] => match remotes.as_slice() {
            [only] => Ok(only.clone()),
            [] => Err("this repository has no remote".to_owned()),
            many => Err(format!(
                "{branch} has no upstream, and there are {} remotes ({}); name one with --remote",
                many.len(),
                many.join(", ")
            )),
        },
        many => Err(format!(
            "{branch} has no upstream, and {} remotes belong to owners in the projects list ({}); \
             name one with --remote",
            many.len(),
            many.iter()
                .map(|r| r.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

/// Whether any remote of the checkout at `dir` is a GitHub repository.
fn on_github(dir: &Path) -> Result<bool, String> {
    Ok(git(dir, &["remote"])?
        .lines()
        .any(|remote| repo_of(dir, remote).is_some()))
}

/// How evidence is written for the repository at `dir`, with its own name in it (RAL-365); `None`
/// where it can't be told, such as with several repositories on GitHub.
pub fn form(dir: &Path) -> Option<String> {
    let remotes = git(dir, &["remote"]).ok()?;
    let mut repos: Vec<String> = remotes.lines().filter_map(|r| repo_of(dir, r)).collect();
    repos.sort();
    repos.dedup();
    let name = match &repos[..] {
        [] => local_head(dir).ok()?.rsplit_once('@')?.0.to_owned(),
        [repo] => repo.clone(),
        _ => return None,
    };
    Some(format!("{name}@<full commit>"))
}

/// The commit checked out in `dir`, as `local:<folder>@<full sha>` (RAL-278), for a repository
/// that isn't on GitHub or work that isn't pushed. The folder is the repository's own, the same
/// from each of its worktrees.
fn local_head(dir: &Path) -> Result<String, String> {
    let sha = git(dir, &["rev-parse", "--verify", "-q", "HEAD"])
        .map_err(|_| "this repository has no commit yet: commit first".to_owned())?;
    let common = git(
        dir,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    let common = Path::new(&common);
    let folder = if common.file_name().is_some_and(|name| name == ".git") {
        common.parent().and_then(Path::file_name)
    } else {
        common.file_stem()
    };
    let name: String = folder
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
        .chars()
        .map(|c| match c {
            c if c.is_ascii_alphanumeric() || "-_.".contains(c) => c,
            _ => '-',
        })
        .take(100)
        .collect();
    let name = if name.is_empty() { "repository" } else { &name };
    Ok(format!("{}{name}@{sha}", crate::evidence::LOCAL))
}

/// The pushed head of the branch checked out in `dir`, as `owner/repo@<full sha>`; or why not. With
/// `local`, or with no remote named and none on GitHub, the commit here, as
/// `local:<folder>@<full sha>` (RAL-278).
pub fn head(dir: &Path, remote: Option<&str>, local: bool) -> Result<String, String> {
    git(dir, &["rev-parse", "--git-dir"])
        .map_err(|_| "this folder isn't in a git repository".to_owned())?;
    if local || (remote.is_none() && !on_github(dir)?) {
        return local_head(dir);
    }
    let branch = git(dir, &["symbolic-ref", "-q", "--short", "HEAD"])
        .ok()
        .filter(|b| !b.is_empty())
        .ok_or("HEAD is detached: check out the branch you pushed")?;
    let local = git(dir, &["rev-parse", "HEAD"])?;
    let remote = choose_remote(dir, &branch, remote)?;
    let repo = repo_of(dir, &remote)
        .ok_or_else(|| format!("remote {remote:?} isn't there, or isn't a GitHub repository"))?;
    // The branch's name there: its upstream's, if it tracks one on this remote; else its own.
    let there = git(dir, &["config", "--get", &format!("branch.{branch}.merge")])
        .ok()
        .filter(|merge| {
            merge.starts_with("refs/heads/")
                && git(
                    dir,
                    &["config", "--get", &format!("branch.{branch}.remote")],
                )
                .ok()
                    == Some(remote.clone())
        })
        .unwrap_or_else(|| format!("refs/heads/{branch}"));
    let listed = git(dir, &["ls-remote", &remote, &there])
        .map_err(|e| format!("couldn't read {remote} ({repo}): {e}"))?;
    let pushed = listed
        .lines()
        .find_map(|line| {
            let (sha, name) = line.split_once(char::is_whitespace)?;
            (name.trim() == there).then(|| sha.to_owned())
        })
        .ok_or_else(|| format!("{branch} isn't on {remote} ({repo}) yet: push it first, or name the commit here with --local"))?;
    if pushed != local {
        return Err(format!(
            "{branch} is at {local} here, but {remote} ({repo}) has {pushed}: push (or pull) \
             first, so the head you send is the one GitHub has"
        ));
    }
    Ok(format!("{repo}@{local}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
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
    }

    /// A clone with a bare repository as its remote `name`, configured under a GitHub URL that
    /// `insteadOf` sends to the bare one.
    fn setup(top: &Path, url: &str, name: &str) -> std::path::PathBuf {
        let bare = top.join(format!("{name}.git"));
        let work = top.join("work");
        std::fs::create_dir_all(&work).unwrap();
        run(top, &["init", "-q", "--bare", bare.to_str().unwrap()]);
        if !work.join(".git").exists() {
            run(&work, &["init", "-q", "-b", "main"]);
            run(&work, &["commit", "-q", "--allow-empty", "-m", "one"]);
        }
        run(&work, &["remote", "add", name, url]);
        run(
            &work,
            &["config", &format!("url.{}.insteadOf", bare.display()), url],
        );
        work
    }

    #[test]
    fn a_pushed_branch_gives_its_head_and_one_that_differs_is_refused() {
        let top = tempfile::tempdir().unwrap();
        let work = setup(
            top.path(),
            "https://github.com/Castor-o7/rally.git",
            "origin",
        );
        run(&work, &["switch", "-q", "-c", "ral-1"]);
        let err = head(&work, None, false).unwrap_err();
        assert!(
            err.contains("isn't on origin (Castor-o7/rally) yet"),
            "{err}"
        );

        run(&work, &["push", "-q", "origin", "ral-1"]);
        let sha = run(&work, &["rev-parse", "HEAD"]);
        assert_eq!(
            head(&work, None, false).unwrap(),
            format!("Castor-o7/rally@{sha}")
        );

        // Committed, not pushed: the head here isn't the one GitHub has.
        run(&work, &["commit", "-q", "--allow-empty", "-m", "two"]);
        let err = head(&work, None, false).unwrap_err();
        assert!(
            err.contains(&format!("origin (Castor-o7/rally) has {sha}")),
            "{err}"
        );
        // Pushed, and pushed again from elsewhere: the remote has moved on.
        run(&work, &["push", "-q", "origin", "ral-1"]);
        run(&work, &["reset", "-q", "--hard", "HEAD~1"]);
        assert!(
            head(&work, None, false)
                .unwrap_err()
                .contains("push (or pull) first")
        );

        run(&work, &["checkout", "-q", "--detach"]);
        assert!(
            head(&work, None, false)
                .unwrap_err()
                .contains("HEAD is detached")
        );
    }

    #[test]
    fn with_no_upstream_the_one_castor_remote_is_read() {
        let top = tempfile::tempdir().unwrap();
        // Marshal's worktrees: `castor` is Castor-o7's, `origin` the upstream project's.
        setup(
            top.path(),
            "https://github.com/ignition-is-go/marshal.git",
            "origin",
        );
        let work = setup(top.path(), "git@github.com:Castor-o7/marshal.git", "castor");
        run(&work, &["switch", "-q", "-c", "mar-1"]);
        run(&work, &["push", "-q", "castor", "mar-1"]);
        let sha = run(&work, &["rev-parse", "HEAD"]);
        let owners = ["castor-o7".to_owned()];
        let chosen = |owners: &[String]| choose_remote_for(&work, "mar-1", None, owners);
        assert_eq!(chosen(&owners).as_deref(), Ok("castor"));
        // RAL-280: with no projects list to tell them apart, it never takes `origin` quietly.
        let err = chosen(&[]).unwrap_err();
        assert!(err.contains("there are 2 remotes"), "{err}");
        // Named: that one, even when it's not Castor-o7's.
        let err = head(&work, Some("origin"), false).unwrap_err();
        assert!(
            err.contains("isn't on origin (ignition-is-go/marshal)"),
            "{err}"
        );

        // Two Castor-o7 remotes and no upstream: it won't guess.
        let work = setup(
            top.path(),
            "https://github.com/Castor-o7/marshal-fork.git",
            "mine",
        );
        let err = choose_remote_for(&work, "mar-1", None, &owners).unwrap_err();
        assert!(
            err.contains("2 remotes belong to owners in the projects list (castor, mine)"),
            "{err}"
        );

        // An upstream settles it.
        run(
            &work,
            &["branch", "-q", "--set-upstream-to", "castor/mar-1"],
        );
        assert_eq!(
            head(&work, None, false).unwrap(),
            format!("Castor-o7/marshal@{sha}")
        );
    }

    /// RAL-278: a repository with no remote, or none on GitHub, names the commit it has, the same
    /// from any worktree; one on GitHub does so only when asked.
    #[test]
    fn a_repository_not_on_github_gives_its_local_commit() {
        let top = tempfile::tempdir().unwrap();
        assert!(
            head(top.path(), None, false)
                .unwrap_err()
                .contains("isn't in a git repository")
        );
        let work = top.path().join("my app");
        std::fs::create_dir_all(&work).unwrap();
        run(&work, &["init", "-q", "-b", "main"]);
        assert!(
            head(&work, None, false)
                .unwrap_err()
                .contains("no commit yet")
        );
        run(&work, &["commit", "-q", "--allow-empty", "-m", "one"]);
        let sha = run(&work, &["rev-parse", "HEAD"]);
        let local = format!("local:my-app@{sha}");
        assert_eq!(head(&work, None, false).unwrap(), local);

        let tree = top.path().join("team-1");
        run(
            &work,
            &["worktree", "add", "-q", "--detach", tree.to_str().unwrap()],
        );
        assert_eq!(head(&tree, None, false).unwrap(), local);

        run(
            &work,
            &["remote", "add", "lab", "https://gitlab.com/a/b.git"],
        );
        assert_eq!(head(&work, None, false).unwrap(), local);

        // Anyone's GitHub repository, whatever the remote is called.
        let top = tempfile::tempdir().unwrap();
        let work = setup(top.path(), "https://github.com/someone/app.git", "hub");
        let sha = run(&work, &["rev-parse", "HEAD"]);
        let err = head(&work, None, false).unwrap_err();
        assert!(
            err.contains("isn't on hub (someone/app) yet") && err.contains("--local"),
            "{err}"
        );
        assert_eq!(
            head(&work, None, true).unwrap(),
            format!("local:work@{sha}")
        );
        run(&work, &["push", "-q", "hub", "main"]);
        assert_eq!(
            head(&work, None, false).unwrap(),
            format!("someone/app@{sha}")
        );
    }
}
