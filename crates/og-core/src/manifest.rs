//! Generation manifest: pinned identity for an immutable published generation.
//!
//! This on-disk record names the vector space and records pending rows.
//! The same identity is used to name and reuse published generations.

use std::path::Path;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

pub const MANIFEST_VERSION: i64 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Manifest {
    pub version: i64,
    /// Index root this generation indexes (absolute, canonical).
    pub root: String,
    /// Embedder identity, or empty before the first semantic build.
    pub model_id: String,
    /// Embedding dimensions.
    pub dims: usize,
    /// Catalog schema version.
    pub schema_version: i64,
    /// Catalog blocks in this generation.
    pub blocks: usize,
    /// Blocks that need vectors before the semantic channel can run.
    #[serde(default)]
    pub pending_blocks: usize,
    /// Files indexed.
    pub files: usize,
    /// Build timestamp (unix secs).
    pub built_at: u64,
    /// Deterministic content stamp of what was indexed.
    pub content_hash: String,
}

impl Manifest {
    pub(crate) fn write(&self, path: &Path) -> Result<()> {
        self.validate_vectors()?;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(self)?)?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }

    pub(crate) fn read(path: &Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("reading manifest {}", path.display()))?;
        let m: Manifest = serde_json::from_str(&raw)
            .with_context(|| format!("parsing manifest {}", path.display()))?;
        if m.version != MANIFEST_VERSION {
            anyhow::bail!(
                "manifest version {} unsupported (expected {MANIFEST_VERSION}) — rebuild required",
                m.version
            );
        }
        m.validate_vectors()?;
        Ok(m)
    }

    fn validate_vectors(&self) -> Result<()> {
        anyhow::ensure!(
            self.pending_blocks <= self.blocks
                && (self.dims == 0) == self.model_id.is_empty()
                && (self.dims != 0 || self.pending_blocks == self.blocks),
            "invalid vector metadata"
        );
        Ok(())
    }

    fn identity(&self) -> (&str, &str, i64, usize, usize) {
        (
            &self.content_hash,
            &self.model_id,
            self.schema_version,
            self.dims,
            self.pending_blocks,
        )
    }

    pub(crate) fn same_generation(&self, other: &Self) -> bool {
        self.identity() == other.identity()
    }

    pub(crate) fn generation_name(&self) -> String {
        let (content, model, schema, dims, pending) = self.identity();
        let key = format!("{content}\x1f{model}\x1f{schema}\x1f{dims}\x1f{pending}");
        let hex = blake3::hash(key.as_bytes()).to_hex();
        format!("g-{}", &hex.as_str()[..12])
    }
}
