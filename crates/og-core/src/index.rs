//! Index lifecycle: build a generation, publish atomically via CURRENT,
//! open the published generation, locate index roots by walking up.
//!
//! Layout:
//! ```text
//! .og/
//! ├── LOCK                     # stable writer lock, retained by clean
//! ├── CURRENT                  # pointer file: generation dir name
//! └── generations/
//!     └── g-<hash>/
//!         ├── catalog.sqlite  # files, blocks, block_fts, block_trigram
//!         ├── vectors-000.bin  # fp16 rows in blocks.id order
//!         └── manifest.json
//! ```

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use rayon::prelude::*;

use crate::catalog;
use crate::manifest::{MANIFEST_VERSION, Manifest};
use crate::model::Embedder;
use crate::scan;
use crate::types::IndexStats;
use crate::vectors::{VectorStore, VectorWriter};

pub const INDEX_DIR: &str = ".og";

const FIRST_SEARCH_BUDGET: scan::Budget = scan::Budget {
    entries: 4_000,
    bytes: 32 * 1024 * 1024,
};

/// A published, opened index generation ready for search.
pub struct Index {
    dir: PathBuf,
    query_model: Option<Box<dyn Embedder>>,
    pub manifest: Manifest,
    pub conn: rusqlite::Connection,
    pub vectors: VectorStore,
}

impl Index {
    pub fn open(index_root: &Path) -> Result<Self> {
        validate_index_root_encoding(index_root)?;
        let og_dir = index_root.join(INDEX_DIR);
        let pointer = og_dir.join("CURRENT");
        let open_current = |current: &str| {
            let name = current.trim();
            anyhow::ensure!(
                valid_generation_name(name),
                "invalid CURRENT generation name"
            );
            Self::open_generation(&og_dir.join("generations").join(name))
                .with_context(|| format!("opening generation {name}"))
        };
        let current =
            std::fs::read_to_string(&pointer).context("no index found — run 'og build' first")?;
        // GC can remove a generation between reading CURRENT and opening
        // both components. Retry if a writer moved the pointer meanwhile.
        let result = open_current(&current);
        if result.is_err()
            && let Ok(next) = std::fs::read_to_string(&pointer)
            && next != current
        {
            return open_current(&next);
        }
        result
    }

    fn open_generation(dir: &Path) -> Result<Self> {
        let manifest = Manifest::read(&dir.join("manifest.json"))?;
        anyhow::ensure!(
            manifest.schema_version == catalog::SCHEMA_VERSION,
            "index schema {} unsupported — run 'og build' to rebuild",
            manifest.schema_version
        );
        let conn = catalog::open_readonly(&dir.join("catalog.sqlite"))?;
        anyhow::ensure!(
            manifest.pending_blocks <= manifest.blocks
                && (manifest.dims == 0) == manifest.model_id.is_empty()
                && (manifest.dims != 0 || manifest.pending_blocks == manifest.blocks),
            "invalid vector metadata"
        );
        let vectors = if manifest.dims == 0 {
            VectorStore::empty()
        } else {
            let vectors = VectorStore::open(&dir.join("vectors-000.bin"), manifest.dims)?;
            let sql = if manifest.pending_blocks == 0 {
                "SELECT coalesce(max(id), 0) FROM blocks"
            } else {
                "SELECT coalesce(max(id), 0) FROM blocks WHERE vector_pending = 0"
            };
            let last_id: i64 = conn.query_row(sql, [], |r| r.get(0))?;
            anyhow::ensure!(
                vectors.len() as i64 >= last_id,
                "vector store is missing rows"
            );
            vectors
        };
        Ok(Self {
            dir: dir.to_path_buf(),
            query_model: None,
            manifest,
            conn,
            vectors,
        })
    }

    pub(crate) fn embed_query(&self, query: &str) -> Result<Vec<f32>> {
        let temporary;
        let model = if let Some(model) = &self.query_model {
            model
        } else {
            temporary = crate::model::embedder_for(&self.manifest.model_id)?;
            &temporary
        };
        anyhow::ensure!(
            model.dims() == self.vectors.dims(),
            "model/vector dimension mismatch"
        );
        model
            .embed(&[query])?
            .pop()
            .context("model returned no query embedding")
    }

    pub fn generation_dir(&self) -> &Path {
        &self.dir
    }

    /// Check freshness against this opened snapshot without loading the model.
    pub fn needs_update(&self, index_root: &Path) -> Result<bool> {
        source_plan(index_root, Some(self))?.is_stale()
    }
}

