//! Incremental generation and vector row integrity.
//!
//! Regression: SQLite reuses a freed max rowid on re-insert, so vector rows
//! MUST be written at the rowids SQLite actually assigned — never at
//! append-arithmetic positions. The original bug: modify the file holding
//! the highest rowids → its blocks re-insert at the freed rowid while the
//! vector lands at max+1 → misalignment → vector-channel hydration errors
//! and silently wrong rankings.

use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use omengrep::index::{self, Incremental, Index};
use omengrep::model::DeterministicEmbedder;
use omengrep::model::Embedder;
use omengrep::retrieve;

// The source tempdir no longer owns its index. Remove only this fixture's cache.
struct Fixture(tempfile::TempDir);

impl Drop for Fixture {
    fn drop(&mut self) {
        let cache = index::cache_dir(self.0.path()).unwrap();
        if cache.exists() {
            std::fs::remove_dir_all(cache).unwrap();
        }
    }
}

fn write(path: &Path, content: &str) {
    std::fs::write(path, content).unwrap();
}

fn build(root: &Path) {
    index::build(root, &DeterministicEmbedder::default(), true).unwrap();
}

fn open_catalog(snapshot: &Index) -> rusqlite::Connection {
    rusqlite::Connection::open_with_flags(
        snapshot.generation_dir().join("catalog.sqlite"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap()
}

fn vector_row(snapshot: &Index, name: &str) -> Vec<u8> {
    let rowid: i64 = open_catalog(snapshot)
        .query_row("SELECT id FROM blocks WHERE name = ?1", [name], |r| {
            r.get(0)
        })
        .unwrap();
    vector_at(snapshot, rowid)
}

fn vector_at(snapshot: &Index, rowid: i64) -> Vec<u8> {
    let mut vector = vec![0; snapshot.manifest().dims * 2];
    let mut file = std::fs::File::open(snapshot.generation_dir().join("vectors-000.bin")).unwrap();
    file.seek(SeekFrom::Start(
        u64::try_from(rowid - 1).unwrap() * vector.len() as u64,
    ))
    .unwrap();
    file.read_exact(&mut vector).unwrap();
    vector
}

fn expected_fp16(model: &dyn Embedder, source: &str) -> Vec<u8> {
    model.embed_documents(&[source]).unwrap()[0]
        .iter()
        .flat_map(|&v| half::f16::from_f32(v).to_le_bytes())
        .collect()
}

#[test]
fn incremental_updates_keep_vector_rows_aligned() {
    let dir = Fixture(tempfile::tempdir().unwrap());
    let root = dir.0.path();
    let src = root.join("src");
    std::fs::create_dir_all(&src).unwrap();

    write(&src.join("a.rs"), "fn alpha() {}\n");
    write(&src.join("b.rs"), "fn beta() {}\n"); // b gets the highest rowid
    build(root);

    // Modify the file holding the max rowid: delete frees its rowid, and
    // SQLite re-assigns the same freed rowid (not max+1) on re-insert.
    write(
        &src.join("b.rs"),
        "fn beta_v2() { println!(\"changed\"); }\n",
    );
    build(root);

    let idx = Index::open(root).unwrap();

    // BM25 + vector channels hydrate every hit (misalignment would fail
    // hydration with "Query returned no rows" or return wrong blocks).
    let results = retrieve::search(&idx, "beta_v2", 5, true).unwrap();
    assert!(
        results.iter().any(|r| r.name == "beta_v2"),
        "updated block not found: {:?}",
        results.iter().map(|r| r.name.as_str()).collect::<Vec<_>>()
    );

    assert_eq!(
        vector_row(&idx, "beta_v2"),
        expected_fp16(
            &DeterministicEmbedder::default(),
            "function beta_v2\nfn beta_v2() { println!(\"changed\"); }"
        )
    );

    // Similar-code (file#name path) works on the updated generation.
    let similar = retrieve::similar(
        &idx,
        "src/b.rs",
        &omengrep::types::BlockRef::Name("beta_v2".into()),
        3,
    )
    .unwrap();
    assert!(
        similar.iter().all(|r| r.name != "beta_v2"),
        "reference block must be excluded"
    );
}

#[test]
fn incremental_deletion_removes_blocks() {
    let dir = Fixture(tempfile::tempdir().unwrap());
    let root = dir.0.path();
    let src = root.join("src");
    std::fs::create_dir_all(&src).unwrap();

    write(&src.join("a.rs"), "fn alpha() {}\n");
    write(&src.join("b.rs"), "fn beta() {}\n");
    build(root);

    std::fs::remove_file(src.join("a.rs")).unwrap();
    build(root);

    let idx = Index::open(root).unwrap();
    let conn = open_catalog(&idx);
    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM blocks WHERE file = 'src/a.rs'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(count, 0, "deleted file still has blocks");
    let files: i64 = conn
        .query_row("SELECT COUNT(*) FROM files", [], |r| r.get(0))
        .unwrap();
    assert_eq!(files, 1);
}

#[test]
fn multi_batch_refresh_handles_binary_gaps_and_late_deletions() {
    let dir = Fixture(tempfile::tempdir().unwrap());
    let root = dir.0.path();
    for n in 0..520 {
        write(&root.join(format!("item{n:03}.txt")), "source");
    }
    index::build_lexical(root, true, Incremental::Auto).unwrap();
    assert_eq!(Index::open(root).unwrap().manifest().files, 520);
    for n in 0..512 {
        std::fs::write(root.join(format!("ignored{n:03}.txt")), b"binary\0").unwrap();
    }
    write(&root.join("item519.txt"), "latechange");
    std::fs::write(root.join("item518.txt"), b"binary\0").unwrap();
    let refreshed = index::open_fresh(root, true).unwrap();
    assert_eq!(refreshed.manifest().files, 519);
    let hits = retrieve::search(&refreshed, "latechange", 1, false).unwrap();
    assert_eq!(hits[0].file, "item519.txt");
    assert!(!refreshed.needs_update().unwrap());
}

#[test]
fn generation_names_mix_model_identity() {
    // Same content, different models => different generation names; the
    // manifest in staging is published with the rename (never mutated in
    // place under the old generation name).
    let dir = Fixture(tempfile::tempdir().unwrap());
    let root = dir.0.path();
    std::fs::create_dir_all(root.join("src")).unwrap();
    write(&root.join("src/x.rs"), "fn xray() {}\n");

    let det = DeterministicEmbedder::default();
    index::build_with(root, &det, true, Incremental::Auto).unwrap();
    let gen1 = index_dir_generation(root);

    // Rebuild same content + same model: republishes the same name.
    index::build_with(root, &det, true, Incremental::Auto).unwrap();
    let gen2 = index_dir_generation(root);
    assert_eq!(
        gen1, gen2,
        "same content+model must republish same generation"
    );

    let model = CountingEmbedder {
        id_override: Some("test-alternate-model"),
        ..Default::default()
    };
    index::build(root, &model, true).unwrap();
    assert_ne!(index_dir_generation(root), gen2);
    assert_eq!(Index::open(root).unwrap().manifest().model_id, model.id());
    assert_eq!(model.calls.load(std::sync::atomic::Ordering::Relaxed), 1);
}

#[test]
fn staging_leftovers_are_cleaned_on_next_build() {
    let dir = Fixture(tempfile::tempdir().unwrap());
    let root = dir.0.path();
    std::fs::create_dir_all(root.join("src")).unwrap();
    write(&root.join("src/y.rs"), "fn yankee() {}\n");
    build(root);

    // Simulate an interrupted build: leftover .staging directory.
    let staging = index::cache_dir(root)
        .unwrap()
        .join("generations")
        .join(".staging");
    std::fs::create_dir_all(&staging).unwrap();
    write(&staging.join("garbage.txt"), "interrupted");

    build(root);
    assert!(
        !staging.exists(),
        "staging must be cleared by the next build"
    );
    assert!(Index::open(root).is_ok(), "index remains readable");
}

#[derive(Default)]
struct CountingEmbedder {
    inner: DeterministicEmbedder,
    calls: std::sync::atomic::AtomicUsize,
    fail: bool,
    id_override: Option<&'static str>,
    dims_override: Option<usize>,
}

impl Embedder for CountingEmbedder {
    fn id(&self) -> &str {
        self.id_override.unwrap_or_else(|| self.inner.id())
    }
    fn dims(&self) -> usize {
        self.dims_override.unwrap_or_else(|| self.inner.dims())
    }
    fn similarity_floor(&self) -> f32 {
        self.inner.similarity_floor()
    }

    fn embed_documents(&self, texts: &[&str]) -> anyhow::Result<Vec<Vec<f32>>> {
        anyhow::ensure!(!self.fail, "test embedding failure");
        self.calls
            .fetch_add(texts.len(), std::sync::atomic::Ordering::Relaxed);
        self.inner.embed_documents(texts)
    }
}

#[test]
fn rebuild_only_embeds_changed_sources() {
    let dir = Fixture(tempfile::tempdir().unwrap());
    let root = dir.0.path();
    write(&root.join("a.rs"), "fn first() {}\n");
    write(&root.join("b.rs"), "fn second() {}\n");

    let mut model = CountingEmbedder::default();
    index::build(root, &model, true).unwrap();
    assert_eq!(*model.calls.get_mut(), 2);
    let original = index_dir_generation(root);

    *model.calls.get_mut() = 0;
    index::build(root, &model, true).unwrap();
    assert_eq!(*model.calls.get_mut(), 0);
    assert_eq!(index_dir_generation(root), original);

    write(&root.join("a.rs"), "fn first_revised() {}\n");
    index::build(root, &model, true).unwrap();
    assert_eq!(*model.calls.get_mut(), 1);
    assert_ne!(index_dir_generation(root), original);
}

#[test]
fn table_formatting_edits_refresh_source_without_reencoding_cells() {
    let dir = Fixture(tempfile::tempdir().unwrap());
    let root = dir.0.path();
    let path = root.join("guide.md");
    let mut model = CountingEmbedder::default();
    let original = "# Guide\n| Key | Default |\n|---|---|\n| `timeout` | 30 |\n";
    write(&path, original);
    index::build(root, &model, true).unwrap();
    assert_eq!(*model.calls.get_mut(), 1);

    let edited = original.replace("`timeout`", "   timeout   ");
    write(&path, &edited);
    index::build(root, &model, true).unwrap();
    assert_eq!(*model.calls.get_mut(), 1);
    let snapshot = Index::open(root).unwrap();
    let hits = retrieve::search(&snapshot, "timeout", 1, false).unwrap();
    assert_eq!(hits[0].content.as_deref(), Some(edited.as_str()));
    assert_eq!((hits[0].line, hits[0].end_line), (1, 4));

    write(&path, &edited.replace("30", "120"));
    index::build(root, &model, true).unwrap();
    assert_eq!(*model.calls.get_mut(), 2);
}

#[test]
fn edited_file_reuses_ready_inputs_across_row_moves_and_duplicates() {
    let dir = Fixture(tempfile::tempdir().unwrap());
    let root = dir.0.path();
    let file = root.join("edit.rs");
    let mut model = CountingEmbedder::default();
    write(&file, "fn a() {}\nfn b() {}\nfn gone() {}\n");
    index::build(root, &model, true).unwrap();
    let old = Index::open(root).unwrap();
    let a = vector_row(&old, "a");
    let b = vector_row(&old, "b");
    assert_ne!(a, b);

    // Reusing the old maximum rowids must not overwrite the source rows
    // for later blocks. Identical inputs can share a source, not a destination.
    write(&file, "fn b() {}\nfn a() {}\nfn a() {}\nfn added() {}\n");
    *model.calls.get_mut() = 0;
    index::build(root, &model, true).unwrap();
    assert_eq!(*model.calls.get_mut(), 1);
    let next = Index::open(root).unwrap();
    assert_eq!(next.manifest().pending_blocks, 0);
    assert_eq!(vector_row(&next, "b"), b);
    let duplicates = open_catalog(&next)
        .prepare("SELECT id FROM blocks WHERE name = 'a'")
        .unwrap()
        .query_map([], |row| row.get::<_, i64>(0))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(duplicates.len(), 2);
    for id in duplicates {
        assert_eq!(vector_at(&next, id), a);
    }
    assert_eq!(vector_row(&old, "a"), a);
    assert_eq!(vector_row(&old, "b"), b);
    assert_eq!(next.manifest().blocks, 4);

    // A lexical refresh keeps usable vectors, but a second edit must not
    // mistake the pending row for an encoded document.
    write(&file, "fn a() { other(); }\nfn b() {}\n");
    index::build_lexical(root, true, Incremental::Auto).unwrap();
    let partial = Index::open(root).unwrap();
    assert_eq!(partial.manifest().pending_blocks, 1);
    assert_eq!(vector_row(&partial, "b"), b);
    write(&file, "fn b() {}\n\nfn a() { other(); }\n");
    *model.calls.get_mut() = 0;
    index::build(root, &model, true).unwrap();
    assert_eq!(*model.calls.get_mut(), 1);
    let ready = Index::open(root).unwrap();
    assert_eq!(vector_row(&ready, "b"), b);
    assert_eq!(
        vector_row(&ready, "a"),
        expected_fp16(&model, "function a\nfn a() { other(); }")
    );
}

#[test]
fn freshness_tracks_text_binary_transitions() {
    let dir = Fixture(tempfile::tempdir().unwrap());
    let root = dir.0.path();
    let file = root.join("payload");
    build(root);
    std::fs::write(&file, b"binary\0data").unwrap();
    let original = Index::open(root).unwrap();
    assert!(!original.needs_update().unwrap());
    assert_eq!(
        index::open_fresh(root, true).unwrap().generation_dir(),
        original.generation_dir()
    );

    write(&file, "resolvablepayload\n");
    assert!(original.needs_update().unwrap());
    let text = index::open_fresh(root, true).unwrap();
    assert_eq!(text.manifest().files, 1);
    assert_eq!(
        retrieve::search(&text, "resolvablepayload", 1, false)
            .unwrap()
            .len(),
        1
    );

    std::fs::write(&file, b"binary\0data").unwrap();
    assert!(text.needs_update().unwrap());
    let binary = index::open_fresh(root, true).unwrap();
    assert_eq!(binary.manifest().files, 0);
    assert!(
        retrieve::search(&binary, "resolvablepayload", 1, false)
            .unwrap()
            .is_empty()
    );
    assert!(!binary.needs_update().unwrap());
}

#[cfg(unix)]
#[test]
fn unreadable_changed_source_does_not_replace_the_generation() {
    use std::os::unix::fs::PermissionsExt;

    let dir = Fixture(tempfile::tempdir().unwrap());
    let root = dir.0.path();
    let edited = root.join("edited.rs");
    write(&edited, "fn old_symbol() {}\n");
    build(root);
    let original = Index::open(root).unwrap();
    write(&edited, "fn changed_symbol() {}\n");

    let chmod =
        |mode| std::fs::set_permissions(&edited, std::fs::Permissions::from_mode(mode)).unwrap();
    chmod(0o000);
    if std::fs::File::open(&edited).is_ok() {
        // Privileged CI users can bypass permission checks.
        chmod(0o600);
        return;
    }
    let failed = index::open_fresh(root, true);
    chmod(0o600);
    assert!(
        failed.is_err(),
        "an unreadable changed file must not become a deletion"
    );
    assert_eq!(
        Index::open(root).unwrap().generation_dir(),
        original.generation_dir()
    );
}

#[test]
fn semantic_build_backfills_lexical_changes_without_reembedding_unchanged_blocks() {
    let dir = Fixture(tempfile::tempdir().unwrap());
    let root = dir.0.path();
    write(&root.join("a.rs"), "fn alpha() {}\n");
    write(&root.join("b.rs"), "fn beta() {}\n");
    let mut model = CountingEmbedder::default();
    index::build_lexical(root, true, Incremental::Auto).unwrap();
    let lexical = Index::open(root).unwrap();
    assert_eq!(lexical.manifest().pending_blocks, 2);
    assert!(lexical.manifest().model_id.is_empty());
    index::build(root, &model, true).unwrap();
    let ready = Index::open(root).unwrap();
    assert_eq!(ready.manifest().pending_blocks, 0);

    write(&root.join("b.rs"), "fn beta_updated() {}\n");
    let partial = index::open_fresh(root, true).unwrap();
    assert_eq!(partial.manifest().pending_blocks, 1);
    assert_eq!(partial.manifest().model_id, ready.manifest().model_id);
    assert_eq!(vector_row(&ready, "alpha"), vector_row(&partial, "alpha"));
    model.fail = true;
    assert!(index::build(root, &model, true).is_err());
    let current = Index::open(root).unwrap();
    assert_eq!(current.generation_dir(), partial.generation_dir());
    assert_eq!(
        retrieve::search(&current, "beta_updated", 1, false).unwrap()[0].name,
        "beta_updated"
    );

    model.fail = false;
    *model.calls.get_mut() = 0;
    index::build(root, &model, true).unwrap();
    assert_eq!(*model.calls.get_mut(), 1);
    let final_index = Index::open(root).unwrap();
    assert_eq!(final_index.manifest().pending_blocks, 0);
    assert_eq!(
        vector_row(&final_index, "beta_updated"),
        expected_fp16(&model, "function beta_updated\nfn beta_updated() {}")
    );
}

#[test]
fn invalid_model_leaves_current_generation_untouched() {
    let dir = Fixture(tempfile::tempdir().unwrap());
    let root = dir.0.path();
    write(&root.join("source.rs"), "fn source() {}\n");
    build(root);
    let current = index_dir_generation(root);
    let model = CountingEmbedder {
        dims_override: Some(0),
        ..Default::default()
    };
    assert!(index::build(root, &model, true).is_err());
    assert_eq!(current, index_dir_generation(root));
}

#[test]
fn mismatched_pending_vectors_are_rebuilt_in_a_new_generation() {
    let dir = Fixture(tempfile::tempdir().unwrap());
    let root = dir.0.path();
    write(&root.join("sample.rs"), "fn available() {}\n");
    build(root);
    let original = Index::open(root).unwrap();
    let manifest = original.generation_dir().join("manifest.json");
    let mut value: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&manifest).unwrap()).unwrap();
    value["pending_blocks"] = 1.into();
    std::fs::write(&manifest, serde_json::to_vec(&value).unwrap()).unwrap();
    assert!(Index::open(root).is_err());
    build(root);
    let recovered = Index::open(root).unwrap();
    assert_eq!(recovered.manifest().pending_blocks, 0);
    assert_ne!(recovered.generation_dir(), original.generation_dir());
}

fn index_dir_generation(root: &Path) -> String {
    std::fs::read_to_string(index::cache_dir(root).unwrap().join("CURRENT"))
        .unwrap()
        .trim()
        .to_string()
}
