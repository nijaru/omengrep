//! Index lifecycle: build a generation, publish atomically via CURRENT,
//! open the published generation, locate index roots by walking up.
//!
//! Layout:
//! ```text
//! <cache>/<root hash>/
//! ├── LOCK                     # stable writer lock, retained by clean
//! ├── CURRENT                  # pointer file: generation dir name
//! └── generations/
//!     └── g-<hash>/
//!         ├── catalog.sqlite  # files, blocks, block_fts, block_trigram
//!         ├── vectors-000.bin  # fp16 rows in blocks.id order
//!         └── manifest.json
//! ```

mod cache;
pub(crate) mod oneshot;
mod snapshot;
pub(crate) use snapshot::VectorQuery;

use std::io::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use rayon::prelude::*;

use crate::catalog;
use crate::manifest::{MANIFEST_VERSION, Manifest};
use crate::model::{Embedder, QueryModels};
use crate::scan;
use crate::types::{IndexStats, block_text};
use crate::vectors::VectorWriter;

pub use crate::index::snapshot::Index;

const GENERATIONS_DIR: &str = "generations";
const CURRENT_FILE: &str = "CURRENT";
const CATALOG_FILE: &str = "catalog.sqlite";
const MANIFEST_FILE: &str = "manifest.json";
const VECTORS_FILE: &str = "vectors-000.bin";

const FIRST_SEARCH_BUDGET: scan::Budget = scan::Budget {
    entries: 4_000,
    bytes: 32 * 1024 * 1024,
};

fn validate_index_root_encoding(root: &Path) -> Result<()> {
    anyhow::ensure!(root.to_str().is_some(), "index root path must be UTF-8");
    Ok(())
}

fn valid_generation_name(name: &str) -> bool {
    name.starts_with("g-") && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// Cache location for a directory, without creating it.
pub fn cache_dir(root: &Path) -> Result<PathBuf> {
    cache::for_root(&build_root(root)?)
}

fn open_writer_lock(root: &Path, og_dir: &Path) -> Result<std::fs::File> {
    cache::prepare(root, og_dir)?;
    let lock = og_dir.join("LOCK");
    cache::check_file(&lock)?;
    Ok(std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock)?)
}

fn lock_writer(root: &Path, og_dir: &Path) -> Result<std::fs::File> {
    let file = open_writer_lock(root, og_dir)?;
    file.lock().context("locking index for writing")?;
    Ok(file)
}

/// Clean the nearest published index, or a local interrupted build.
/// A retained LOCK alone must not shadow an enclosing index.
pub fn clean_nearest(start: &Path) -> Result<Option<PathBuf>> {
    // Moved or deleted checkouts have no current directory to resolve.
    // Resolve the surviving prefix (e.g. macOS /var -> /private/var),
    // then look up ONLY the former root. A typo must not clean its parent.
    if !start.try_exists()? {
        let absolute = std::path::absolute(start)?;
        let mut parent = absolute.as_path();
        while !parent.try_exists()? {
            parent = parent
                .parent()
                .context("cannot resolve former index root")?;
        }
        let tail = absolute.strip_prefix(parent)?;
        anyhow::ensure!(
            tail.components()
                .all(|part| matches!(part, std::path::Component::Normal(_))),
            "use the former absolute index root without '..'"
        );
        let root = parent.canonicalize()?.join(tail);
        let dir = cache::for_root(&root)?;
        anyhow::ensure!(
            dir.try_exists()?,
            "no directory or cached index for {}",
            start.display()
        );
        clean(&root, &dir)?;
        return Ok(Some(dir));
    }
    let start = build_root(start)?;
    let local = cache::for_root(&start)?;
    let root = if cache::entry(&local.join(GENERATIONS_DIR))?.is_some()
        || cache::entry(&local.join("CURRENT.tmp"))?.is_some()
    {
        start.as_path()
    } else if let Some(root) = find_index_root(&start)? {
        root
    } else {
        return Ok(None);
    };
    let og_dir = cache::for_root(root)?;
    clean(root, &og_dir)?;
    Ok(Some(og_dir))
}

