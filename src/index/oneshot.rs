//! A single input needs no directory walk, publication or cache entry.
use std::fs::{self, File};
use std::hash::{BuildHasher, RandomState};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::catalog;
use crate::extract::Extractor;
use crate::index::{CATALOG_FILE, Index, MANIFEST_FILE, VECTORS_FILE, embed_pending};
use crate::manifest::{MANIFEST_VERSION, Manifest};
use crate::model::{self, Embedder};
use crate::retrieve;
use crate::scan::Fingerprint;
use crate::scope::Scope;
use crate::search::Filters;
use crate::types::{Block, SearchResult};
use crate::vectors::VectorWriter;

/// `None` denotes explicit stdin, never an implicit read from a pipe.
pub(crate) fn search(
    file: Option<&Path>,
    query: &str,
    k: usize,
    semantic: bool,
    filters: &Filters,
) -> Result<(PathBuf, Vec<SearchResult>, bool)> {
    let (root, name) = match file {
        Some(path) => (
            path.parent().context("missing file parent")?.to_owned(),
            path.file_name()
                .and_then(|s| s.to_str())
                .context("file name must be UTF-8")?,
        ),
        None => (std::env::current_dir()?.canonicalize()?, "-"),
    };
    if k == 0 || query.trim().is_empty() || !filters.matches_file(Path::new(name)) {
        return Ok((root, Vec::new(), false));
    }
    let source = match file {
        Some(path) => File::open(path)
            .map_err(anyhow::Error::from)
            .and_then(read_text)
            .with_context(|| format!("reading {}", path.display()))?,
        None => read_text(io::stdin().lock()).context("reading stdin")?,
    };
    let blocks = Extractor::new().extract(name, &source)?;
    if blocks.is_empty() {
        return Ok((root, Vec::new(), false));
    }
    let model = semantic.then(model::default_embedder).transpose()?;
    let dir = Scratch::new()?;
    let index = dir.open(&root, name, &source, &blocks, model)?;
    let (hits, lexical) =
        retrieve::search_with_signal(&index, query, k, semantic, filters, &Scope::All)?;
    Ok((root, hits, lexical))
}

fn read_text(input: impl Read) -> Result<String> {
    // Same per-file cap as the directory scanner, including for pipes and growing files.
    const LIMIT: u64 = 1_000_000;
    let mut bytes = Vec::new();
    input.take(LIMIT + 1).read_to_end(&mut bytes)?;
    anyhow::ensure!(bytes.len() as u64 <= LIMIT, "input exceeds {LIMIT} bytes");
    anyhow::ensure!(!bytes.contains(&0), "binary input contains a NUL byte");
    String::from_utf8(bytes).context("input must be UTF-8")
}

/// The regular ranker reads a SQLite snapshot and mmap vectors. Own their
/// private directory until both handles close, including on early returns.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Result<Self> {
        let nonce = RandomState::new().hash_one(());
        let path = std::env::temp_dir().join(format!("og-{nonce:016x}"));
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder
            .create(&path)
            .context("creating temporary search directory")?;
        Ok(Self(path))
    }

    fn open(
        &self,
        root: &Path,
        name: &str,
        source: &str,
        blocks: &[Block],
        model: Option<Box<dyn Embedder>>,
    ) -> Result<Index> {
        let conn = catalog::open(&self.0.join(CATALOG_FILE))?;
        catalog::init_schema(&conn)?;
        let fingerprint = Fingerprint {
            size: source.len() as i64,
            mtime: 0,
            ctime: 0,
        };
        let hash = blake3::hash(source.as_bytes()).to_hex().to_string();
        catalog::insert_file(&conn, name, fingerprint, &hash, blocks)?;
        if let Some(model) = &model {
            let mut vectors = VectorWriter::create(&self.0.join(VECTORS_FILE), model.dims())?;
            embed_pending(&conn, &mut vectors, model.as_ref())?;
            vectors.finish()?;
        }
        drop(conn);
        Manifest {
            version: MANIFEST_VERSION,
            root: root
                .to_str()
                .context("search root must be UTF-8")?
                .to_owned(),
            model_id: model
                .as_ref()
                .map_or_else(String::new, |m| m.id().to_owned()),
            dims: model.as_deref().map_or(0, Embedder::dims),
            schema_version: catalog::SCHEMA_VERSION,
            blocks: blocks.len(),
            pending_blocks: if model.is_some() { 0 } else { blocks.len() },
            files: 1,
            built_at: 0,
            content_hash: hash,
        }
        .write(&self.0.join(MANIFEST_FILE))?;
        Index::open_generation(root, &self.0)?.with_query_model(model)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_dir_all(&self.0) {
            eprintln!(
                "Could not remove temporary search directory {}: {error}",
                self.0.display()
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::DeterministicEmbedder;
    use crate::types::block_text;

    #[test]
    fn temporary_vectors_are_queryable_and_cleaned_up() -> Result<()> {
        let root = std::env::current_dir()?;
        let source = "fn sample() {}";
        let blocks = Extractor::new().extract("sample.rs", source)?;
        let block = &blocks[0];
        let query = block_text(&block.block_type, &block.name, &block.content);
        let path = {
            let dir = Scratch::new()?;
            let model = Box::new(DeterministicEmbedder::default());
            let index = dir.open(&root, "sample.rs", source, &blocks, Some(model))?;
            let hits = index.rank_vectors(&query, 1, false, |_| true)?;
            assert_eq!(hits.len(), 1);
            assert!(hits[0].1 > 0.99);
            dir.0.clone()
        };
        assert!(!path.exists());
        Ok(())
    }
}
