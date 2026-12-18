//! A roadmap in two parts (RAL-251): the file itself (`docs/roadmap.md`) and a folder beside it
//! (`docs/roadmap.d/`) holding one file per story, named for its ID (`RAL-252.md`).
//!
//! Every story used to append its entry to the one file. Git's union rule merged those appends
//! locally, but GitHub's merge button doesn't, so after any merge every other open pull request
//! showed a conflict and had to merge main in again. With each story's entry in its own file, two
//! pull requests never touch the same one.
//!
//! Readers take [`assemble`]d text: the file, then each story file in ID order. So a parser of the
//! one file reads both unchanged, and the file's own lines keep their numbers (the viewer's blame
//! dates them).

use std::path::{Path, PathBuf};

/// The story-file folder beside a roadmap: `docs/roadmap.md` → `docs/roadmap.d`.
pub fn dir_of(path: &str) -> String {
    match path.strip_suffix(".md") {
        Some(stem) => format!("{stem}.d"),
        None => format!("{path}.d"),
    }
}

/// The story ID a story file is named for (`RAL-252.md` → `RAL-252`), or `None` for any other
/// name, which no reader takes: capital letters, a dash, digits, `.md`.
pub fn id_of_file(name: &str) -> Option<&str> {
    let id = name.strip_suffix(".md")?;
    let (prefix, number) = id.split_once('-')?;
    (!prefix.is_empty()
        && prefix.chars().all(|c| c.is_ascii_uppercase())
        && !number.is_empty()
        && number.chars().all(|c| c.is_ascii_digit()))
    .then_some(id)
}

/// The roadmap's text with its story files after it, in ID order (by prefix, then number), each
/// ending in a newline. A file not named for an ID is left out.
pub fn assemble(main: &str, mut stories: Vec<(String, String)>) -> String {
    stories.retain(|(name, _)| id_of_file(name).is_some());
    stories.sort_by_key(|(name, _)| {
        let id = id_of_file(name).unwrap_or_default();
        let (prefix, number) = id.split_once('-').unwrap_or_default();
        (prefix.to_owned(), number.parse::<u64>().unwrap_or(u64::MAX))
    });
    let mut text = main.to_owned();
    for (_, story) in stories {
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(story.trim_end());
        text.push('\n');
    }
    text
}

/// A roadmap on disk with its story files, assembled. The file must be there; the folder needn't.
pub fn read_local(path: &Path) -> std::io::Result<String> {
    let main = std::fs::read_to_string(path)?;
    let dir = PathBuf::from(dir_of(&path.to_string_lossy()));
    let mut stories = Vec::new();
    match std::fs::read_dir(&dir) {
        Ok(entries) => {
            for entry in entries {
                let entry = entry?;
                let name = entry.file_name().to_string_lossy().into_owned();
                if id_of_file(&name).is_some() {
                    stories.push((name, std::fs::read_to_string(entry.path())?));
                }
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    Ok(assemble(&main, stories))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_folder_is_beside_the_file() {
        assert_eq!(dir_of("docs/roadmap.md"), "docs/roadmap.d");
        assert_eq!(dir_of("ROADMAP"), "ROADMAP.d");
    }

    #[test]
    fn only_files_named_for_an_id_are_stories() {
        assert_eq!(id_of_file("RAL-252.md"), Some("RAL-252"));
        assert_eq!(id_of_file("README.md"), None);
        assert_eq!(id_of_file("ral-252.md"), None);
        assert_eq!(id_of_file("RAL-252.txt"), None);
        assert_eq!(id_of_file("RAL-.md"), None);
    }

    #[test]
    fn stories_follow_the_file_in_id_order() {
        let text = assemble(
            "# Roadmap\n- [x] **RAL-1: one.**",
            vec![
                ("RAL-10.md".into(), "- [ ] **RAL-10: ten.**\n\n".into()),
                ("MAR-3.md".into(), "- [ ] **MAR-3: other.**".into()),
                ("RAL-9.md".into(), "- [ ] **RAL-9: nine.**\n".into()),
                (
                    "notes.md".into(),
                    "- [ ] **RAL-99: not a story file.**\n".into(),
                ),
            ],
        );
        assert_eq!(
            text,
            "# Roadmap\n- [x] **RAL-1: one.**\n- [ ] **MAR-3: other.**\n\
             - [ ] **RAL-9: nine.**\n- [ ] **RAL-10: ten.**\n"
        );
        let items = crate::next::items(&text, "RAL");
        let ids: Vec<&str> = items.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(ids, ["RAL-1", "RAL-9", "RAL-10"]);
    }

    #[test]
    fn a_roadmap_on_disk_reads_its_folder_and_needs_none() {
        let dir = std::env::temp_dir().join(format!("roadmap-d-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("roadmap.d")).unwrap();
        let file = dir.join("roadmap.md");
        std::fs::write(&file, "- [ ] **RAL-1: one.**\n").unwrap();
        assert_eq!(read_local(&file).unwrap(), "- [ ] **RAL-1: one.**\n");
        std::fs::write(dir.join("roadmap.d/RAL-2.md"), "- [ ] **RAL-2: two.**\n").unwrap();
        assert_eq!(
            read_local(&file).unwrap(),
            "- [ ] **RAL-1: one.**\n- [ ] **RAL-2: two.**\n"
        );
        assert!(read_local(&dir.join("missing.md")).is_err());
        std::fs::remove_dir_all(&dir).ok();
    }
}
