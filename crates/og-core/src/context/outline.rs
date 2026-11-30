//! Catalog blocks grouped by file and rendered in source order.

use std::io::{self, Write};
use std::path::Path;

use owo_colors::Style;
use serde::Serialize;

use crate::context::rank::IndexedBlock;
use crate::output::{color_enabled, display_paths, output_style, printable};

/// One block in an outline listing (1-based lines, matching v0.0.3 output).
#[derive(Clone, Serialize)]
pub struct OutlineEntry {
    pub name: String,
    #[serde(rename = "type")]
    pub block_type: String,
    pub line: usize,
    pub end_line: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skeleton: Option<String>,
}

/// One file's outline: path + blocks in source order.
#[derive(Serialize)]
pub struct OutlineFile {
    pub file: String,
    pub blocks: Vec<OutlineEntry>,
}

/// Assemble outlines for `files` (sorted paths) from catalog `rows`
/// (ordered by file, start_line). `include_skeleton` attaches signature
/// snippets; `max_tokens` caps packed output (see `super::pack` policy).
pub fn build_outline(
    files: &[String],
    rows: &[IndexedBlock],
    include_skeleton: bool,
    max_tokens: usize,
) -> Vec<OutlineFile> {
    let mut by_file: std::collections::HashMap<&str, Vec<&IndexedBlock>> = Default::default();
    for row in rows {
        by_file.entry(row.file.as_str()).or_default().push(row);
    }

    let mut out: Vec<OutlineFile> = Vec::with_capacity(files.len());
    let mut budget = super::TokenBudget::new(max_tokens);
    for file in files {
        let first_file = out.is_empty();
        if !budget.take(super::estimate_tokens(file) + 1, first_file) {
            continue;
        }
        let mut entries: Vec<OutlineEntry> = Vec::new();
        if let Some(blocks) = by_file.get(file.as_str()) {
            for row in blocks {
                let skeleton = include_skeleton.then(|| row.skeleton.clone());
                let cost = super::estimate_tokens(&row.name)
                    + super::estimate_tokens(&row.block_type)
                    + 2
                    + skeleton.as_deref().map(super::estimate_tokens).unwrap_or(0);
                if !budget.take(cost, first_file && entries.is_empty()) {
                    continue;
                }
                entries.push(OutlineEntry {
                    name: row.name.clone(),
                    block_type: row.block_type.clone(),
                    line: row.start_line + 1,
                    end_line: row.end_line + 1,
                    skeleton,
                });
            }
        }
        out.push(OutlineFile {
            file: file.clone(),
            blocks: entries,
        });
    }
    out
}

pub fn print_default(root: &Path, files: &[OutlineFile]) -> io::Result<()> {
    let path = display_paths(root);
    let style = output_style(color_enabled());
    let bold = style(Style::new().bold());
    let dim = style(Style::new().dimmed());
    let mut out = io::stdout().lock();
    for file in files {
        writeln!(
            out,
            "{}",
            bold.style(printable(&path(&file.file).to_string_lossy(), false))
        )?;
        for entry in &file.blocks {
            writeln!(
                out,
                "  {:>5}  {:<12}  {}",
                entry.line,
                dim.style(printable(&entry.block_type, false)),
                printable(&entry.name, false)
            )?;
            if let Some(skeleton) = &entry.skeleton {
                for line in skeleton.lines() {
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
    use crate::context::outline::build_outline;
    use crate::context::rank::IndexedBlock;

    #[test]
    fn budget_includes_the_file_header() {
        let files = ["a.rs".into(), "an_excessive_path.rs".into()];
        let rows = files.each_ref().map(|file: &String| IndexedBlock {
            file: file.clone(),
            name: "foo".into(),
            block_type: "function".into(),
            start_line: 0,
            end_line: 0,
            content: String::new(),
            skeleton: String::new(),
        });
        let outline = build_outline(&files, &rows, false, 12);
        assert_eq!(outline.len(), 1);
        assert_eq!(outline[0].file, "a.rs");
        assert_eq!(outline[0].blocks.len(), 1);
    }
}
