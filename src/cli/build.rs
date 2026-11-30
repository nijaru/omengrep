//! Build or update a catalog, optionally with semantic vectors.

use std::path::Path;

use anyhow::Result;

use omengrep::index;
use omengrep::model::DeterministicEmbedder;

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
    } else if deterministic {
        index::build_with(path, &DeterministicEmbedder::default(), quiet, mode)?;
    } else {
        index::build_default(path, quiet, mode)?;
    }
    Ok(())
}
