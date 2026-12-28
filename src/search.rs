//! Query surface: hybrid text search and explicit block similarity.
use std::collections::{HashMap, HashSet, VecDeque};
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
    let mut targets = search_targets(paths, walk)?;
    if limit == 0 || query.trim().is_empty() {
        return Ok((Vec::new(), false));
    }
    let models = semantic.then(QueryModels::default);
    let mut results = Vec::new();
    let mut lexical = false;
    while let Some(target) = targets.pop_front() {
        let (root, hits, matched) = match target {
            Target::Index { root, paths } => {
                let Some(index) = index::open_for_search(&root, quiet, models.as_ref())? else {
                    // A concurrent clean removed the generation. Fall back to
                    // the requested paths, never auto-build their ancestor.
                    for path in paths.into_iter().rev() {
                        targets.push_front(Target::Path(path));
                    }
                    continue;
                };
                let scopes = paths
                    .iter()
                    .map(|p| Scope::within(&root, p))
                    .collect::<Result<Vec<_>>>()?;
                let (hits, matched) =
                    retrieve::search_with_signal(&index, query, limit, semantic, filters, &scopes)?;
                (root, hits, matched)
            }
            Target::Path(path) if path == Path::new("-") => {
                index::oneshot::search(None, query, limit, models.as_ref(), filters)?
            }
            Target::Path(path) if path.is_file() => {
                index::oneshot::search(Some(&path), query, limit, models.as_ref(), filters)?
            }
            Target::Path(path) if walk.hidden || walk.no_ignore => {
                index::oneshot::directory(&path, query, limit, models.as_ref(), filters, walk)?
            }
            Target::Path(path) => {
                anyhow::ensure!(
                    auto_build_enabled(),
                    "No index found. Automatic indexing is disabled; run 'og build <directory>'."
                );
                let Some(index) = index::open_on_demand(&path, quiet, models.as_ref())? else {
                    continue;
                };
                // The newly built root already includes later unindexed
                // descendants. Keep separate nested indexes independent.
                targets.retain(|target| !matches!(target, Target::Path(p) if p.starts_with(&path)));
                let (hits, matched) = retrieve::search_with_signal(
                    &index,
                    query,
                    limit,
                    semantic,
                    filters,
                    &[Scope::All],
                )?;
                (path, hits, matched)
            }
        };
        lexical |= matched;
        merge_hits(&mut results, root, hits, limit);
    }
    Ok((results, lexical))
}

enum Target {
    Index { root: PathBuf, paths: Vec<PathBuf> },
    Path(PathBuf),
}

// Fusion uses positions within each channel. Rank sibling paths together:
// the best result in a tiny subtree is not necessarily best in the union.
fn search_targets(paths: Vec<PathBuf>, walk: WalkOptions) -> Result<VecDeque<Target>> {
    let mut seen = HashSet::new();
    let mut groups = HashMap::new();
    let mut targets = VecDeque::new();
    for path in paths {
        let stdin = path == Path::new("-");
        let path = if stdin {
            path
        } else {
            path.canonicalize()
                .with_context(|| format!("opening search path {}", path.display()))?
        };
        if !seen.insert(path.clone()) {
            continue;
        }
        if !stdin
            && !walk.hidden
            && !walk.no_ignore
            && let Some(root) = index::find_index_root(&path)?
        {
            let pos = *groups.entry(root.to_owned()).or_insert_with(|| {
                targets.push_back(Target::Index {
                    root: root.to_owned(),
                    paths: Vec::new(),
                });
                targets.len() - 1
            });
            if let Target::Index { paths, .. } = &mut targets[pos] {
                paths.push(path);
            }
        } else {
            targets.push_back(Target::Path(path));
        }
    }
    Ok(targets)
}

fn merge_hits(results: &mut Vec<LocatedHit>, root: PathBuf, hits: Vec<SearchResult>, limit: usize) {
    // Independent indexes can overlap. Preserve sibling blocks from the
    // same search and keep argument order for ties across indexes.
    if results.is_empty() {
        results.extend(hits.into_iter().map(|hit| (root.clone(), hit)));
        return;
    }
    let files: HashSet<_> = results
        .iter()
        .map(|(root, hit)| root.join(&hit.file))
        .collect();
    results.extend(
        hits.into_iter()
            .filter(|hit| !files.contains(&root.join(&hit.file)))
            .map(|hit| (root.clone(), hit)),
    );
    results.sort_by(|a, b| b.1.score.total_cmp(&a.1.score));
    results.truncate(limit);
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
