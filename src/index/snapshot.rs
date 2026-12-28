//! Opened generations are immutable. Keep the catalog, manifest, and vector
//! store together; callers can search the snapshot but cannot replace its parts.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use rusqlite::Connection;

use crate::catalog;
use crate::manifest::Manifest;
use crate::model::{Embedder, QueryModels};
use crate::vectors::VectorStore;

use crate::index::{
    CATALOG_FILE, CURRENT_FILE, GENERATIONS_DIR, MANIFEST_FILE, VECTORS_FILE, build_root, cache,
    source_plan, valid_generation_name,
};

pub(crate) enum VectorQuery<'a> {
    Text(&'a str),
    Block(i64),
}

pub struct Index {
    root: PathBuf,
    dir: PathBuf,
    manifest: Manifest,
    conn: Connection,
    vectors: Option<VectorStore>,
    models: QueryModels,
}

impl Index {
    pub fn open(root: &Path) -> Result<Self> {
        let root = build_root(root)?;
        Self::open_at(&root, &cache::for_root(&root)?)
    }

    pub(super) fn open_at(root: &Path, og_dir: &Path) -> Result<Self> {
        let pointer = og_dir.join(CURRENT_FILE);
        cache::check_file(&pointer)?;
        cache::check_dir(&og_dir.join(GENERATIONS_DIR))?;
        let open_current = |current: &str| {
            let name = current.trim();
            anyhow::ensure!(
                valid_generation_name(name),
                "invalid CURRENT generation name"
            );
            Self::open_generation(root, &og_dir.join(GENERATIONS_DIR).join(name))
                .with_context(|| format!("opening generation {name}"))
        };
        let current =
            std::fs::read_to_string(&pointer).context("no index found — run 'og build' first")?;
        // A writer can retire a generation between reading CURRENT and
        // opening it. Retry if the pointer moved while we were opening it.
        let opened = open_current(&current);
        if opened.is_err()
            && let Ok(next) = std::fs::read_to_string(&pointer)
            && next != current
        {
            return open_current(&next);
        }
        opened
    }