fn validate_index_root_encoding(root: &Path) -> Result<()> {
    anyhow::ensure!(root.to_str().is_some(), "index root path must be UTF-8");
    Ok(())
}

fn valid_generation_name(name: &str) -> bool {
    name.starts_with("g-") && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// Use only a real directory for mutable index data. A symlink may point
/// outside the project; builds and clean must not mutate that target.
fn ensure_index_dir(path: &Path) -> Result<()> {
    match std::fs::create_dir(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            anyhow::ensure!(
                std::fs::symlink_metadata(path)?.file_type().is_dir(),
                "index path is not a real directory: {}",
                path.display()
            );
            Ok(())
        }
        Err(e) => Err(e).with_context(|| format!("creating index directory {}", path.display())),
    }
}

fn open_writer_lock(og_dir: &Path) -> Result<std::fs::File> {
    ensure_index_dir(og_dir)?;
    Ok(std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(og_dir.join("LOCK"))?)
}

fn lock_writer(og_dir: &Path) -> Result<std::fs::File> {
    let file = open_writer_lock(og_dir)?;
    file.lock().context("locking index for writing")?;
    Ok(file)
}

/// Remove index data while serializing with builds. Keep the lock inode so
/// concurrent writers can never lock different files for the same index.
pub fn clean(root: &Path) -> Result<()> {
    let og_dir = root.join(INDEX_DIR);
    let _lock = lock_writer(&og_dir)?;
    // Unpublish first so new readers don't try to open the files we remove.
    match std::fs::remove_file(og_dir.join("CURRENT")) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    for entry in std::fs::read_dir(&og_dir)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        match entry.file_name().to_str() {
            Some("generations" | "vectors") if kind.is_dir() => {
                std::fs::remove_dir_all(entry.path())?
            }
            Some(
                "generations" | "vectors" | "CURRENT.tmp" | "manifest.json" | ".manifest.json.tmp"
                | "vectors.omen" | "vectors.segments" | "vectors.vecs" | "vectors.wal"
                | "vectors.wal.meta",
            ) if kind.is_file() || kind.is_symlink() => std::fs::remove_file(entry.path())?,
            _ => {} // Preserve unrelated files and the writer lock.
        }
    }
    Ok(())
}

/// Find the nearest enclosing index root: walk up from `start` looking for
/// `.og/CURRENT`. Returns (index_root, found).
pub fn find_index_root(start: &Path) -> (PathBuf, bool) {
    let mut dir = start.canonicalize().unwrap_or_else(|_| start.to_path_buf());
    loop {
        if dir.join(INDEX_DIR).join("CURRENT").exists() {
            return (dir, true);
        }
        if !dir.pop() {
            return (start.to_path_buf(), false);
        }
    }
}

/// Build or incrementally update the index for `root`, publishing atomically.
///
/// Policy (tk-0ql2):
/// - No previous generation, model identity change, or schema change:
///   full build into a fresh staging dir.
/// - Otherwise: copy the previous generation's catalog + sidecar as the
///   staging base, diff file fingerprints, re-extract changed files and
///   embed pending blocks. Delete vanished files' blocks (zero their vector
///   rows), then republish under a content- and model-derived name.
pub fn build(root: &Path, embedder: &dyn Embedder, quiet: bool) -> Result<IndexStats> {
    build_with(root, embedder, quiet, Incremental::Auto)
}

/// Whether the incremental path may be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Incremental {
    /// Use incremental when the previous generation is compatible.
    Auto,
    /// Force a full rebuild (corruption recovery, --force).
    Force,
}

pub fn build_with(
    root: &Path,
    embedder: &dyn Embedder,
    quiet: bool,
    mode: Incremental,
) -> Result<IndexStats> {
    build_with_model(root, Some(embedder), quiet, mode)
}

/// Refresh the catalog without loading a model. Missing vectors can be
/// backfilled from this snapshot when semantic search is requested.
pub fn build_lexical(root: &Path, quiet: bool, mode: Incremental) -> Result<IndexStats> {
    build_with_model(root, None, quiet, mode)
}

/// Resolve and validate the build root before model loading or index writes.
pub fn build_root(path: &Path) -> Result<PathBuf> {
    let root = path
        .canonicalize()
        .with_context(|| format!("opening index root {}", path.display()))?;
    anyhow::ensure!(
        root.is_dir(),
        "index root must be a directory: {}",
        root.display()
    );
    validate_index_root_encoding(&root)?;
    Ok(root)
}

