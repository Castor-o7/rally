//! RAL-239: each story heads one entry in docs/roadmap.md. The roadmap merges as a union
//! (`.gitattributes`, RAL-169), which keeps both sides' lines; when two branches edited the same
//! entry, a union keeps both texts, and the story is listed twice. This test is the guard: it fails
//! on such a merge, so the two texts are settled by hand rather than both kept. Entries are read
//! with the parser `rally next` uses.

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

#[test]
fn each_story_heads_one_entry() {
    let roadmap =
        std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/docs/roadmap.md")).unwrap();
    assert!(
        rally::next::items(&roadmap, "RAL").len() > 100,
        "the roadmap's entries weren't read"
    );
    assert_eq!(
        repeated(&roadmap),
        BTreeMap::new(),
        "a story heads more than one entry in docs/roadmap.md, as a union merge of two edits to it \
         leaves: keep the text its closing pull request wrote, and remove the other"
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
