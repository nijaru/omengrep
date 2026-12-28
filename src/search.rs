//! Query surface: hybrid text search and explicit block similarity.
use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use ignore::overrides::{Override, OverrideBuilder};
use regex::Regex;

pub use crate::scan::WalkOptions;

use crate::index;
use crate::model::QueryModels;
use crate::retrieve;
use crate::scope::Scope;
use crate::types::{FileRef, SearchResult};

pub type LocatedHit = (PathBuf, SearchResult);

/// Merge scoped matches without losing the index-relative identity of each file.
pub fn search_paths(
    query: &str,
    mut paths: Vec<PathBuf>,
    limit: usize,
    semantic: bool,
    quiet: bool,
    filters: &Filters,
    walk: WalkOptions,
) -> Result<(Vec<LocatedHit>, bool)> {
    if paths.is_empty() {
        paths.push(".".into());
    }
    let mut seen = HashSet::new();
    let multiple = paths.len() > 1;
    let models = semantic.then(QueryModels::default);
    // Keep one open snapshot for sibling paths, not one file handle per argument.
    let mut snapshot = None;
    let mut results = Vec::new();
    let mut lexical = false;
    for path in paths {
        let path = if path.as_os_str() == "-" {
            path
        } else {
            path.canonicalize()
                .with_context(|| format!("opening search path {}", path.display()))?
        };
        if !seen.insert(path.clone()) {
            continue;
        }
        let (root, hits, matched) = if path == Path::new("-") {
            index::oneshot::search(None, query, limit, models.as_ref(), filters)?
        } else if walk.hidden || walk.no_ignore {
            if path.is_file() {
                index::oneshot::search(Some(&path), query, limit, models.as_ref(), filters)?
            } else {
                index::oneshot::directory(&path, query, limit, models.as_ref(), filters, walk)?
            }
        } else {
            search_resolved(
                query,
                path,
                limit,
                models.as_ref(),
                quiet,
                filters,
                &mut snapshot,
            )?
        };
        lexical |= matched;
        // Keep sibling blocks in a file but don't return it again for overlapping scopes.
        if !multiple {
            return Ok((
                hits.into_iter().map(|h| (root.clone(), h)).collect(),
                lexical,
            ));
        }
        let files: HashSet<_> = results
            .iter()
            .map(|(root, hit): &LocatedHit| root.join(&hit.file))
            .collect();
        results.extend(
            hits.into_iter()
                .filter(|hit| !files.contains(&root.join(&hit.file)))
                .map(|hit| (root.clone(), hit)),
        );
        // Exact definitions score above fused candidates. Preserve path order on ties.
        results.sort_by(|a, b| b.1.score.total_cmp(&a.1.score));
        results.truncate(limit);
    }
    Ok((results, lexical))
}

fn search_resolved(
    query: &str,
    start: PathBuf,
    num_results: usize,
    models: Option<&QueryModels>,
    quiet: bool,
    filters: &Filters,
    snapshot: &mut Option<index::Index>,
) -> Result<(PathBuf, Vec<SearchResult>, bool)> {
    if num_results == 0 || query.trim().is_empty() {
        return Ok((start, Vec::new(), false));
    }
    let found = index::find_index_root(&start)?;
    if let Some(root) = found
        && snapshot
            .as_ref()
            .is_none_or(|idx| Path::new(&idx.manifest().root) != root)
    {
        *snapshot = index::open_for_search(root, quiet, models)?;
    }
    let index_root = if let Some(root) = found.filter(|_| snapshot.is_some()) {
        root
    } else if start.is_file() {
        return index::oneshot::search(Some(&start), query, num_results, models, filters);
    } else if auto_build_enabled() {
        let Some(index) = index::open_on_demand(&start, quiet, models)? else {
            return Ok((start, Vec::new(), false));
        };
        *snapshot = Some(index);
        start.as_path()
    } else {
        anyhow::bail!(
            "No index found. Automatic indexing is disabled; run 'og build <directory>'."
        );
    };
    let scope = Scope::within(index_root, &start)?;
    let idx = snapshot.as_ref().expect("selected index");
    let (hits, lexical) =
        retrieve::search_with_signal(idx, query, num_results, models.is_some(), filters, &scope)?;
    Ok((index_root.to_path_buf(), hits, lexical))
}

fn auto_build_enabled() -> bool {
    std::env::var_os("OG_AUTO_BUILD").is_none_or(|value| {
        matches!(
            value.to_string_lossy().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes"
        )
    })
}

