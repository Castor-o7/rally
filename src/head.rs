//! `rally head` (RAL-242): the pushed head of the current branch, as `owner/repo@<full sha>`, to
//! paste into `--evidence` or a message instead of typing a sha. On 12-18 three teams each sent a
//! head typed before their push had returned, and each was caught only because the watchman's
//! check couldn't resolve it. This reads the head from the remote itself (`git ls-remote`) and
//! refuses when the branch here and the branch there differ, so what it prints is always the
//! commit GitHub has. Read-only: it never fetches, pushes or writes.

use std::path::Path;
use std::process::Command;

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

/// Which remote to read: `--remote`; else the branch's upstream; else the one remote that's a
/// Castor-o7 repository (teams name it `origin` or `castor`), refusing if there are two; else
/// `origin`.
pub(crate) fn choose_remote(
    dir: &Path,
    branch: &str,
    named: Option<&str>,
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
    let castor: Vec<&String> = remotes
        .iter()
        .filter(|remote| {
            repo_of(dir, remote)
                .is_some_and(|repo| repo.to_ascii_lowercase().starts_with("castor-o7/"))
        })
        .collect();
    match castor.as_slice() {
        [one] => Ok((*one).clone()),
        [] if remotes.iter().any(|r| r == "origin") => Ok("origin".to_owned()),
        [] => Err(format!(
            "{branch} has no upstream and no remote is a Castor-o7 repository; name one with --remote"
        )),
        many => Err(format!(
            "{branch} has no upstream, and {} remotes are Castor-o7 repositories ({}); name one \
             with --remote",
            many.len(),
            many.iter()
                .map(|r| r.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

/// The pushed head of the branch checked out in `dir`, as `owner/repo@<full sha>`; or why not.
pub fn head(dir: &Path, remote: Option<&str>) -> Result<String, String> {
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
        .ok_or_else(|| format!("{branch} isn't on {remote} ({repo}) yet: push it first"))?;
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
        let err = head(&work, None).unwrap_err();
        assert!(
            err.contains("isn't on origin (Castor-o7/rally) yet"),
            "{err}"
        );

        run(&work, &["push", "-q", "origin", "ral-1"]);
        let sha = run(&work, &["rev-parse", "HEAD"]);
        assert_eq!(head(&work, None).unwrap(), format!("Castor-o7/rally@{sha}"));

        // Committed, not pushed: the head here isn't the one GitHub has.
        run(&work, &["commit", "-q", "--allow-empty", "-m", "two"]);
        let err = head(&work, None).unwrap_err();
        assert!(
            err.contains(&format!("origin (Castor-o7/rally) has {sha}")),
            "{err}"
        );
        // Pushed, and pushed again from elsewhere: the remote has moved on.
        run(&work, &["push", "-q", "origin", "ral-1"]);
        run(&work, &["reset", "-q", "--hard", "HEAD~1"]);
        assert!(
            head(&work, None)
                .unwrap_err()
                .contains("push (or pull) first")
        );

        run(&work, &["checkout", "-q", "--detach"]);
        assert!(head(&work, None).unwrap_err().contains("HEAD is detached"));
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
        assert_eq!(
            head(&work, None).unwrap(),
            format!("Castor-o7/marshal@{sha}")
        );
        // Named: that one, even when it's not Castor-o7's.
        let err = head(&work, Some("origin")).unwrap_err();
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
        let err = head(&work, None).unwrap_err();
        assert!(
            err.contains("2 remotes are Castor-o7 repositories (castor, mine)"),
            "{err}"
        );

        // An upstream settles it.
        run(
            &work,
            &["branch", "-q", "--set-upstream-to", "castor/mar-1"],
        );
        assert_eq!(
            head(&work, None).unwrap(),
            format!("Castor-o7/marshal@{sha}")
        );
    }
}
