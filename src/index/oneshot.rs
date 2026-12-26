//! Explicit files, stdin and nonstandard directory walks never publish a cache.
use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::index::{self, FIRST_SEARCH_BUDGET, Index};
use crate::model::QueryModels;
use crate::retrieve;
use crate::scan::{self, Fingerprint, MAX_FILE_SIZE, SourceFile, WalkOptions};
use crate::scope::Scope;
use crate::search::Filters;
use crate::types::SearchResult;

/// `None` denotes explicit stdin, never an implicit read from a pipe.
pub(crate) fn search(
    file: Option<&Path>,
    query: &str,
    k: usize,
    models: Option<&QueryModels>,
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
    search_files(root, vec![file], query, k, models, filters)
}

pub(crate) fn directory(
    root: &Path,
    query: &str,
    k: usize,
    models: Option<&QueryModels>,
    filters: &Filters,
    walk: WalkOptions,
) -> Result<(PathBuf, Vec<SearchResult>, bool)> {
    let mut files = scan::plan_with(root, Default::default(), Some(FIRST_SEARCH_BUDGET), walk)
        .context("one-off search too large or unreadable; narrow the search path")?
        .load()?
        .changed;
    files.retain(|f| filters.matches_file(Path::new(&f.path)));
    search_files(root.to_owned(), files, query, k, models, filters)
}

fn search_files(
    root: PathBuf,
    files: Vec<SourceFile>,
    query: &str,
    k: usize,
    models: Option<&QueryModels>,
    filters: &Filters,
) -> Result<(PathBuf, Vec<SearchResult>, bool)> {
    if files.iter().all(|f| f.source.trim().is_empty()) || k == 0 || query.trim().is_empty() {
        return Ok((root, Vec::new(), false));
    }
    // Keep the same storage and ranking path without publishing to the user cache.
    let mut scratch = tempfile::Builder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        scratch.permissions(std::fs::Permissions::from_mode(0o700));
    }
    let dir = scratch.tempdir()?;
    let model = models.map(QueryModels::load).transpose()?;
    let changes = scan::Changes {
        changed: files,
        removed: Vec::new(),
        unchanged: 0,
    };
    index::publish(&root, dir.path(), None, changes, model, true)?;
    let index = Index::open_at(&root, dir.path())?.with_models(models);
    let (hits, lexical) =
        retrieve::search_with_signal(&index, query, k, models.is_some(), filters, &Scope::All)?;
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
