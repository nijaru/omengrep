mod focus;

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};

use owo_colors::Style;
use serde::Serialize;

use crate::types::{OutputFormat, SearchResult};

/// JSON consumers can resolve each index-relative `file` against `root`.
fn print_located_json(results: &[(PathBuf, SearchResult)]) -> anyhow::Result<()> {
    #[derive(Serialize)]
    struct Located<'a> {
        root: &'a Path,
        #[serde(flatten)]
        result: &'a SearchResult,
    }
    let hits: Vec<_> = results
        .iter()
        .map(|(root, result)| Located { root, result })
        .collect();
    writeln!(
        io::stdout().lock(),
        "{}",
        serde_json::to_string_pretty(&hits)?
    )?;
    Ok(())
}

fn color_enabled() -> bool {
    std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty())
        && (std::env::var_os("CLICOLOR_FORCE").is_some_and(|v| !v.is_empty() && v != "0")
            || (io::stdout().is_terminal()
                && std::env::var_os("TERM").as_deref() != Some("dumb".as_ref())))
}

fn output_style(enabled: bool) -> impl Fn(Style) -> Style {
    move |style| if enabled { style } else { Style::new() }
}

/// Escape embedded controls in display text without rewriting the bytes
/// returned in JSON or NUL-delimited paths. Source indentation may use tabs.
fn printable(value: &str, preserve_tab: bool) -> Cow<'_, str> {
    let escape = |ch: char| ch.is_control() && !(preserve_tab && ch == '\t');
    if !value.chars().any(escape) {
        return Cow::Borrowed(value);
    }
    let mut safe = String::with_capacity(value.len());
    for ch in value.chars() {
        if escape(ch) {
            safe.extend(ch.escape_default());
        } else {
            safe.push(ch);
        }
    }
    Cow::Owned(safe)
}

/// In previews prefer a short path to a nearby sibling. Machine-readable
/// file lists retain absolute paths outside the working directory.
fn display_paths(previews: bool) -> impl Fn(&Path, &str) -> PathBuf {
    let cwd = std::env::current_dir().and_then(|p| p.canonicalize()).ok();
    move |root, file| {
        let abs = root.join(file);
        if let Some(base) = &cwd {
            if let Ok(relative) = abs.strip_prefix(base) {
                return relative.to_path_buf();
            }
            if previews {
                let mut up = PathBuf::new();
                for ancestor in base.ancestors().skip(1).take(2) {
                    up.push("..");
                    if let Ok(tail) = abs.strip_prefix(ancestor) {
                        let short = up.join(tail);
                        if short.as_os_str().len() < abs.as_os_str().len() {
                            return short;
                        }
                        break;
                    }
                }
            }
        }
        abs
    }
}

pub enum Preview<'a> {
    Query(&'a str),
    Similar(Vec<String>),
}

/// Print search results in the specified format.
pub fn print_results(
    mut results: Vec<(PathBuf, SearchResult)>,
    format: OutputFormat,
    show_score: bool,
    context_lines: usize,
    preview: Preview<'_>,
    highlight_query: Option<&str>,
    regexes: &[regex::Regex],
) -> anyhow::Result<()> {
    if matches!(format, OutputFormat::Json | OutputFormat::NoContent) {
        if matches!(format, OutputFormat::NoContent) {
            for (_, result) in &mut results {
                result.content = None;
            }
        }
        return print_located_json(&results);
    }

    let display_path = display_paths(format == OutputFormat::Default);
    let results: Vec<_> = results
        .into_iter()
        .map(|(root, mut result)| {
            result.file = display_path(&root, &result.file)
                .to_string_lossy()
                .into_owned();
            result
        })
        .collect();
    if let OutputFormat::FilesOnly { nul } = format {
        let mut out = io::stdout().lock();
        let mut seen = HashSet::new();
        let human = out.is_terminal() && !nul;
        let separator = if nul { b"\0" } else { b"\n" };
        for r in &results {
            if seen.insert(&r.file) {
                let file = if human {
                    printable(&r.file, false)
                } else {
                    Cow::Borrowed(r.file.as_str())
                };
                out.write_all(file.as_bytes())?;
                out.write_all(separator)?;
            }
        }
    } else {
        print_default(
            &results,
            show_score,
            context_lines,
            preview,
            highlight_query,
            regexes,
        )?;
    }
    Ok(())
}

