//! og clean command: remove the nearest index's generated data.

use std::path::Path;

use anyhow::Result;

use omengrep::index;

pub fn run(path: &Path, quiet: bool) -> Result<()> {
    match index::clean_nearest(path)? {
        Some(dir) if !quiet => println!("Removed index data from {}", dir.display()),
        None if !quiet => println!("No index found (looked up from {})", path.display()),
        _ => {}
    }
    Ok(())
}