/// Keep the lock inode so concurrent writers keep locking the same file.
fn clean(root: &Path, og_dir: &Path) -> Result<()> {
    let _lock = lock_writer(root, og_dir)?;
    // Unpublish first so new readers don't try to open the files we remove.
    match std::fs::remove_file(og_dir.join(CURRENT_FILE)) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    for entry in std::fs::read_dir(og_dir)? {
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

/// Find the nearest published index enclosing an already resolved path.
pub fn find_index_root(start: &Path) -> Result<Option<&Path>> {
    for dir in start.ancestors() {
        if cache::entry(&cache::for_root(dir)?.join(CURRENT_FILE))?.is_some() {
            return Ok(Some(dir));
        }
    }
    Ok(None)
}

/// Build or incrementally update the index with an explicitly supplied model.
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
    build_at(&build_root(root)?, Some(embedder), quiet, mode)
}

/// Validate the root before loading the default model.
pub fn build_default(root: &Path, quiet: bool, mode: Incremental) -> Result<IndexStats> {
    let root = build_root(root)?;
    let model = crate::model::default_embedder()?;
    build_at(&root, Some(model.as_ref()), quiet, mode)
}

/// Refresh the catalog without loading a model. Missing vectors can be
/// backfilled from this snapshot when semantic search is requested.
pub fn build_lexical(root: &Path, quiet: bool, mode: Incremental) -> Result<IndexStats> {
    build_at(&build_root(root)?, None, quiet, mode)
}

/// Resolve and validate the build root before model loading or index writes.
fn build_root(path: &Path) -> Result<PathBuf> {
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

/// Reuse only a readable generation in the same vector space. Always
/// apply changes to a staging copy, never to the reader's snapshot.
fn build_at(
    root: &Path,
    embedder: Option<&dyn Embedder>,
    quiet: bool,
    mode: Incremental,
) -> Result<IndexStats> {
    if let Some(model) = embedder {
        anyhow::ensure!(
            model.dims() != 0 && !model.id().is_empty(),
            "embedding model must have a name and nonzero dimensions"
        );
    }
    let og_dir = cache::for_root(root)?;
    let _lock = lock_writer(root, &og_dir)?;
    cache::check_dir(&og_dir.join(GENERATIONS_DIR))?;
    let previous = current_generation(&og_dir)?;
    let base = if mode == Incremental::Auto {
        previous.as_ref().and_then(|name| {
            let idx =
                Index::open_generation(root, &og_dir.join(GENERATIONS_DIR).join(name)).ok()?;
            embedder
                .is_none_or(|model| idx.accepts_model(model))
                .then_some(idx)
        })
    } else {
        None
    };
    // A malformed pointer still means a rebuild, not a first build.
    if !quiet && cache::entry(&og_dir.join(CURRENT_FILE))?.is_some() && base.is_none() {
        if mode == Incremental::Force {
            eprintln!("Rebuilding (forced)");
        } else {
            eprintln!("Rebuilding (previous generation unreadable or incompatible)");
        }
    }

    let changes = source_plan(root, base.as_ref())?.load()?;
    publish(root, &og_dir, base, changes, embedder, quiet)
}

fn source_plan(root: &Path, base: Option<&Index>) -> Result<scan::Plan> {
    let previous = base
        .map(|idx| catalog::file_fingerprints(idx.catalog()))
        .transpose()?
        .unwrap_or_default();
    scan::plan(root, previous, None)
}

/// First text search can build within the requested directory, never
/// its parent. Refuse oversized requests before taking the writer lock
/// or loading the model. An empty directory needs neither an index nor a
/// model.
pub(crate) fn open_on_demand(
    root: &Path,
    quiet: bool,
    models: Option<&QueryModels>,
) -> Result<Option<Index>> {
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

    let cache_dir = cache::for_root(root)?;
    let og_dir = cache_dir.as_path();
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

    let _lock = lock_writer(root, og_dir)?;
    // Another process may have initialized this root during the scan.
    // Reuse its generation and pinned model, not our default model.
    if cache::entry(&og_dir.join(CURRENT_FILE))?.is_some() {
        drop(changes);
        return refresh_locked(root, og_dir, None, quiet, models).map(Some);
    }
    if !quiet {
        let n = changes.changed.len();
        let unit = if n == 1 { "file" } else { "files" };
        eprintln!("Indexing {n} {unit} for the first search…");
    }
    let model = models.map(QueryModels::load).transpose()?;
    publish(root, og_dir, None, changes, model, true)?;
    Ok(Some(Index::open_at(root, og_dir)?.with_models(models)))
}

/// Apply changes against their base while the caller holds the writer lock.
fn publish(
    root: &Path,
    og_dir: &Path,
    base: Option<Index>,
    mut changes: scan::Changes,
    embedder: Option<&dyn Embedder>,
    quiet: bool,
) -> Result<IndexStats> {
    let generations = og_dir.join(GENERATIONS_DIR);
    cache::ensure_dir(&generations)?;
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
            changes.unchanged + changes.candidates()
        );
    }
    if let Some(idx) = &base
        && changes.is_empty()
        && !needs_vectors(idx, embedder.is_some())
    {
        if !quiet {
            eprintln!("Index up to date");
        }
        return stats_from_conn(idx.catalog());
    }

    let dims = embedder.map_or_else(
        || base.as_ref().map_or(0, |idx| idx.manifest().dims),
        Embedder::dims,
    );
    let model_id = embedder.map_or_else(
        || {
            base.as_ref()
                .map_or_else(String::new, |idx| idx.manifest().model_id.clone())
        },
        |model| model.id().to_string(),
    );
    let t0 = std::time::Instant::now();
    std::fs::create_dir(&staging)?;
    let catalog_path = staging.join(CATALOG_FILE);
    let vectors_path = staging.join(VECTORS_FILE);
    if let Some(base) = &base {
        if !quiet {
            eprintln!(
                "Updating {} changed, {} removed",
                changes.candidates(),
                changes.removed.len()
            );
        }
        std::fs::copy(base.generation_dir().join(CATALOG_FILE), &catalog_path)?;
    }
    let conn = catalog::open(&catalog_path)?;
    if base.is_none() {
        catalog::init_schema(&conn)?;
    }
    let mut vectors = if let Some(base) = base.as_ref().filter(|idx| idx.manifest().dims != 0) {
        std::fs::copy(base.generation_dir().join(VECTORS_FILE), &vectors_path)?;
        Some(VectorWriter::open_existing(&vectors_path, dims)?)
    } else if dims != 0 {
        Some(VectorWriter::create(&vectors_path, dims)?)
    } else {
        None
    };

    loop {
        changes.removed.sort_unstable();
        for path in changes.removed.drain(..) {
            remove_file(&conn, vectors.as_mut(), &path)?;
        }
        store_files(
            &conn,
            base.as_ref(),
            vectors.as_mut(),
            std::mem::take(&mut changes.changed),
        )?;
        if !changes.advance()? {
            break;
        }
    }
    drop(base);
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
    manifest.write(&staging.join(MANIFEST_FILE))?;

    // Reuse identical readable snapshots. Repair under a different
    // directory name rather than removing a directory CURRENT may name.
    let base_name = manifest.generation_name();
    let mut gen_name = base_name.clone();
    for suffix in 1.. {
        let final_dir = generations.join(&gen_name);
        if !final_dir.exists() {
            std::fs::rename(&staging, &final_dir)?;
            break;
        }
        if let Ok(idx) = Index::open_generation(root, &final_dir)
            && idx.manifest().same_generation(&manifest)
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
    std::fs::File::create_new(&current_tmp)?.write_all(gen_name.as_bytes())?;
    if let Ok(d) = std::fs::File::open(&generations) {
        let _ = d.sync_all();
    }
    std::fs::rename(&current_tmp, og_dir.join(CURRENT_FILE))?;

    if let Err(err) = gc_generations(&generations, &gen_name, 2)
        && !quiet
    {
        eprintln!("Index published; could not remove old generations: {err:#}");
    }

    Ok(stats)
}

/// Open a generation for catalog-only commands, refreshing without a model.
/// A warm search does not take the writer lock. The optimistic diff is
/// reusable only if its generation is still current and we did not wait
/// behind a competing writer.
pub fn open_fresh(index_root: &Path, quiet: bool) -> Result<Index> {
    open_for_search(&build_root(index_root)?, quiet, None)?
        .context("no index found — run 'og build' first")
}

/// A concurrent clean can retire CURRENT after discovery. Report that as
/// a cache miss, not corruption. Never rebuild an ancestor on a miss.
pub(crate) fn open_for_search(
    index_root: &Path,
    quiet: bool,
    models: Option<&QueryModels>,
) -> Result<Option<Index>> {
    let dir = cache::for_root(index_root)?;
    let pending = match Index::open_at(index_root, &dir) {
        Ok(idx) => {
            let changes = source_plan(index_root, Some(&idx))?.load()?;
            if changes.is_empty() && !needs_vectors(&idx, models.is_some()) {
                return Ok(Some(idx.with_models(models)));
            }
            Some((idx, changes))
        }
        // Retry once under the writer lock, even when a rebuild published
        // the same generation name. Real open errors propagate below.
        Err(_) => None,
    };
    refresh(index_root, &dir, pending, quiet, models)
}

fn needs_vectors(index: &Index, semantic: bool) -> bool {
    semantic && index.manifest().pending_blocks != 0
}

fn refresh(
    index_root: &Path,
    og_dir: &Path,
    pending: Option<(Index, scan::Changes)>,
    quiet: bool,
    models: Option<&QueryModels>,
) -> Result<Option<Index>> {
    let lock = open_writer_lock(index_root, og_dir)?;
    let waited = match lock.try_lock() {
        Ok(()) => false,
        Err(std::fs::TryLockError::WouldBlock) => {
            lock.lock().context("locking index for refresh")?;
            true
        }
        Err(e) => return Err(e).context("locking index for refresh"),
    };
    if cache::entry(&og_dir.join(CURRENT_FILE))?.is_none() {
        return Ok(None);
    }
    let pending = if waited { None } else { pending };
    refresh_locked(index_root, og_dir, pending, quiet, models).map(Some)
}

/// Caller owns LOCK. Discard an optimistic scan if its generation changed.
fn refresh_locked(
    index_root: &Path,
    og_dir: &Path,
    pending: Option<(Index, scan::Changes)>,
    quiet: bool,
    models: Option<&QueryModels>,
) -> Result<Index> {
    let (idx, changes) = match pending {
        Some((idx, changes))
            if current_generation(og_dir)?
                .as_deref()
                .map(std::ffi::OsStr::new)
                == idx.generation_dir().file_name() =>
        {
            (idx, changes)
        }
        _ => {
            let idx = Index::open_at(index_root, og_dir)?;
            let changes = source_plan(index_root, Some(&idx))?.load()?;
            if changes.is_empty() && !needs_vectors(&idx, models.is_some()) {
                return Ok(idx.with_models(models));
            }
            (idx, changes)
        }
    };
    let model = models
        .map(|models| idx.model_for_update(models))
        .transpose()?;
    publish(index_root, og_dir, Some(idx), changes, model, true)?;
    if !quiet {
        eprintln!("Index updated");
    }
    Ok(Index::open_at(index_root, og_dir)?.with_models(models))
}

/// A missing or malformed pointer is rebuildable; propagate filesystem I/O errors.
fn current_generation(og_dir: &Path) -> Result<Option<String>> {
    let pointer = og_dir.join(CURRENT_FILE);
    if !cache::entry(&pointer)?.is_some_and(|kind| kind.is_file()) {
        return Ok(None);
    }
    match std::fs::read_to_string(&pointer) {
        Ok(value) => Ok(valid_generation_name(value.trim()).then(|| value.trim().to_owned())),
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::InvalidData
            ) =>
        {
            Ok(None)
        }
        Err(e) => Err(e).with_context(|| format!("reading {}", pointer.display())),
    }
}