fn print_default(
    results: &[SearchResult],
    show_score: bool,
    context_lines: usize,
    preview: Preview<'_>,
    highlight_query: Option<&str>,
    regexes: &[regex::Regex],
) -> io::Result<()> {
    let color = color_enabled();
    let style = output_style(color);
    let mut out = io::stdout().lock();

    let focus = match preview {
        Preview::Query(query) => focus::Focus::new(query),
        Preview::Similar(terms) => focus::Focus::from_terms(terms),
    };
    let highlight_terms = highlight_query.filter(|_| color).map(query_highlight_terms);
    let path_style = style(Style::new().cyan());
    let line_style = style(Style::new().yellow());
    let dim = style(Style::new().dimmed());
    let bold = style(Style::new().bold());

    let mut shown = HashMap::new();
    for (i, r) in results.iter().enumerate() {
        let lines: Vec<_> = r
            .content
            .as_deref()
            .filter(|_| context_lines > 0)
            .into_iter()
            .flat_map(str::lines)
            .collect();
        let name = match r.block_type.as_str() {
            "function" | "method" | "class" => r.name.as_str(),
            _ => "",
        };
        let preferred = focus.preview_start(&lines, context_lines, name);
        let mut start = focus::filtered_start(
            r.content.as_deref().unwrap_or_default(),
            lines.len(),
            context_lines,
            preferred,
            regexes,
        );
        let mut preview = &lines[start..lines.len().min(start.saturating_add(context_lines))];
        // The link points to the first source line actually shown.
        if let Some(first) = preview.iter().position(|line| !line.trim().is_empty()) {
            start += first;
            preview = &preview[first..];
        }
        while preview.last().is_some_and(|line| line.trim().is_empty()) {
            preview = &preview[..preview.len() - 1];
        }
        // Nested blocks can focus on the same source. Keep the higher-ranked
        // preview, but don't collapse distinct siblings starting on one line.
        if !preview.is_empty() {
            let key = (&r.file, r.line + start, preview.to_vec());
            if *shown.entry(key).or_insert(r.line) != r.line {
                continue;
            }
        }
        if i > 0 && context_lines > 0 {
            writeln!(out)?;
        }
        write!(
            out,
            "{}:{}",
            path_style.style(printable(&r.file, false)),
            line_style.style(r.line + start),
        )?;
        if !matches!(r.block_type.as_str(), "text" | "file") {
            let name = if r.name.is_empty() {
                "anonymous"
            } else {
                &r.name
            };
            write!(
                out,
                "  {}  {}",
                bold.style(printable(name, false)),
                dim.style(printable(&r.block_type, false))
            )?;
        }
        if show_score {
            write!(out, " (score: {:.3})", r.score)?;
        }
        writeln!(out)?;
        let indent = common_indent(preview);
        for line in preview {
            let line = line.strip_prefix(indent).unwrap_or(line).trim_end();
            if line.is_empty() {
                writeln!(out)?;
                continue;
            }
            let line = printable(line, true);
            if let Some(terms) = &highlight_terms {
                writeln!(out, "  {}", highlight_line(&line, terms))?;
            } else {
                writeln!(out, "  {line}")?;
            }
        }
    }
    Ok(())
}

/// Remove only indentation shared by every nonblank line. Tabs and
/// spaces are not interchangeable; preserve relative nesting.
fn common_indent<'a>(lines: &[&'a str]) -> &'a str {
    let Some(first) = lines.first() else {
        return "";
    };
    let mut prefix = &first[..first.len() - first.trim_start_matches([' ', '\t']).len()];
    for line in &lines[1..] {
        if prefix.is_empty() {
            break;
        }
        if !line.trim().is_empty() {
            let n = prefix
                .bytes()
                .zip(line.bytes())
                .take_while(|(a, b)| a == b)
                .count();
            prefix = &prefix[..n];
        }
    }
    prefix
}

fn query_highlight_terms(query: &str) -> HashSet<String> {
    crate::tokenize::query_terms(query)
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
