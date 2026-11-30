//! og build command: full-rebuild generation build + atomic publish.

use std::path::Path;

use anyhow::Result;

use og_core::index;
use og_core::model::Embedder;

pub fn run(
    path: &Path,
    deterministic: bool,
    lexical: bool,
    force: bool,
    quiet: bool,
) -> Result<()> {
    let mode = if force {
        index::Incremental::Force
    } else {
        index::Incremental::Auto
    };
    if lexical {
        index::build_lexical(path, quiet, mode)?;
        return Ok(());
    }
    let root = index::build_root(path)?;
    let embedder: Box<dyn Embedder> = if deterministic {
        Box::new(og_core::model::DeterministicEmbedder::default())
    } else {
        og_core::model::default_embedder()?
    };
    index::build_with(&root, embedder.as_ref(), quiet, mode)?;
    Ok(())
}
