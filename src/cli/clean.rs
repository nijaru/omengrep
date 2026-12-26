//! og clean command: remove the nearest index's generated data.

use std::path::Path;

use anyhow::{Context, Result};

use omengrep::index;

pub fn run(path: &Path, quiet: bool) -> Result<()> {
    let start = path
        .canonicalize()
        .with_context(|| format!("opening clean path {}", path.display()))?;
    anyhow::ensure!(
        start.is_dir(),
        "index root must be a directory: {}",
        start.display()
    );
    match index::clean_nearest(&start)? {
        Some(dir) if !quiet => println!("Removed index data from {}", dir.display()),
        None if !quiet => println!("No index found (looked up from {})", start.display()),
        _ => {}
    }
    Ok(())
}