fn build_with_model(
    root: &Path,
    embedder: Option<&dyn Embedder>,
    quiet: bool,
    mode: Incremental,
) -> Result<IndexStats> {
    let root = build_root(root)?;
    let og_dir = root.join(INDEX_DIR);
    let _lock = lock_writer(&og_dir)?;
    let previous = current_generation(&og_dir);
    let base = if mode == Incremental::Auto {
        previous.as_ref().and_then(|name| {
            let idx = Index::open_generation(&og_dir.join("generations").join(name)).ok()?;
            (idx.manifest.dims == 0
                || embedder.is_none_or(|model| {
                    idx.manifest.model_id == model.id() && idx.manifest.dims == model.dims()
                }))
            .then_some(idx)
        })
    } else {
        None
    };
    if !quiet && previous.is_some() && base.is_none() {
        if mode == Incremental::Force {
            eprintln!("Rebuilding (forced)");
        } else {
            eprintln!("Rebuilding (previous generation unreadable or incompatible)");
        }
    }

    let changes = source_plan(&root, base.as_ref())?.load()?;
    publish(&root, base, changes, embedder, quiet)
}

fn source_plan(root: &Path, base: Option<&Index>) -> Result<scan::Plan> {
    let previous = base
        .map(|idx| catalog::file_fingerprints(&idx.conn))
        .transpose()?
        .unwrap_or_default();
    scan::plan(root, previous, None)
}

/// First text search can build within the requested directory, never
/// its parent. Refuse oversized requests before taking the writer lock
/// or loading the model. An empty directory needs neither an index nor a
/// model.
pub(crate) fn open_on_demand(root: &Path, quiet: bool, semantic: bool) -> Result<Option<Index>> {
    validate_index_root_encoding(root)?;
    anyhow::ensure!(
        root.is_dir(),
        "No index found for {}; search a directory or run 'og build <directory>'",
        root.display()
    );
    let home = std::env::home_dir().and_then(|dir| dir.canonicalize().ok());
    anyhow::ensure!(
        root.parent().is_some() && home.as_deref() != Some(root),
        "Won't auto-index {}. Search a narrower directory or run 'og build' explicitly.",
        root.display()
    );

    let changes = scan::plan(root, Default::default(), Some(FIRST_SEARCH_BUDGET))
        .with_context(|| {
            format!(
                "Cannot auto-index {}. Search a narrower directory or run 'og build' explicitly.",
                root.display()
            )
        })?
        .load()?;
    if changes
        .changed
        .iter()
        .all(|file| file.source.trim().is_empty())
    {
        return Ok(None);
    }

    let og_dir = root.join(INDEX_DIR);
    let lock = lock_writer(&og_dir)?;
    // Another process may have initialized this root during the scan.
    // Reuse its generation and pinned model, not our default model.
    if og_dir.join("CURRENT").try_exists()? {
        drop(changes);
        drop(lock);
        return open_for_search(root, quiet, semantic).map(Some);
    }
    if !quiet {
        eprintln!("Building index for {} (first search)", root.display());
    }
    let model = semantic.then(crate::model::default_embedder).transpose()?;
    publish(root, None, changes, model.as_deref(), quiet)?;
    let mut index = Index::open(root)?;
    index.query_model = model;
    Ok(Some(index))
}

