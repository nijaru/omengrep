//! Outlines preserve source order. Context ranks symbols by definition
//! type and cross-file mentions, then packs them into an approximate
//! token budget. The first symbol may exceed the budget to avoid an
//! empty summary of a non-empty scope.

mod outline;
mod rank;

use std::io::{self, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use owo_colors::Style;
use rusqlite::Connection;

use crate::index;
use crate::output::{color_enabled, display_paths, output_style, printable};
use crate::scope::Scope;

use self::outline::build_outline;
pub use self::outline::{OutlineFile, print_default as print_outline};
pub use self::rank::RankedFile;
use self::rank::{IndexedBlock, rank_context};

/// Approximate tokens for packing: ~4 chars/token (char-based, CJK-safe).
fn estimate_tokens(text: &str) -> usize {
    text.chars().count().div_ceil(4)
}

#[derive(Clone, Copy)]
struct TokenBudget {
    remaining: usize,
}

impl TokenBudget {
    fn new(remaining: usize) -> Self {
        Self { remaining }
    }

    /// Charge tokens if the item fits, or exhaust the budget if it is required.
    fn take(&mut self, cost: usize, required: bool) -> bool {
        if !required && cost > self.remaining {
            return false;
        }
        self.remaining = self.remaining.saturating_sub(cost);
        true
    }
}

fn in_scope<T>(
    path: &Path,
    quiet: bool,
    query: impl FnOnce(&Connection, &Scope<'_>) -> Result<T>,
) -> Result<(PathBuf, T)> {
    let start = path
        .canonicalize()
        .with_context(|| format!("opening outline/context path {}", path.display()))?;
    let root = index::find_index_root(&start)?
        .context("No index found. Search a directory first or run 'og build <directory>'.")?;
    let scope = Scope::within(root, &start)?;
    let snapshot = index::open_fresh(root, quiet)?;
    Ok((root.to_path_buf(), query(snapshot.catalog(), &scope)?))
}

/// Indexed file paths in scope, sorted (includes files with zero blocks).
fn files_in_scope(conn: &Connection, scope: &Scope<'_>) -> Result<Vec<String>> {
    let (sql, args) = scope.select("path", "files", "path", "");
    let mut stmt = conn.prepare(&format!("{sql} ORDER BY path"))?;
    let refs = stmt
        .query_map(rusqlite::params_from_iter(args), |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(refs)
}

/// Catalog blocks in scope, ordered by file then start line.
/// `include_docs` keeps prose blocks (outline); context ranking skips them.
fn load_blocks(
    conn: &Connection,
    scope: &Scope<'_>,
    include_docs: bool,
) -> Result<Vec<IndexedBlock>> {
    let doc_filter = if include_docs {
        ""
    } else {
        " AND block_type NOT IN ('text', 'section')"
    };
    let (sql, args) = scope.select(
        "file, name, block_type, start_line, end_line, content, skeleton",
        "blocks",
        "file",
        doc_filter,
    );
    let mut stmt = conn.prepare(&format!("{sql} ORDER BY file, start_line"))?;
    let map_row = |row: &rusqlite::Row<'_>| {
        Ok(IndexedBlock {
            file: row.get(0)?,
            name: row.get(1)?,
            block_type: row.get(2)?,
            start_line: row.get::<_, i64>(3)? as usize,
            end_line: row.get::<_, i64>(4)? as usize,
            content: row.get(5)?,
            skeleton: row.get(6)?,
        })
    };
    let rows = stmt
        .query_map(rusqlite::params_from_iter(args), map_row)?
        .collect::<rusqlite::Result<_>>()?;
    Ok(rows)
}

/// Index root and block structure of indexed files in scope.
pub fn run_outline(
    path: &Path,
    include_skeleton: bool,
    max_tokens: usize,
    quiet: bool,
) -> Result<(PathBuf, Vec<OutlineFile>)> {
    if path.is_file() && crate::index::find_index_root(&path.canonicalize()?)?.is_none() {
        let abs = path.canonicalize()?;
        let root = abs.parent().unwrap().to_owned();
        let file = abs.file_name().unwrap().to_string_lossy().into_owned();
        let source = std::fs::read_to_string(&abs)?;
        let blocks = crate::extract::Extractor::new().extract(&file, &source)?;
        let rows: Vec<_> = blocks
            .into_iter()
            .map(|b| rank::IndexedBlock {
                file: b.file,
                name: b.name,
                block_type: b.block_type,
                start_line: b.start_line,
                end_line: b.end_line,
                content: b.content,
                skeleton: b.skeleton,
            })
            .collect();
        return Ok((
            root,
            build_outline(&[file], &rows, include_skeleton, max_tokens),
        ));
    }
    in_scope(path, quiet, |conn, scope| {
        let files = files_in_scope(conn, scope)?;
        let rows = load_blocks(conn, scope, true)?;
        Ok(build_outline(&files, &rows, include_skeleton, max_tokens))
    })
}

/// Ranked files + symbols for compact code context.
pub fn run_context(
    path: &Path,
    num_files: usize,
    symbols_per_file: usize,
    include_skeleton: bool,
    max_tokens: usize,
    quiet: bool,
) -> Result<(PathBuf, Vec<RankedFile>)> {
    in_scope(path, quiet, |conn, scope| {
        let blocks = load_blocks(conn, scope, false)?;
        let ranked = rank_context(&blocks, num_files, symbols_per_file, include_skeleton);
        Ok(pack_context(ranked, include_skeleton, max_tokens))
    })
}

/// Token-budget packing over ranked files: rank order, include-if-fits,
/// skip-if-not, first file's first symbol always kept. Files left with no
/// symbols are dropped.
fn pack_context(
    ranked: Vec<RankedFile>,
    include_skeleton: bool,
    max_tokens: usize,
) -> Vec<RankedFile> {
    let mut budget = TokenBudget::new(max_tokens);
    let mut out: Vec<RankedFile> = Vec::with_capacity(ranked.len());
    for mut file in ranked {
        // Don't commit the header's cost unless a symbol is emitted.
        let first_file = out.is_empty();
        let mut file_budget = budget;
        let header_cost = estimate_tokens(&file.file) + 2;
        if !file_budget.take(header_cost, first_file) {
            continue;
        }
        let mut kept: Vec<rank::RankedSymbol> = Vec::with_capacity(file.symbols.len());
        for symbol in file.symbols.drain(..) {
            let mut cost = estimate_tokens(&symbol.name) + estimate_tokens(&symbol.block_type) + 2;
            if include_skeleton {
                cost += symbol.skeleton.as_deref().map(estimate_tokens).unwrap_or(0);
            }
            if !file_budget.take(cost, first_file && kept.is_empty()) {
                continue;
            }
            kept.push(symbol);
        }
        if kept.is_empty() {
            continue;
        }
        budget = file_budget;
        file.symbols = kept;
        out.push(file);
    }
    out
}

pub fn print_context(root: &Path, files: &[RankedFile]) -> io::Result<()> {
    let path = display_paths(root);
    let style = output_style(color_enabled());
    let bold = style(Style::new().bold());
    let dim = style(Style::new().dimmed());
    let mut out = io::stdout().lock();
    for file in files {
        writeln!(
            out,
            "{} {}",
            bold.style(printable(&path(&file.file).to_string_lossy(), false)),
            dim.style(format_args!(
                "score:{:.1} refs:{} files:{}",
                file.score, file.inbound_refs, file.inbound_files
            ))
        )?;
        for symbol in &file.symbols {
            writeln!(
                out,
                "  {:>5}  {:<12}  {} {}",
                symbol.line,
                dim.style(printable(&symbol.block_type, false)),
                printable(&symbol.name, false),
                dim.style(format_args!("score:{:.1}", symbol.score))
            )?;
            if let Some(skeleton) = &symbol.skeleton {
                for line in skeleton.lines().filter(|line| !line.trim().is_empty()) {
                    writeln!(out, "         {}", dim.style(printable(line, true)))?;
                }
            }
        }
        writeln!(out)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::context::pack_context;
    use crate::context::rank::{RankedFile, RankedSymbol};

    #[test]
    fn budget_does_not_charge_for_omitted_files() {
        let entry = |file: &str, name: &str| RankedFile {
            file: file.into(),
            score: 0.0,
            definition_score: 0.0,
            inbound_refs: 0,
            inbound_files: 0,
            symbols: vec![RankedSymbol {
                name: name.into(),
                block_type: "fn".into(),
                line: 1,
                end_line: 1,
                score: 0.0,
                inbound_refs: 0,
                inbound_files: 0,
                skeleton: None,
            }],
        };
        let ranked = || {
            vec![
                entry("a.rs", "start"),
                entry("skippable.rs", "expensive_symbol"),
                entry("c.rs", "x"),
            ]
        };
        let packed = pack_context(ranked(), false, 15);
        let files: Vec<_> = packed.iter().map(|file| file.file.as_str()).collect();
        assert_eq!(files, ["a.rs", "c.rs"]);
        assert_eq!(pack_context(ranked(), false, usize::MAX).len(), 3);
    }
}
