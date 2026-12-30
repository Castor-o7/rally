//! Where one person's Rally keeps everything: `~/.rally`, or `RALLY_HOME` (RAL-273).
//!
//! Apart on purpose from `~/.config/rally` and `~/.local/state/rally`, which a hand-made setup uses:
//! the launcher reads and writes nothing there.

use std::path::{Path, PathBuf};

pub const HOME_ENV: &str = "RALLY_HOME";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Home {
    root: PathBuf,
}

impl Home {
    pub fn at(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// `RALLY_HOME`, made absolute, or else `~/.rally`. Makes nothing.
    pub fn from_env() -> Result<Self, String> {
        if let Some(root) = std::env::var_os(HOME_ENV).filter(|root| !root.is_empty()) {
            return std::path::absolute(&root)
                .map(Self::at)
                .map_err(|why| format!("{HOME_ENV} isn't a usable folder: {why}"));
        }
        std::env::var_os("HOME")
            .filter(|home| !home.is_empty())
            .map(|home| Self::at(PathBuf::from(home).join(".rally")))
            .ok_or_else(|| format!("HOME isn't set, so set {HOME_ENV} to a folder for Rally"))
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn settings_file(&self) -> PathBuf {
        self.root.join("settings.json")
    }

    /// The background parts' data (RAL-274).
    pub fn parts(&self) -> Result<PathBuf, String> {
        self.folder("parts")
    }

    /// What the launcher started.
    pub fn sessions(&self) -> Result<PathBuf, String> {
        self.folder("sessions")
    }

    pub fn worktrees(&self) -> Result<PathBuf, String> {
        self.folder("worktrees")
    }

    pub fn log(&self, part: &str) -> Result<PathBuf, String> {
        Ok(self.folder("logs")?.join(format!("{part}.log")))
    }

    /// A folder under the root, made if it's missing, that only this account can open.
    fn folder(&self, name: &str) -> Result<PathBuf, String> {
        let path = self.root.join(name);
        for dir in [&self.root, &path] {
            private_dir(dir).map_err(|why| format!("can't make {}: {why}", dir.display()))?;
        }
        Ok(path)
    }
}

fn private_dir(path: &Path) -> std::io::Result<()> {
    let mut make = std::fs::DirBuilder::new();
    make.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut make, 0o700);
    make.create(path)?;
    #[cfg(unix)]
    std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    #[test]
    fn folders_are_made_when_asked_for_and_private() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home::at(dir.path().join("r"));
        assert!(!home.root().exists(), "naming a home makes nothing");
        let sessions = home.sessions().unwrap();
        for path in [home.root(), &sessions] {
            let mode = std::fs::metadata(path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700, "{}", path.display());
        }
    }
}