/// Apply changes against their base while the caller holds the writer lock.
fn publish(
    root: &Path,
    base: Option<Index>,
    changes: scan::Changes,
    embedder: Option<&dyn Embedder>,
    quiet: bool,
) -> Result<IndexStats> {
    let og_dir = root.join(INDEX_DIR);
    let generations = og_dir.join("generations");
    ensure_index_dir(&generations)?;
    let staging = generations.join(".staging");
    match std::fs::symlink_metadata(&staging) {
        Ok(metadata) if metadata.file_type().is_dir() => std::fs::remove_dir_all(&staging)?,
        Ok(_) => std::fs::remove_file(&staging)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    if !quiet {
        let ignored = scan::count_ignore_files(root);
        eprintln!(
            "Scanned {} files ({ignored} ignore files in effect)",
            changes.unchanged + changes.changed.len()
        );
    }
    if let Some(idx) = &base
        && changes.is_empty()
        && !needs_vectors(idx, embedder.is_some())
    {
        if !quiet {
            eprintln!("Index up to date");
        }
        return stats_from_conn(&idx.conn);
    }
    let scan::Changes {
        changed,
        removed: mut deleted,
        ..
    } = changes;

    let dims = embedder.map_or_else(
        || base.as_ref().map_or(0, |idx| idx.manifest.dims),
        Embedder::dims,
    );
    let model_id = embedder.map_or_else(
        || {
            base.as_ref()
                .map_or_else(String::new, |idx| idx.manifest.model_id.clone())
        },
        |model| model.id().to_string(),
    );
    let t0 = std::time::Instant::now();
    std::fs::create_dir(&staging)?;
    let catalog_path = staging.join("catalog.sqlite");
    let vectors_path = staging.join("vectors-000.bin");
    if let Some(base) = &base {
        if !quiet {
            eprintln!(
                "Updating {} changed, {} removed",
                changed.len(),
                deleted.len()
            );
        }
        std::fs::copy(base.dir.join("catalog.sqlite"), &catalog_path)?;
    }
    let conn = catalog::open(&catalog_path)?;
    if base.is_none() {
        catalog::init_schema(&conn)?;
    }
    let mut vectors = if let Some(base) = base.filter(|idx| idx.manifest.dims != 0) {
        std::fs::copy(base.dir.join("vectors-000.bin"), &vectors_path)?;
        Some(VectorWriter::open_existing(&vectors_path, dims)?)
    } else if dims != 0 {
        Some(VectorWriter::create(&vectors_path, dims)?)
    } else {
        None
    };

    deleted.sort_unstable();
    for path in deleted {
        remove_file(&conn, vectors.as_mut(), &path)?;
    }
    store_files(&conn, vectors.as_mut(), changed)?;
    if let (Some(model), Some(vectors)) = (embedder, vectors.as_mut()) {
        embed_pending(&conn, vectors, model)?;
    }
    if let Some(vectors) = vectors {
        vectors.finish()?;
    }
    let pending_blocks = conn.query_row(
        "SELECT count(*) FROM blocks WHERE vector_pending = 1",
        [],
        |r| r.get::<_, i64>(0),
    )? as usize;
    let stats = stats_from_conn(&conn)?;
    let content_hash = compute_content_hash(&conn)?;
    conn.pragma_update(None, "journal_mode", "DELETE")?;
    drop(conn);
    if !quiet {
        eprintln!(
            "Indexed {} blocks from {} files ({:.1}s)",
            stats.blocks,
            stats.files,
            t0.elapsed().as_secs_f64()
        );
        if stats.skipped > 0 {
            eprintln!("  {} files yielded no blocks", stats.skipped);
        }
    }

    let manifest = Manifest {
        version: MANIFEST_VERSION,
        root: root.to_string_lossy().into_owned(),
        model_id,
        dims,
        schema_version: catalog::SCHEMA_VERSION,
        blocks: stats.blocks,
        pending_blocks,
        files: stats.files,
        built_at: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
        content_hash,
    };

    // Manifest is written inside staging BEFORE the rename: the published
    // generation is complete and immutable the moment CURRENT flips.
    manifest.write(&staging.join("manifest.json"))?;

    // Reuse identical readable snapshots. Repair under a different
    // directory name rather than removing a directory CURRENT may name.
    let name_input = format!(
        "{}\x1f{}\x1f{}\x1f{}\x1f{}",
        manifest.content_hash,
        manifest.model_id,
        manifest.schema_version,
        manifest.dims,
        pending_blocks
    );
    let gen_hex = blake3::hash(name_input.as_bytes()).to_hex().to_string();
    let base_name = format!("g-{}", &gen_hex[..12]);
    let mut gen_name = base_name.clone();
    for suffix in 1.. {
        let final_dir = generations.join(&gen_name);
        if !final_dir.exists() {
            std::fs::rename(&staging, &final_dir)?;
            break;
        }
        if let Ok(idx) = Index::open_generation(&final_dir)
            && idx.manifest.content_hash == manifest.content_hash
            && idx.manifest.model_id == manifest.model_id
            && idx.manifest.dims == manifest.dims
            && idx.manifest.pending_blocks == pending_blocks
        {
            std::fs::remove_dir_all(&staging)?;
            break;
        }
        if !quiet {
            eprintln!("Replacing corrupt generation or hash collision: {gen_name}");
        }
        gen_name = format!("{base_name}-{suffix}");
    }

    // Publish: temp-write CURRENT + atomic rename.
    let current_tmp = og_dir.join("CURRENT.tmp");
    match std::fs::remove_file(&current_tmp) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    use std::io::Write as _;
    std::fs::File::create_new(&current_tmp)?.write_all(gen_name.as_bytes())?;
    if let Ok(d) = std::fs::File::open(og_dir.join("generations")) {
        let _ = d.sync_all();
    }
    std::fs::rename(&current_tmp, og_dir.join("CURRENT"))?;

    gc_generations(&og_dir, 2)?;

    Ok(stats)
}

/// Open a generation for catalog-only commands, refreshing without a model.
/// A warm search does not take the writer lock. The optimistic diff is
/// reusable only if its generation is still current and we did not wait
/// behind a competing writer.
pub fn open_fresh(index_root: &Path, quiet: bool) -> Result<Index> {
    open_for_search(index_root, quiet, false)
}

pub(crate) fn open_for_search(index_root: &Path, quiet: bool, semantic: bool) -> Result<Index> {
    let idx = Index::open(index_root)?;
    let changes = source_plan(index_root, Some(&idx))?.load()?;
    if changes.is_empty() && !needs_vectors(&idx, semantic) {
        return Ok(idx);
    }
    refresh(index_root, idx, changes, quiet, semantic)
}

fn needs_vectors(index: &Index, semantic: bool) -> bool {
    semantic && index.manifest.pending_blocks != 0
}

fn refresh(
    index_root: &Path,
    mut idx: Index,
    mut changes: scan::Changes,
    quiet: bool,
    semantic: bool,
) -> Result<Index> {
    let og_dir = index_root.join(INDEX_DIR);
    let lock = open_writer_lock(&og_dir)?;
    let waited = match lock.try_lock() {
        Ok(()) => false,
        Err(std::fs::TryLockError::WouldBlock) => {
            lock.lock().context("locking index for refresh")?;
            true
        }
        Err(e) => return Err(e).context("locking index for refresh"),
    };
    if waited
        || current_generation(&og_dir)
            .as_deref()
            .map(std::ffi::OsStr::new)
            != idx.dir.file_name()
    {
        idx = Index::open(index_root)?;
        changes = source_plan(index_root, Some(&idx))?.load()?;
        if changes.is_empty() && !needs_vectors(&idx, semantic) {
            return Ok(idx);
        }
    }
    let model = if !semantic {
        None
    } else if idx.manifest.dims == 0 {
        Some(crate::model::default_embedder()?)
    } else {
        let model = crate::model::embedder_for(&idx.manifest.model_id)?;
        anyhow::ensure!(
            model.dims() == idx.manifest.dims,
            "index model dimension mismatch — run 'og build --force'"
        );
        Some(model)
    };
    publish(index_root, Some(idx), changes, model.as_deref(), quiet)?;
    if !quiet {
        eprintln!("Index updated");
    }
    let mut index = Index::open(index_root)?;
    index.query_model = model;
    Ok(index)
}

/// Current generation dir name, if any.
fn current_generation(og_dir: &Path) -> Option<String> {
    std::fs::read_to_string(og_dir.join("CURRENT"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| valid_generation_name(s))
}

fn store_files(
    conn: &rusqlite::Connection,
    mut vectors: Option<&mut VectorWriter>,
    mut files: Vec<scan::SourceFile>,
) -> Result<()> {
    // Stable insertion order makes score ties reproducible across fresh builds.
    files.sort_unstable_by(|a, b| a.path.cmp(&b.path));
    let parsed: Vec<_> = files
        .into_par_iter()
        .map_init(crate::extract::Extractor::new, |extractor, file| {
            let blocks = extractor
                .extract(&file.path, &file.source)
                .with_context(|| format!("extracting {}", file.path))?;
            let hash = blake3::hash(file.source.as_bytes()).to_hex().to_string();
            Ok::<_, anyhow::Error>((file.path, file.fingerprint, hash, blocks))
        })
        .collect();
    for result in parsed {
        let (path, fingerprint, hash, blocks) = result?;
        remove_file(conn, vectors.as_deref_mut(), &path)?;
        catalog::insert_file(conn, &path, fingerprint, &hash, &blocks)?;
    }
    Ok(())
}

fn remove_file(
    conn: &rusqlite::Connection,
    vectors: Option<&mut VectorWriter>,
    path: &str,
) -> Result<()> {
    let deleted = catalog::delete_file(conn, path)?;
    if let Some(vectors) = vectors {
        vectors.zero_rows(&deleted)?;
    }
    Ok(())
}

/// Pending rows and their source are in the staging catalog. Backfill in
/// bounded batches; no source reread or replacement of existing vectors.
fn embed_pending(
    conn: &rusqlite::Connection,
    vectors: &mut VectorWriter,
    model: &dyn Embedder,
) -> Result<()> {
    {
        let mut stmt = conn.prepare(
            "SELECT id, block_type, name, content FROM blocks WHERE vector_pending = 1 ORDER BY id",
        )?;
        let mut rows = stmt.query([])?;
        loop {
            let mut ids = Vec::with_capacity(32);
            let mut texts = Vec::with_capacity(32);
            while ids.len() < 32
                && let Some(row) = rows.next()?
            {
                ids.push(row.get::<_, i64>(0)?);
                texts.push(format!(
                    "{} {}\n{}",
                    row.get_ref(1)?.as_str()?,
                    row.get_ref(2)?.as_str()?,
                    row.get_ref(3)?.as_str()?
                ));
            }
            if ids.is_empty() {
                break;
            }
            let input: Vec<_> = texts.iter().map(String::as_str).collect();
            let embeddings = model.embed(&input)?;
            anyhow::ensure!(
                ids.len() == embeddings.len(),
                "model returned the wrong number of embeddings"
            );
            for (id, vector) in ids.into_iter().zip(embeddings) {
                vectors.write_at(id, &vector)?;
            }
        }
    }
    conn.execute(
        "UPDATE blocks SET vector_pending = 0 WHERE vector_pending = 1",
        [],
    )?;
    Ok(())
}

fn stats_from_conn(conn: &rusqlite::Connection) -> Result<IndexStats> {
    Ok(IndexStats {
        files: catalog::count_files(conn)?,
        blocks: catalog::count_blocks(conn)?,
        skipped: catalog::count_empty_files(conn)?,
    })
}

fn compute_content_hash(conn: &rusqlite::Connection) -> Result<String> {
    let mut hasher = blake3::Hasher::new();
    let mut stmt =
        conn.prepare("SELECT path, size, mtime, ctime, hash FROM files ORDER BY path")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let f: String = row.get(0)?;
        let s: i64 = row.get(1)?;
        let m: i64 = row.get(2)?;
        let c: i64 = row.get(3)?;
        let h: String = row.get(4)?;
        hasher.update(format!("{f}\x1f{s}\x1f{m}\x1f{c}\x1f{h}\n").as_bytes());
    }
    Ok(hasher.finalize().to_hex().to_string())
}

fn gc_generations(og_dir: &Path, keep: usize) -> Result<()> {
    let current = std::fs::read_to_string(og_dir.join("CURRENT"))?;
    let current = current.trim();
    let mut gens: Vec<PathBuf> = std::fs::read_dir(og_dir.join("generations"))?
        .filter_map(|e| e.ok())
        .filter(|e| e.path().is_dir() && !e.file_name().to_string_lossy().starts_with('.'))
        .map(|e| e.path())
        .collect();
    // Keep CURRENT first, then most recent by modified time.
    gens.retain(|p| p.file_name().map(|n| n != current).unwrap_or(true));
    gens.sort_by_key(|p| std::cmp::Reverse(std::fs::metadata(p).and_then(|m| m.modified()).ok()));
    while gens.len() > keep.saturating_sub(1) {
        let victim = gens.pop();
        match victim {
            Some(v) => {
                let _ = std::fs::remove_dir_all(v);
            }
            None => break,
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::index::{Index, build, refresh, source_plan};
    use crate::model::DeterministicEmbedder;
    use crate::retrieve;

    #[test]
    fn refresh_discards_plan_when_another_writer_publishes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let model = DeterministicEmbedder::default();
        let file = root.join("sample.rs");
        std::fs::write(&file, "fn original() {}\n").unwrap();
        build(root, &model, true).unwrap();
        let original = Index::open(root).unwrap();

        std::fs::write(&file, "fn intermediate() {}\n").unwrap();
        let pending = source_plan(root, Some(&original)).unwrap().load().unwrap();
        assert!(!pending.is_empty());

        std::fs::write(&file, "fn published_later() {}\n").unwrap();
        build(root, &model, true).unwrap();
        let current = Index::open(root).unwrap();
        assert_ne!(original.generation_dir(), current.generation_dir());
        let refreshed = refresh(root, original, pending, true, false).unwrap();
        assert_eq!(refreshed.generation_dir(), current.generation_dir());
        let hits = retrieve::search(&refreshed, "published_later", 1, false).unwrap();
        assert_eq!(hits[0].name, "published_later");
    }
}