/// Similar-code search from a named block or a 1-based line.
pub fn run_similar(
    reference: &FileRef,
    path: Option<&Path>,
    k: usize,
    with_semantic: bool,
    quiet: bool,
    filters: &Filters,
) -> Result<(PathBuf, retrieve::SimilarMatches)> {
    let abs = reference
        .path
        .canonicalize()
        .with_context(|| format!("opening reference file {}", reference.path.display()))?;
    anyhow::ensure!(abs.is_file(), "reference must be a file: {}", abs.display());
    let index_root = index::find_index_root(&abs)?.context(
        "No index found for the reference. Search its directory or run 'og build <directory>'.",
    )?;
    let scope_path = path
        .map(|path| {
            path.canonicalize()
                .with_context(|| format!("opening search path {}", path.display()))
        })
        .transpose()?;
    let scope = scope_path
        .as_deref()
        .map_or(Ok(Scope::All), |path| Scope::within(index_root, path))?;
    let models = with_semantic.then(QueryModels::default);
    let idx = index::open_for_search(index_root, quiet, models.as_ref())?
        .context("index removed during search; run 'og build' first")?;
    let rel = abs
        .strip_prefix(index_root)?
        .to_str()
        .context("reference path is not UTF-8")?;
    let hits = retrieve::similar_filtered(
        &idx,
        (rel, &reference.block),
        k,
        with_semantic,
        filters,
        &scope,
    )?;
    Ok((index_root.to_path_buf(), hits))
}

/// Query restrictions shared by text and similar-code search.
#[derive(Default)]
pub struct Filters {
    exts: HashSet<String>,
    excludes: GlobSet,
    globs: Option<Override>,
    code_only: bool,
    pub(crate) regexes: Vec<Regex>,
}

impl Filters {
    /// Compiled block constraints, also used to locate preview evidence.
    pub fn regexes(&self) -> &[Regex] {
        &self.regexes
    }

    pub fn new(
        types: Option<&str>,
        exclude: &[String],
        code_only: bool,
        patterns: &[String],
    ) -> Result<Self> {
        let type_map: &[(&str, &[&str])] = &[
            ("py", &[".py", ".pyi"]),
            ("js", &[".js", ".jsx", ".mjs"]),
            ("ts", &[".ts", ".tsx"]),
            ("rust", &[".rs"]),
            ("rs", &[".rs"]),
            ("go", &[".go"]),
            ("java", &[".java"]),
            ("c", &[".c", ".h"]),
            ("cpp", &[".cpp", ".cc", ".cxx", ".hpp", ".hh"]),
            ("cs", &[".cs"]),
            ("rb", &[".rb"]),
            ("php", &[".php"]),
            ("sh", &[".sh", ".bash", ".zsh"]),
            ("md", &[".md", ".markdown"]),
            ("json", &[".json"]),
            ("yaml", &[".yaml", ".yml"]),
            ("toml", &[".toml"]),
        ];

        let mut exts = HashSet::new();
        for ft in types.into_iter().flat_map(|types| types.split(',')) {
            let ft = ft.trim().to_lowercase();
            if let Some((_, aliases)) = type_map.iter().find(|(name, _)| *name == ft) {
                exts.extend(aliases.iter().map(|ext| ext[1..].to_string()));
            } else {
                exts.insert(ft);
            }
        }

        let mut excludes = GlobSetBuilder::new();
        for pattern in exclude {
            let glob = GlobBuilder::new(pattern)
                .literal_separator(true)
                .build()
                .with_context(|| format!("invalid exclude glob {pattern:?}"))?;
            excludes.add(glob);
        }
        Ok(Self {
            exts,
            excludes: excludes.build()?,
            globs: None,
            code_only,
            regexes: patterns
                .iter()
                .map(|pattern| {
                    Regex::new(pattern).with_context(|| format!("invalid regex {pattern:?}"))
                })
                .collect::<Result<_>>()?,
        })
    }

    pub fn with_globs(mut self, patterns: &[String]) -> Result<Self> {
        if !patterns.is_empty() {
            let mut builder = OverrideBuilder::new("");
            for pattern in patterns {
                builder
                    .add(pattern)
                    .with_context(|| format!("invalid glob {pattern:?}"))?;
            }
            self.globs = Some(builder.build()?);
        }
        Ok(self)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.globs.is_none()
            && self.exts.is_empty()
            && self.excludes.is_empty()
            && !self.code_only
            && self.regexes.is_empty()
    }

    pub(crate) fn matches_file(&self, file: &Path) -> bool {
        let ext = file
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        !(self.code_only
            && matches!(
                ext.as_str(),
                "md" | "mdx" | "markdown" | "txt" | "rst" | "adoc"
            ))
            && (self.exts.is_empty() || self.exts.contains(&ext))
            && self
                .globs
                .as_ref()
                .is_none_or(|globs| !globs.matched(file, false).is_ignore())
            && !self.excludes.is_match(file)
            && !file
                .file_name()
                .is_some_and(|name| self.excludes.is_match(Path::new(name)))
    }
}
