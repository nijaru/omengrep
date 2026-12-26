//! Query surface: hybrid text search and explicit block similarity.
use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use regex::Regex;

use crate::index;
use crate::retrieve;
use crate::scope::Scope;
use crate::types::{FileRef, SearchResult};

/// Search a query against the nearest index, applying scope and filters
/// before ranking and limiting results.
pub fn run_search(
    query: &str,
    path: &Path,
    num_results: usize,
    with_semantic: bool,
    quiet: bool,
    filters: &Filters,
) -> Result<(PathBuf, Vec<SearchResult>, bool)> {
    let start = path
        .canonicalize()
        .with_context(|| format!("opening search path {}", path.display()))?;
    if num_results == 0 || query.trim().is_empty() {
        return Ok((start, Vec::new(), false));
    }
    let Some((root, idx)) = open_scope(&start, quiet, with_semantic)? else {
        return Ok((start, Vec::new(), false));
    };
    let scope = Scope::within(&root, &start)?;
    let (hits, lexical) =
        retrieve::search_with_signal(&idx, query, num_results, with_semantic, filters, &scope)?;
    Ok((root, hits, lexical))
}

fn open_scope(
    start: &Path,
    quiet: bool,
    with_semantic: bool,
) -> Result<Option<(PathBuf, index::Index)>> {
    let (index_root, idx) = if let Some(root) = index::find_index_root(start)? {
        (root, index::open_for_search(root, quiet, with_semantic)?)
    } else if auto_build_enabled() {
        let Some(idx) = index::open_on_demand(start, quiet, with_semantic)? else {
            return Ok(None);
        };
        (start, idx)
    } else {
        anyhow::bail!(
            "No index found. Automatic indexing is disabled; run 'og build <directory>'."
        );
    };
    Ok(Some((index_root.to_owned(), idx)))
}

/// Share a refreshed snapshot across query variants. Interleave by rank:
/// neither raw retrieval scores nor IDF are comparable across collections.
pub fn explore(
    queries: &[String],
    paths: &[PathBuf],
    limit: usize,
    budget: usize,
    semantic: bool,
) -> Result<Vec<(PathBuf, SearchResult)>> {
    use std::collections::HashMap;
    anyhow::ensure!(
        budget > 0 && limit > 0,
        "budget and result limit must be positive"
    );
    let mut origins = HashMap::new();
    let mut ranked = Vec::new();
    // Two variants can retrieve the same long definition for different
    // reasons. Localize independently; deduplicate only actual overlap.
    let focuses: Vec<_> = queries
        .iter()
        .map(|q| crate::evidence::Focus::new(q))
        .collect();
    let filters = Filters::default();
    let default = [PathBuf::from(".")];
    for path in if paths.is_empty() {
        &default[..]
    } else {
        paths
    } {
        let start = path
            .canonicalize()
            .with_context(|| format!("opening search path {}", path.display()))?;
        let Some((root, idx)) = open_scope(&start, true, semantic)? else {
            continue;
        };
        let scope = Scope::within(&root, &start)?;
        for (query, focus) in queries.iter().zip(&focuses) {
            let (mut hits, lexical) = retrieve::search_with_signal(
                &idx,
                query,
                limit.max(8),
                semantic,
                &filters,
                &scope,
            )?;
            let caller = if lexical {
                retrieve::expand(&idx, query, focus, &mut hits, &filters, &scope)?
            } else {
                None
            };
            for (rank, mut hit) in hits.into_iter().enumerate() {
                let abs = root
                    .join(&hit.file)
                    .into_os_string()
                    .into_string()
                    .map_err(|_| anyhow::anyhow!("non-UTF8 path"))?;
                let relative = std::mem::replace(&mut hit.file, abs.clone());
                origins
                    .entry(abs)
                    .or_insert_with(|| (root.clone(), relative));
                let anchor = match caller {
                    Some((position, sites)) if rank == position => {
                        crate::evidence::Anchor::Call(sites)
                    }
                    _ => crate::evidence::Anchor::Query(focus),
                };
                ranked.push((rank, hit, anchor));
            }
        }
    }
    ranked.sort_by_key(|(rank, hit, _)| (hit.tier, *rank));
    let hits: Vec<_> = ranked.iter().map(|(_, hit, focus)| (hit, *focus)).collect();
    Ok(crate::evidence::select_limited(&hits, budget, limit)
        .into_iter()
        .map(|mut hit| {
            let (root, file) = &origins[&hit.file];
            hit.file = file.clone();
            (root.clone(), hit)
        })
        .collect())
}

pub fn references(name: &str, path: &Path) -> Result<(PathBuf, Vec<crate::relations::Relation>)> {
    let start = path.canonicalize()?;
    let root = index::find_index_root(&start)?.context("No index found; run og build first")?;
    let idx = index::open_for_search(root, true, false)?;
    let mut refs = idx.lookup_refs(name, None)?;
    refs.retain(|r| root.join(&r.file).starts_with(&start));
    Ok((root.to_owned(), refs))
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
) -> Result<(PathBuf, Vec<SearchResult>)> {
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
    let idx = index::open_for_search(index_root, quiet, with_semantic)?;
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
    code_only: bool,
    pub(crate) regex: Option<Regex>,
}

impl Filters {
    pub fn new(
        types: Option<&str>,
        exclude: &[String],
        code_only: bool,
        regex: Option<&str>,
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
            code_only,
            regex: regex.map(Regex::new).transpose().context("invalid regex")?,
        })
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.exts.is_empty() && self.excludes.is_empty() && !self.code_only && self.regex.is_none()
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
            && !self.excludes.is_match(file)
            && !file
                .file_name()
                .is_some_and(|name| self.excludes.is_match(Path::new(name)))
    }
}
