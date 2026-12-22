//! Indexed relations: file-local occurrences survive a generation
//! lifecycle and are invalidated exactly when their owning file changes
//! or disappears. Relations never claim a resolved target.

use omengrep::index::{self, Incremental, Index};
use omengrep::model::DeterministicEmbedder;
use omengrep::relations::RelationKind;

fn build(root: &std::path::Path) {
    index::build(root, &DeterministicEmbedder::default(), true).unwrap();
}

#[test]
fn relations_are_indexed_lexically_and_updated_incrementally() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let a = root.join("a.rs");
    let b = root.join("b.rs");
    std::fs::write(&a, "use std::collections::HashMap;\n\nfn caller() {\n    parse_config();\n    helper::run();\n}\n").unwrap();
    std::fs::write(&b, "fn helper() { parse_config(); }\n").unwrap();

    // Lexical builds index relations too: no model is involved.
    index::build_lexical(root, true, Incremental::Auto).unwrap();
    let idx = Index::open(root).unwrap();
    assert_eq!(
        idx.lookup_refs("parse_config", Some(RelationKind::Call))
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        idx.lookup_refs("HashMap", Some(RelationKind::Import))
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        idx.likely_called_names_in_file("a.rs").unwrap(),
        ["parse_config", "run"]
    );

    // Editing only a.rs replaces its relations; b.rs keeps its own.
    std::fs::write(&a, "fn caller() {\n    renamed_call();\n}\n").unwrap();
    build(root);
    let idx = Index::open(root).unwrap();
    assert!(
        idx.lookup_refs("run", Some(RelationKind::Call))
            .unwrap()
            .is_empty()
    );
    assert!(
        idx.lookup_refs("HashMap", Some(RelationKind::Import))
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        idx.lookup_refs("parse_config", Some(RelationKind::Call))
            .unwrap()
            .iter()
            .map(|r| r.file.as_str())
            .collect::<Vec<_>>(),
        ["b.rs"]
    );
    assert_eq!(
        idx.likely_called_names_in_file("a.rs").unwrap(),
        ["renamed_call"]
    );

    // Deleting b.rs removes its relations; other files are untouched.
    std::fs::remove_file(&b).unwrap();
    build(root);
    let idx = Index::open(root).unwrap();
    assert!(idx.lookup_refs("parse_config", None).unwrap().is_empty());
    assert_eq!(
        idx.likely_called_names_in_file("a.rs").unwrap(),
        ["renamed_call"]
    );
}
