//! og context command: ranked files and symbols for compact code context.

use std::path::Path;

use anyhow::Result;

use omengrep::types::EXIT_NO_MATCH;
use omengrep::{context, output};

pub struct ContextParams<'a> {
    pub path: &'a Path,
    pub num_files: usize,
    pub symbols_per_file: usize,
    pub json: bool,
    pub skeleton: bool,
    pub max_tokens: usize,
    pub quiet: bool,
}

pub fn run(params: &ContextParams<'_>) -> Result<()> {
    let (root, ranked) = context::run_context(
        params.path,
        params.num_files,
        params.symbols_per_file,
        params.skeleton,
        params.max_tokens,
        params.quiet,
    )?;

    if params.json {
        output::print_located_json(&root, &ranked)?;
    } else if ranked.is_empty() {
        if !params.quiet {
            if params.num_files == 0 || params.symbols_per_file == 0 {
                eprintln!("Nothing to show: -n/--symbols is 0 (no files or symbols requested)");
            } else {
                eprintln!("No indexed symbols under {}", params.path.display());
            }
        }
    } else {
        context::print_context(&root, &ranked)?;
    }
    if ranked.is_empty() {
        std::process::exit(EXIT_NO_MATCH);
    }
    Ok(())
}
