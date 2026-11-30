//! og status command: report the published generation.

use std::path::Path;

use anyhow::{Context, Result};

use og_core::index::{self, Index};
use og_core::types::EXIT_ERROR;

pub fn run(path: &Path) -> Result<()> {
    let start = path
        .canonicalize()
        .with_context(|| format!("opening status path {}", path.display()))?;
    let (root, found) = index::find_index_root(&start);
    if !found {
        println!("No index found (looked up from {})", start.display());
        return Ok(());
    }

    // Open the full index (catalog + sidecar, not just the manifest):
    // a corrupt catalog must be reported as corrupt, not as healthy.
    let idx = match Index::open(&root) {
        Ok(i) => i,
        Err(e) => {
            println!("Index root:    {}", root.display());
            println!("Status:       corrupt ({e:#})");
            println!("Recovery:     og build --force <root>");
            std::process::exit(EXIT_ERROR);
        }
    };
    let m = &idx.manifest;

    // Staleness: the same check searches auto-applies. Status is where a
    // human inspects, so say whether the index is fresh.
    let freshness = idx.needs_update(&root);

    let gen_dir = idx.generation_dir();
    let gen_name = gen_dir.file_name().unwrap_or_default().to_string_lossy();
    let size = dir_size(gen_dir)
        .map(human_size)
        .unwrap_or_else(|| "?".into());

    println!("Index root:    {}", root.display());
    println!("Generation:   {} ({})", gen_name, size);
    match &freshness {
        Ok(true) => println!("Status:       stale (search refreshes it, or run: og build)"),
        Ok(false) => println!("Status:       up to date"),
        Err(_) => println!("Status:       unknown (scan failed)"),
    }
    println!("Files:         {}", m.files);
    println!("Blocks:        {}", m.blocks);
    if m.model_id.is_empty() {
        println!("Model:         none (lexical index)");
    } else {
        println!("Model:         {}", m.model_id);
        println!("Dimensions:    {}", m.dims);
    }
    if m.pending_blocks > 0 {
        println!(
            "Vectors:       {} pending (built on semantic search)",
            m.pending_blocks
        );
    }
    freshness.context("checking index freshness")?;
    Ok(())
}

fn dir_size(path: &Path) -> Option<u64> {
    let mut total = 0u64;
    for entry in std::fs::read_dir(path).ok()? {
        let entry = entry.ok()?;
        total += entry.metadata().ok()?.len();
    }
    Some(total)
}

fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut size = bytes as f64;
    let mut unit = 0;
    while size >= 1024.0 && unit < UNITS.len() - 1 {
        size /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{size:.1} {}", UNITS[unit])
    }
}
