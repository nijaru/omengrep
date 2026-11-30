use std::collections::HashSet;
use std::path::Path;

use serde::Serialize;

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
        #[derive(Serialize)]
        struct Hit<'a> {
            root: &'a Path,
            #[serde(flatten)]
            result: &'a SearchResult,
        }
        if matches!(format, OutputFormat::NoContent) {
            for result in &mut results {
                result.content = None;
            }
        }
        let hits: Vec<_> = results.iter().map(|result| Hit { root, result }).collect();
        println!("{}", serde_json::to_string_pretty(&hits)?);
        return Ok(());
    }

    let cwd = std::env::current_dir().and_then(|p| p.canonicalize()).ok();
    for result in &mut results {
        let abs = root.join(&result.file);
        result.file = relative_to_cwd(&abs, cwd.as_deref())
            .to_string_lossy()
            .into_owned();
    }
    if matches!(format, OutputFormat::FilesOnly) {
        print_files_only(&results);
    } else {
        print_default(
            &results,
            show_score,
            context_lines,
            preview_query,
            highlight_query,
        );
    }
    Ok(())
}

fn print_files_only(results: &[SearchResult]) {
    let mut seen = std::collections::HashSet::new();
    for r in results {
        if seen.insert(&r.file) {
            println!("{}", r.file);
        }
    }
}

/// Keep paths short under the invocation directory; elsewhere an
/// absolute path remains usable even if the two roots differ.
fn relative_to_cwd<'a>(path: &'a Path, cwd: Option<&Path>) -> &'a Path {
    cwd.and_then(|base| path.strip_prefix(base).ok())
        .unwrap_or(path)
}

fn print_default(
    results: &[SearchResult],
    show_score: bool,
    context_lines: usize,
    preview_query: Option<&str>,
    highlight_query: Option<&str>,
) {
    use owo_colors::OwoColorize;

    let preview_terms = preview_query.map_or_else(HashSet::new, |query| {
        crate::tokenize::extract_terms(query)
            .into_iter()
            .filter(|term| term.len() >= 3)
            .collect()
    });
    let highlight_terms = highlight_query.map(query_highlight_terms);

    for r in results {
        let preview = r.content.as_deref().filter(|_| context_lines > 0);
        let start = preview.map_or(0, |content| {
            preview_start(content, context_lines, &preview_terms)
        });
        let line_num = (r.line + start).to_string();

        if show_score {
            println!(
                "{}:{} {} {} (score: {:.3})",
                r.file.cyan(),
                line_num.yellow(),
                r.block_type.dimmed(),
                r.name.bold(),
                r.score
            );
        } else {
            println!(
                "{}:{} {} {}",
                r.file.cyan(),
                line_num.yellow(),
                r.block_type.dimmed(),
                r.name.bold()
            );
        }

        if let Some(content) = preview {
            for line in content.lines().skip(start).take(context_lines) {
                if let Some(terms) = &highlight_terms {
                    println!("  {}", highlight_line(line, terms));
                } else {
                    println!("  {}", line.dimmed());
                }
            }
            println!();
        }
    }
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
