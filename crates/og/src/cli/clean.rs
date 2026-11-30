//! og clean command: remove the .og index directory.

use std::path::Path;

use anyhow::Result;

use og_core::index::{self, INDEX_DIR};

pub fn run(path: &Path, quiet: bool) -> Result<()> {
    let start = index::build_root(path)?;
    let (root, found) = if start.join(INDEX_DIR).is_dir() {
        // Includes a legacy or interrupted build without CURRENT.
        (start.clone(), true)
    } else {
        index::find_index_root(&start)
    };
    if !found {
        if !quiet {
            println!("No index found (looked up from {})", start.display());
        }
        return Ok(());
    }
    let og_dir = root.join(INDEX_DIR);
    index::clean(&root)?;
    if !quiet {
        println!("Removed index data from {}", og_dir.display());
    }
    Ok(())
}