    /// Open a generation already selected by the caller.
    pub(super) fn open_generation(root: &Path, dir: &Path) -> Result<Self> {
        cache::check_dir(dir)?;
        for file in [MANIFEST_FILE, CATALOG_FILE, VECTORS_FILE] {
            cache::check_file(&dir.join(file))?;
        }
        let manifest = Manifest::read(&dir.join(MANIFEST_FILE))?;
        anyhow::ensure!(
            Path::new(&manifest.root) == root,
            "index belongs to a different root"
        );
        anyhow::ensure!(
            manifest.schema_version == catalog::SCHEMA_VERSION,
            "index schema {} unsupported — run 'og build' to rebuild",
            manifest.schema_version
        );
        let conn = catalog::open_readonly(&dir.join(CATALOG_FILE))?;
        // Use the partial index to check presence without counting every block.
        let has_pending: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM blocks WHERE vector_pending = 1)",
            [],
            |row| row.get(0),
        )?;
        anyhow::ensure!(
            has_pending == (manifest.pending_blocks != 0),
            "catalog and manifest disagree about pending vectors"
        );
        let vectors = if manifest.dims == 0 {
            None
        } else {
            let store = VectorStore::open(&dir.join(VECTORS_FILE), manifest.dims)?;
            let sql = if manifest.pending_blocks == 0 {
                "SELECT coalesce(max(id), 0) FROM blocks"
            } else {
                "SELECT coalesce(max(id), 0) FROM blocks WHERE vector_pending = 0"
            };
            let last_id: i64 = conn.query_row(sql, [], |r| r.get(0))?;
            anyhow::ensure!(
                store.len() as i64 >= last_id,
                "vector store is missing rows"
            );
            Some(store)
        };
        Ok(Self {
            root: root.to_path_buf(),
            dir: dir.to_path_buf(),
            manifest,
            conn,
            vectors,
            models: QueryModels::default(),
        })
    }

    /// Query a generation built with a caller-provided embedder. Never fall
    /// back to the default encoder for an incompatible vector space.
    pub fn with_embedder(mut self, model: Box<dyn Embedder>) -> Result<Self> {
        anyhow::ensure!(self.model_matches(model.as_ref()), "index model mismatch");
        self.models = QueryModels::from_model(model);
        Ok(self)
    }

    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    pub fn generation_dir(&self) -> &Path {
        &self.dir
    }

    /// Check freshness against the root this snapshot was opened from.
    pub fn needs_update(&self) -> Result<bool> {
        source_plan(&self.root, Some(self))?.is_stale()
    }

    pub(crate) fn catalog(&self) -> &Connection {
        &self.conn
    }

    /// Match by the encoder's input, not source position. Borrow the immutable
    /// generation's bytes so staging can reuse rowids in any order.
    pub(super) fn file_vectors(&self, path: &str) -> Result<HashMap<String, &[u8]>> {
        let mut by_text = HashMap::new();
        if let Some(store) = &self.vectors {
            let mut stmt = self.conn.prepare_cached(
                "SELECT id, block_type, name, content FROM blocks WHERE file = ?1 AND vector_pending = 0",
            )?;
            let mut rows = stmt.query([path])?;
            while let Some(row) = rows.next()? {
                let text = crate::types::block_text(
                    row.get_ref(1)?.as_str()?,
                    row.get_ref(2)?.as_str()?,
                    row.get_ref(3)?.as_str()?,
                    path,
                );
                by_text.insert(text, store.encoded_row(row.get(0)?)?);
            }
        }
        Ok(by_text)
    }

    pub(super) fn accepts_model(&self, model: &dyn Embedder) -> bool {
        self.vectors.is_none() || self.model_matches(model)
    }

    pub(super) fn model_for_update<'a>(&self, models: &'a QueryModels) -> Result<&'a dyn Embedder> {
        if self.vectors.is_none() {
            return models.load();
        }
        self.load_pinned_model(models)
    }

    pub(super) fn with_models(mut self, models: Option<&QueryModels>) -> Self {
        if let Some(models) = models {
            self.models = models.clone();
        }
        self
    }

    fn model_matches(&self, model: &dyn Embedder) -> bool {
        self.manifest.model_id == model.id() && self.manifest.dims == model.dims()
    }

    fn load_pinned_model<'a>(&self, models: &'a QueryModels) -> Result<&'a dyn Embedder> {
        models.pinned(&self.manifest.model_id, self.manifest.dims)
    }

    pub(crate) fn rank_vectors(
        &self,
        query: VectorQuery<'_>,
        k: usize,
        eligible: impl Fn(i64) -> bool + Sync,
    ) -> Result<Vec<(i64, f32)>> {
        anyhow::ensure!(
            self.manifest.pending_blocks == 0,
            "index vectors are pending — run 'og build' before direct semantic retrieval"
        );
        let Some(vectors) = self.vectors.as_ref().filter(|store| !store.is_empty()) else {
            return Ok(Vec::new());
        };
        let model = self.load_pinned_model(&self.models)?;
        let embedding = match query {
            VectorQuery::Text(text) => model.embed_query(text)?,
            VectorQuery::Block(id) => vectors.embedding(id)?,
        };
        anyhow::ensure!(
            embedding.len() == self.manifest.dims,
            "model returned a query embedding with the wrong dimension"
        );
        let floor = model.similarity_floor();
        anyhow::ensure!(
            floor > 0.0 && floor <= 1.0,
            "invalid model similarity floor"
        );
        Ok(vectors.top_k_where(&embedding, k, floor, eligible))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Asymmetric;
    impl Embedder for Asymmetric {
        fn id(&self) -> &str {
            "asymmetric-test"
        }
        fn dims(&self) -> usize {
            2
        }
        fn similarity_floor(&self) -> f32 {
            0.9
        }
        fn embed_documents(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>> {
            Ok(texts
                .iter()
                .map(|s| {
                    if s.contains("north") {
                        vec![0., 1.]
                    } else {
                        vec![1., 0.]
                    }
                })
                .collect())
        }
        fn embed_query(&self, _: &str) -> Result<Vec<f32>> {
            Ok(vec![0., 1.])
        }
    }

    #[test]
    fn text_uses_query_encoder_but_similar_uses_stored_document() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        std::fs::write(root.join("a.txt"), "north")?;
        std::fs::write(root.join("b.txt"), "south")?;
        crate::index::build(root, &Asymmetric, true)?;
        let wrong = Box::new(crate::model::DeterministicEmbedder::default());
        assert!(Index::open(root)?.with_embedder(wrong).is_err());
        let index = Index::open(root)?.with_embedder(Box::new(Asymmetric))?;
        let south: i64 =
            index
                .conn
                .query_row("SELECT id FROM blocks WHERE file='b.txt'", [], |r| r.get(0))?;
        let hits = crate::retrieve::semantic(&index, "south", 2)?;
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].file, "a.txt");
        let hits = index.rank_vectors(VectorQuery::Block(south), 2, |_| true)?;
        assert_eq!(hits, [(south, 1.0)]);
        drop(index);
        std::fs::remove_dir_all(crate::index::cache_dir(root)?)?;
        Ok(())
    }

    #[test]
    fn shared_weights_still_require_matching_identity_and_dimensions() -> Result<()> {
        let models = QueryModels::from_model(Box::new(Asymmetric));
        let sibling = models.clone();
        let model = models.load()?;
        let pinned = sibling.pinned(model.id(), model.dims())?;
        assert!(std::ptr::eq(model, pinned));
        assert!(sibling.pinned("other-weights", model.dims()).is_err());
        assert!(sibling.pinned(model.id(), model.dims() + 1).is_err());
        Ok(())
    }
}
