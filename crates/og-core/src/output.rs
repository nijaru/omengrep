use std::collections::HashSet;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};

use owo_colors::Style;
use serde::Serialize;

/// JSON consumers can resolve each index-relative `file` against `root`.
pub fn print_located_json<T: Serialize>(root: &Path, results: &[T]) -> anyhow::Result<()> {
    #[derive(Serialize)]
    struct Located<'a, T> {
        root: &'a Path,
        #[serde(flatten)]
        result: &'a T,
    }
    let hits: Vec<_> = results
        .iter()
        .map(|result| Located { root, result })
        .collect();
    writeln!(
        io::stdout().lock(),
        "{}",
        serde_json::to_string_pretty(&hits)?
    )?;
    Ok(())
}

pub(crate) fn color_enabled() -> bool {
    std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty())
        && (std::env::var_os("CLICOLOR_FORCE").is_some_and(|v| !v.is_empty() && v != "0")
            || (io::stdout().is_terminal()
                && std::env::var_os("TERM").as_deref() != Some("dumb".as_ref())))
}

pub(crate) fn output_style(enabled: bool) -> impl Fn(Style) -> Style {
    move |style| if enabled { style } else { Style::new() }
}

/// Prefer short paths under the calling directory; otherwise print an
/// absolute path rather than a path relative to an implicit index root.
pub(crate) fn display_paths(root: &Path) -> impl Fn(&str) -> PathBuf + '_ {
    let cwd = std::env::current_dir().and_then(|p| p.canonicalize()).ok();
    move |file| {
        let abs = root.join(file);
        if let Some(relative) = cwd.as_deref().and_then(|base| abs.strip_prefix(base).ok()) {
            relative.to_path_buf()
        } else {
            abs
        }
    }
}

use crate::types::{OutputFormat, SearchResult};

/// Print search results in the specified format.
pub fn print_results(
    mut results: Vec<SearchResult>,
    format: OutputFormat,
    show_score: bool,
    root: &Path,
    context_lines: usize,
    preview_query: Option<&str>,
    highlight_query: Option<&str>,
) -> anyhow::Result<()> {
    if matches!(format, OutputFormat::Json | OutputFormat::NoContent) {
        if matches!(format, OutputFormat::NoContent) {
            for result in &mut results {
                result.content = None;
            }
        }
        return print_located_json(root, &results);
    }

    let display_path = display_paths(root);
    for result in &mut results {
        result.file = display_path(&result.file).to_string_lossy().into_owned();
    }
    if matches!(format, OutputFormat::FilesOnly) {
        let mut out = io::stdout().lock();
        let mut seen = HashSet::new();
        for r in &results {
            if seen.insert(&r.file) {
                writeln!(out, "{}", r.file)?;
            }
        }
    } else {
        print_default(
            &results,
            show_score,
            context_lines,
            preview_query,
            highlight_query,
        )?;
    }
    Ok(())
}

fn print_default(
    results: &[SearchResult],
    show_score: bool,
    context_lines: usize,
    preview_query: Option<&str>,
    highlight_query: Option<&str>,
) -> io::Result<()> {
    let color = color_enabled();
    let style = output_style(color);
    let mut out = io::stdout().lock();

    let preview_terms = preview_query.map_or_else(HashSet::new, |query| {
        crate::tokenize::extract_terms(query)
            .into_iter()
            .filter(|term| term.len() >= 3)
            .collect()
    });
    let highlight_terms = highlight_query.filter(|_| color).map(query_highlight_terms);
    let path_style = style(Style::new().cyan());
    let line_style = style(Style::new().yellow());
    let dim = style(Style::new().dimmed());
    let bold = style(Style::new().bold());

    for r in results {
        let preview = r.content.as_deref().filter(|_| context_lines > 0);
        let start = preview.map_or(0, |content| {
            preview_start(content, context_lines, &preview_terms)
        });
        write!(
            out,
            "{}:{} {} {}",
            path_style.style(&r.file),
            line_style.style(r.line + start),
            dim.style(&r.block_type),
            bold.style(&r.name)
        )?;
        if show_score {
            write!(out, " (score: {:.3})", r.score)?;
        }
        writeln!(out)?;
        if let Some(content) = preview {
            for line in content.lines().skip(start).take(context_lines) {
                if let Some(terms) = &highlight_terms {
                    writeln!(out, "  {}", highlight_line(line, terms))?;
                } else {
                    writeln!(out, "  {}", dim.style(line))?;
                }
            }
            writeln!(out)?;
        }
    }
    Ok(())
}

/// Center on the line with the most distinct query terms, preferring an
/// earlier line on ties. No direct match means a preview from the block start.
fn preview_start(content: &str, limit: usize, terms: &HashSet<String>) -> usize {
    if terms.is_empty() {
        return 0;
    }
    let line_count = content.lines().count();
    if line_count <= limit {
        return 0;
    }
    let mut best_line = 0;
    let mut best_matches = 0;
    for (index, line) in content.lines().enumerate() {
        let matches = crate::tokenize::extract_terms(line)
            .iter()
            .filter(|term| terms.contains(*term))
            .count();
        if matches > best_matches {
            best_line = index;
            best_matches = matches;
            if matches == terms.len() {
                break;
            }
        }
    }
    if best_line < limit {
        return 0;
    }
    best_line.saturating_sub(limit / 2).min(line_count - limit)
}

fn query_highlight_terms(query: &str) -> HashSet<String> {
    let split = crate::tokenize::split_identifiers(query);
    let expanded = crate::synonyms::expand_query(&split);
    crate::tokenize::extract_terms(&expanded)
        .into_iter()
        .filter(|term| term.len() >= 3)
        .collect()
}

fn highlight_line(line: &str, terms: &HashSet<String>) -> String {
    let mut output = String::new();
    let mut token_start = None;
    let mut segment_start = 0;

    for (idx, ch) in line.char_indices() {
        if ch == '_' || ch.is_ascii_alphanumeric() {
            token_start.get_or_insert(idx);
            continue;
        }

        if let Some(start) = token_start.take() {
            push_dimmed(&mut output, &line[segment_start..start]);
            push_highlighted_token(&mut output, &line[start..idx], terms);
            segment_start = idx;
        }
    }

    if let Some(start) = token_start {
        push_dimmed(&mut output, &line[segment_start..start]);
        push_highlighted_token(&mut output, &line[start..], terms);
    } else {
        push_dimmed(&mut output, &line[segment_start..]);
    }

    output
}

fn push_dimmed(output: &mut String, text: &str) {
    use owo_colors::OwoColorize;

    if !text.is_empty() {
        output.push_str(&text.dimmed().to_string());
    }
}

fn push_highlighted_token(output: &mut String, token: &str, terms: &HashSet<String>) {
    use owo_colors::OwoColorize;

    let token_terms = crate::tokenize::extract_terms(token);
    if token_terms.iter().any(|term| terms.contains(term)) {
        output.push_str(&token.yellow().bold().to_string());
    } else {
        output.push_str(&token.dimmed().to_string());
    }
}
