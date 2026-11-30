//! og outline command: block structure of indexed files.

use std::path::Path;

use anyhow::Result;

use omengrep::types::EXIT_NO_MATCH;
use omengrep::{context, output};

pub struct OutlineParams<'a> {
    pub path: &'a Path,
    pub json: bool,
    pub skeleton: bool,
    pub max_tokens: usize,
    pub quiet: bool,
}

pub fn run(params: &OutlineParams<'_>) -> Result<()> {
    let (root, files) = context::run_outline(
        params.path,
        params.skeleton,
        params.max_tokens,
        params.quiet,
    )?;

    if params.json {
        output::print_located_json(&root, &files)?;
    } else if files.is_empty() && !params.quiet {
        eprintln!("No indexed files under {}", params.path.display());
    } else {
        context::print_outline(&root, &files)?;
    }
    if files.is_empty() {
        std::process::exit(EXIT_NO_MATCH);
    }
    Ok(())
}
