//! RAL-239: each story heads one entry in docs/roadmap.md. The roadmap merges as a union
//! (`.gitattributes`, RAL-169), which keeps both sides' lines; when two branches edited the same
//! entry, a union keeps both texts, and the story is listed twice. This test is the guard: it fails
//! on such a merge, so the two texts are settled by hand rather than both kept. Entries are read
//! with the parser `rally next` uses.
//!
//! RAL-251: a story's entry is now a file of its own, `docs/roadmap.d/<ID>.md`, so two pull
//! requests never touch the same file (GitHub's merge button doesn't union the one roadmap). The
//! entries are read assembled, file and folder, as every reader reads them; a story file holds the
//! one entry it's named for; and a story reserved after this merged isn't appended to
//! docs/roadmap.md.

use std::collections::BTreeMap;

/// The story ids that head more than one entry, with how many.
fn repeated(roadmap: &str) -> BTreeMap<String, usize> {
    let Some(prefix) = rally::next::prefix_of(roadmap) else {
        return BTreeMap::new();
    };
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for item in rally::next::items(roadmap, &prefix) {
        *counts.entry(item.id).or_default() += 1;
    }
    counts.retain(|_, n| *n > 1);
    counts
}

/// The last story whose entry may be appended to docs/roadmap.md itself: every later one is a
/// file under docs/roadmap.d (RAL-251). It's the highest story reserved when RAL-251 merged, not
/// RAL-251 itself: the stories reserved before it (RAL-252 to 262) were written to append to the
/// file, and some merged first, so their entries stay where they are, blame dates and all, and an
/// open pull request among them needs no change. (258 when first written; RAL-259 to 262 were
/// reserved and merged, appended to the file, while RAL-251 was held for the service roll.)
const LAST_IN_THE_FILE: u64 = 262;

const ROADMAP: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/docs/roadmap.md");
const STORIES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/docs/roadmap.d");

#[test]
fn each_story_heads_one_entry() {
    let roadmap = rally::roadmap_d::read_local(std::path::Path::new(ROADMAP)).unwrap();
    assert!(
        rally::next::items(&roadmap, "RAL").len() > 100,
        "the roadmap's entries weren't read"
    );
    assert_eq!(
        repeated(&roadmap),
        BTreeMap::new(),
        "a story heads more than one entry in docs/roadmap.md and docs/roadmap.d together, as a \
         union merge of two edits to it leaves, or an entry written in both places: keep the text \
         its closing pull request wrote, and remove the other"
    );
}

#[test]
fn a_story_listed_twice_is_found() {
    let roadmap = "# Roadmap\n\n\
        - [x] **RAL-1: One.** Done when: it is.\n\
        - [ ] **RAL-2: Two, as one branch wrote it.** Done when: a.\n  more text.\n\
        - [ ] **RAL-2: Two, as the other wrote it.** Done when: b.\n\
        - [ ] **RAL-3: Three.** Done when: c.\n";
    assert_eq!(repeated(roadmap), BTreeMap::from([("RAL-2".to_owned(), 2)]));
}

/// RAL-251: each file under docs/roadmap.d is named for a story and holds that story's one entry.
#[test]
fn each_story_file_holds_its_own_entry() {
    let Ok(entries) = std::fs::read_dir(STORIES) else {
        return;
    };
    for entry in entries {
        let name = entry.unwrap().file_name().to_string_lossy().into_owned();
        let id = rally::roadmap_d::id_of_file(&name).unwrap_or_else(|| {
            panic!("docs/roadmap.d/{name} isn't named for a story, such as RAL-252.md")
        });
        let text = std::fs::read_to_string(format!("{STORIES}/{name}")).unwrap();
        let prefix = id.split_once('-').unwrap().0;
        let ids: Vec<String> = rally::next::items(&text, prefix)
            .into_iter()
            .map(|item| item.id)
            .collect();
        assert_eq!(
            ids,
            [id],
            "docs/roadmap.d/{name} must hold {id}'s entry and no other"
        );
    }
}

/// RAL-251: a story after LAST_IN_THE_FILE has its entry in docs/roadmap.d, not appended to the
/// file.
#[test]
fn a_new_story_is_not_appended_to_the_file() {
    let file = std::fs::read_to_string(ROADMAP).unwrap();
    let late: Vec<String> = rally::next::items(&file, "RAL")
        .into_iter()
        .filter(|item| {
            item.id
                .strip_prefix("RAL-")
                .and_then(|n| n.parse::<u64>().ok())
                .is_some_and(|n| n > LAST_IN_THE_FILE)
        })
        .map(|item| item.id)
        .collect();
    assert!(
        late.is_empty(),
        "{late:?} appended to docs/roadmap.md: a new story's entry is its own file, \
         docs/roadmap.d/<ID>.md, so pull requests don't conflict on GitHub"
    );
}
