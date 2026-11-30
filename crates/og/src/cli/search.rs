//! og search command: query or file-ref search with filters + output.

use std::io::{self, Write};
use std::path::Path;
use std::time::Instant;

use anyhow::Result;

use og_core::output;
use og_core::search;
use og_core::types::{BlockRef, EXIT_NO_MATCH, FileRef, OutputFormat};

pub struct SearchParams<'a> {
    pub num_results: usize,
    pub format: OutputFormat,
    pub quiet: bool,
    pub file_types: Option<&'a str>,
    pub exclude: &'a [String],
    pub code_only: bool,
    pub no_semantic: bool,
    pub context_lines: usize,
    pub regex: Option<&'a str>,
    pub highlight: bool,
}

impl SearchParams<'_> {
    fn filters(&self) -> Result<search::Filters> {
        search::Filters::new(self.file_types, self.exclude, self.code_only, self.regex)
    }
}

pub fn run(query: &str, path: Option<&Path>, params: &SearchParams<'_>) -> Result<()> {
    let filters = params.filters()?;
    let path = path.unwrap_or(Path::new("."));
    let t0 = Instant::now();
    let (root, results, lexical_matched) = search::run_search(
        query,
        path,
        params.num_results,
        !params.no_semantic,
        params.quiet,
        &filters,
    )?;
    let search_time = t0.elapsed();

    if results.is_empty() {
        return no_match(params.format, params.quiet, "No results found");
    }

    // Distinguish 'ranked matches' from 'semantic-only candidates': when
    // the lexical channels found nothing, these hits are vector-noise-range
    // guesses — say so (stderr; JSON stays machine-clean).
    if !lexical_matched && !params.quiet {
        eprintln!("Note: no keyword matches; showing nearest semantic candidates only");
    }

    let count = results.len();
    output::print_results(
        results,
        params.format,
        false,
        &root,
        params.context_lines,
        Some(query),
        params.highlight.then_some(query),
    )?;

    if !params.quiet && !matches!(params.format, OutputFormat::Json | OutputFormat::FilesOnly) {
        let word = if count == 1 { "result" } else { "results" };
        eprintln!("{count} {word} ({:.2}s)", search_time.as_secs_f64());
    }

    Ok(())
}

fn no_match(format: OutputFormat, quiet: bool, message: &str) -> Result<()> {
    if matches!(format, OutputFormat::Json | OutputFormat::NoContent) {
        writeln!(io::stdout().lock(), "[]")?;
    } else if !quiet {
        eprintln!("{message}");
    }
    std::process::exit(EXIT_NO_MATCH);
}

pub fn run_similar(
    file_ref: &FileRef,
    path: Option<&Path>,
    params: &SearchParams<'_>,
) -> Result<()> {
    let filters = params.filters()?;
    let t0 = Instant::now();
    let (root, results) = search::run_similar(
        file_ref,
        path,
        params.num_results,
        !params.no_semantic,
        params.quiet,
        &filters,
    )?;
    let search_time = t0.elapsed();

    if results.is_empty() {
        return no_match(params.format, params.quiet, "No similar code found");
    }

    let count = results.len();
    let highlight = match &file_ref.block {
        BlockRef::Name(name) if params.highlight => Some(name.as_str()),
        _ => None,
    };
    output::print_results(
        results,
        params.format,
        true,
        &root,
        params.context_lines,
        None,
        highlight,
    )?;

    if !params.quiet && !matches!(params.format, OutputFormat::Json | OutputFormat::FilesOnly) {
        let word = if count == 1 { "result" } else { "results" };
        eprintln!("{count} similar {word} ({:.2}s)", search_time.as_secs_f64());
    }

    Ok(())
}