fn store_files(
    conn: &rusqlite::Connection,
    base: Option<&Index>,
    mut vectors: Option<&mut VectorWriter>,
    files: Vec<scan::SourceFile>,
) -> Result<()> {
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
        let previous = base
            .map(|idx| idx.file_vectors(&path))
            .transpose()?
            .unwrap_or_default();
        catalog::insert_file(conn, &path, fingerprint, &hash, &blocks, |block, id| {
            if !previous.is_empty()
                && let Some(bytes) = previous.get(&block_text(
                    &block.block_type,
                    &block.name,
                    &block.content,
                    &path,
                ))
                && let Some(writer) = vectors.as_deref_mut()
            {
                writer.write_encoded(id, bytes)?;
                return Ok(true);
            }
            Ok(false)
        })?;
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
            "SELECT id, block_type, name, content, file FROM blocks WHERE vector_pending = 1 ORDER BY id",
        )?;
        let mut rows = stmt.query([])?;
        loop {
            let mut ids = Vec::with_capacity(32);
            let mut texts = Vec::with_capacity(32);
            while ids.len() < 32
                && let Some(row) = rows.next()?
            {
                ids.push(row.get::<_, i64>(0)?);
                texts.push(block_text(
                    row.get_ref(1)?.as_str()?,
                    row.get_ref(2)?.as_str()?,
                    row.get_ref(3)?.as_str()?,
                    row.get_ref(4)?.as_str()?,
                ));
            }
            if ids.is_empty() {
                break;
            }
            let input: Vec<_> = texts.iter().map(String::as_str).collect();
            let embeddings = model.embed_documents(&input)?;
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

fn gc_generations(generations: &Path, current: &str, keep: usize) -> Result<()> {
    let mut gens: Vec<PathBuf> = std::fs::read_dir(generations)?
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.file_type().is_ok_and(|kind| kind.is_dir())
                && e.file_name().to_str().is_some_and(valid_generation_name)
        })
        .map(|e| e.path())
        .collect();
    // Keep CURRENT first, then most recent by modified time.
    gens.retain(|p| p.file_name().map(|n| n != current).unwrap_or(true));
    gens.sort_by_key(|p| std::cmp::Reverse(std::fs::metadata(p).and_then(|m| m.modified()).ok()));
    for victim in gens.into_iter().skip(keep.saturating_sub(1)) {
        // Publication already succeeded; an old generation can be retried later.
        let _ = std::fs::remove_dir_all(victim);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::index::{Index, build, refresh, source_plan};
    use crate::model::DeterministicEmbedder;
    use crate::retrieve;

    #[test]
    fn clean_between_discovery_and_refresh_returns_a_cache_miss() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let file = root.join("sample.rs");
        std::fs::write(&file, "fn original() {}")?;
        build(&root, &DeterministicEmbedder::default(), true)?;
        let original = Index::open(&root)?;
        std::fs::write(&file, "fn changed() {}")?;
        let pending = source_plan(&root, Some(&original))?.load()?;
        let cache = crate::index::clean_nearest(&root)?.unwrap();
        assert!(refresh(&root, &cache, Some((original, pending)), true, None)?.is_none());
        assert!(crate::index::open_for_search(&root, true, None)?.is_none());
        assert!(!cache.join("CURRENT").exists());
        std::fs::remove_dir_all(cache)?;
        Ok(())
    }

    #[test]
    fn refresh_discards_plan_when_another_writer_publishes() {
        let dir = tempfile::tempdir().unwrap();
        let root = &dir.path().canonicalize().unwrap();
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
        let cache = crate::index::cache_dir(root).unwrap();
        let refreshed = refresh(root, &cache, Some((original, pending)), true, None)
            .unwrap()
            .unwrap();
        assert_eq!(refreshed.generation_dir(), current.generation_dir());
        let hits = retrieve::search(&refreshed, "published_later", 1, false).unwrap();
        assert_eq!(hits[0].name, "published_later");
        drop((current, refreshed));
        std::fs::remove_dir_all(cache).unwrap();
    }
}
