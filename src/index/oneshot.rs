//! Explicit files, stdin and nonstandard directory walks never publish a cache.
use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::catalog;
use crate::index::{
    self, CATALOG_FILE, FIRST_SEARCH_BUDGET, Index, MANIFEST_FILE, VECTORS_FILE, embed_pending,
};
use crate::manifest::{MANIFEST_VERSION, Manifest};
use crate::model::{self, Embedder};
use crate::retrieve;
use crate::scan::{self, Fingerprint, MAX_FILE_SIZE, SourceFile, WalkOptions};
use crate::scope::Scope;
use crate::search::Filters;
use crate::types::SearchResult;
use crate::vectors::VectorWriter;

/// `None` denotes explicit stdin, never an implicit read from a pipe.
pub(crate) fn search(
    file: Option<&Path>,
    query: &str,
    k: usize,
    semantic: bool,
    filters: &Filters,
) -> Result<(PathBuf, Vec<SearchResult>, bool)> {
    let (root, name) = match file {
        Some(path) => (
            path.parent().context("missing file parent")?.to_owned(),
            path.file_name()
                .and_then(|s| s.to_str())
                .context("file name must be UTF-8")?,
        ),
        None => (std::env::current_dir()?.canonicalize()?, "-"),
    };
    if k == 0 || query.trim().is_empty() || !filters.matches_file(Path::new(name)) {
        return Ok((root, Vec::new(), false));
    }
    let source = match file {
        Some(path) => File::open(path)
            .map_err(anyhow::Error::from)
            .and_then(read_text)
            .with_context(|| format!("reading {}", path.display()))?,
        None => read_text(io::stdin().lock()).context("reading stdin")?,
    };

    let file = SourceFile {
        path: name.to_owned(),
        fingerprint: Fingerprint {
            size: source.len() as i64,
            mtime: 0,
            ctime: 0,
        },
        source,
    };
    search_files(root, vec![file], query, k, semantic, filters)
}

pub(crate) fn directory(
    root: &Path,
    query: &str,
    k: usize,
    semantic: bool,
    filters: &Filters,
    walk: WalkOptions,
) -> Result<(PathBuf, Vec<SearchResult>, bool)> {
    let mut files = scan::plan_with(root, Default::default(), Some(FIRST_SEARCH_BUDGET), walk)
        .context("one-off search too large or unreadable; narrow the search path")?
        .load()?
        .changed;
    files.retain(|f| filters.matches_file(Path::new(&f.path)));
    search_files(root.to_owned(), files, query, k, semantic, filters)
}

fn search_files(
    root: PathBuf,
    files: Vec<SourceFile>,
    query: &str,
    k: usize,
    semantic: bool,
    filters: &Filters,
) -> Result<(PathBuf, Vec<SearchResult>, bool)> {
    if files.is_empty() || k == 0 || query.trim().is_empty() {
        return Ok((root, Vec::new(), false));
    }
    // The catalog and mmap must close before the temporary directory.
    let dir = tempfile::tempdir()?;
    let conn = catalog::open(&dir.path().join(CATALOG_FILE))?;
    catalog::init_schema(&conn)?;
    let count = files.len();
    index::store_files(&conn, None, files)?;
    let blocks = catalog::count_blocks(&conn)?;
    if blocks == 0 {
        return Ok((root, Vec::new(), false));
    }
    let model = semantic.then(model::default_embedder).transpose()?;
    if let Some(model) = &model {
        let mut vectors = VectorWriter::create(&dir.path().join(VECTORS_FILE), model.dims())?;
        embed_pending(&conn, &mut vectors, model.as_ref())?;
        vectors.finish()?;
    }
    drop(conn);
    Manifest {
        version: MANIFEST_VERSION,
        root: root
            .to_str()
            .context("search root must be UTF-8")?
            .to_owned(),
        model_id: model
            .as_ref()
            .map_or_else(String::new, |m| m.id().to_owned()),
        dims: model.as_deref().map_or(0, Embedder::dims),
        schema_version: catalog::SCHEMA_VERSION,
        blocks,
        pending_blocks: if model.is_some() { 0 } else { blocks },
        files: count,
        built_at: 0,
        content_hash: String::new(),
    }
    .write(&dir.path().join(MANIFEST_FILE))?;
    let index = Index::open_generation(&root, dir.path())?.with_query_model(model)?;
    let (hits, lexical) =
        retrieve::search_with_signal(&index, query, k, semantic, filters, &Scope::All)?;
    Ok((root, hits, lexical))
}

fn read_text(input: impl Read) -> Result<String> {
    // Same per-file cap as the directory scanner, including for pipes and growing files.

    let mut bytes = Vec::new();
    input.take(MAX_FILE_SIZE + 1).read_to_end(&mut bytes)?;
    anyhow::ensure!(
        bytes.len() as u64 <= MAX_FILE_SIZE,
        "input exceeds {MAX_FILE_SIZE} bytes"
    );
    anyhow::ensure!(!bytes.contains(&0), "binary input contains a NUL byte");
    String::from_utf8(bytes).context("input must be UTF-8")
}
