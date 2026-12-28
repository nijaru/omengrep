//! og search command: query or file-ref search with filters + output.

use std::io::{self, Write};
use std::path::{Path, PathBuf};

use anyhow::Result;

use omengrep::output;
use omengrep::search;
use omengrep::types::{BlockRef, EXIT_NO_MATCH, FileRef, OutputFormat};

pub struct SearchParams<'a> {
    pub num_results: usize,
    pub format: OutputFormat,
    pub quiet: bool,
    pub file_types: Option<&'a str>,
    pub exclude: &'a [String],
    pub globs: &'a [String],
    pub code_only: bool,
    pub no_semantic: bool,
    pub context_lines: usize,
    pub regex: &'a [String],
    pub highlight: bool,
}

impl SearchParams<'_> {
    fn filters(&self) -> Result<search::Filters> {
        search::Filters::new(self.file_types, self.exclude, self.code_only, self.regex)?
            .with_globs(self.globs)
    }
}

pub fn run(
    query: &str,
    paths: Vec<PathBuf>,
    walk: search::WalkOptions,
    params: &SearchParams<'_>,
) -> Result<()> {
    let filters = params.filters()?;
    let (results, lexical_matched) = search::search_paths(
        query,
        paths,
        params.num_results,
        !params.no_semantic,
        params.quiet,
        &filters,
        walk,
    )?;

    if results.is_empty() {
        return no_match(params.format, params.quiet, "No results found");
    }

    // Nearest neighbors need not contain the literal query. Keep the note off stdout.
    if !lexical_matched && !params.quiet {
        eprintln!("Semantic matches only (no keyword matches)");
    }

    output::print_results(
        results,
        params.format,
        false,
        params.context_lines,
        output::Preview::Query(query),
        params.highlight.then_some(query),
        filters.regexes(),
    )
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
    let (root, results) = search::run_similar(
        file_ref,
        path,
        params.num_results,
        !params.no_semantic,
        params.quiet,
        &filters,
    )?;

    if results.hits.is_empty() {
        return no_match(params.format, params.quiet, "No similar code found");
    }

    let highlight = match &file_ref.block {
        BlockRef::Name(name) if params.highlight => Some(name.as_str()),
        _ => None,
    };
    output::print_results(
        results
            .hits
            .into_iter()
            .map(|hit| (root.clone(), hit))
            .collect(),
        params.format,
        true,
        params.context_lines,
        output::Preview::Similar(results.terms),
        highlight,
        filters.regexes(),
    )
}
