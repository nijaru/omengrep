//! Opened generations are immutable. Keep the catalog, manifest, and vector
//! store together; callers can search the snapshot but cannot replace its parts.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use rusqlite::Connection;

use crate::catalog;
use crate::manifest::Manifest;
use crate::model::{self, Embedder};
use crate::vectors::VectorStore;

use crate::index::{
    CATALOG_FILE, CURRENT_FILE, GENERATIONS_DIR, INDEX_DIR, MANIFEST_FILE, VECTORS_FILE,
    source_plan, valid_generation_name, validate_index_root_encoding,
};

pub struct Index {
    root: PathBuf,
    dir: PathBuf,
    manifest: Manifest,
    conn: Connection,
    vectors: Option<VectorStore>,
    query_model: Option<Box<dyn Embedder>>,
}

impl Index {
    pub fn open(root: &Path) -> Result<Self> {
        validate_index_root_encoding(root)?;
        let og_dir = root.join(INDEX_DIR);
        let pointer = og_dir.join(CURRENT_FILE);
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

    pub(super) fn open_generation(root: &Path, dir: &Path) -> Result<Self> {
        let manifest = Manifest::read(&dir.join(MANIFEST_FILE))?;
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
            query_model: None,
        })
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

    /// Indexed file-local occurrences of `name` (calls, imports, or
    /// references as filtered). Candidates only — no target is resolved.
    pub fn lookup_refs(
        &self,
        name: &str,
        kind: Option<crate::relations::RelationKind>,
    ) -> Result<Vec<crate::relations::Relation>> {
        crate::relations::lookup_refs(&self.conn, name, kind)
    }

    /// Distinct call names indexed for `file`, in first-occurrence order.
    pub fn likely_called_names_in_file(&self, file: &str) -> Result<Vec<String>> {
        crate::relations::likely_called_names_in_file(&self.conn, file)
    }

    pub(super) fn accepts_model(&self, model: &dyn Embedder) -> bool {
        self.vectors.is_none() || self.model_matches(model)
    }

    pub(super) fn model_for_update(&self) -> Result<Box<dyn Embedder>> {
        if self.vectors.is_none() {
            return model::default_embedder();
        }
        self.load_pinned_model()
    }

    /// Keep the model just used by a build for the subsequent query.
    pub(super) fn with_query_model(mut self, model: Option<Box<dyn Embedder>>) -> Result<Self> {
        if let Some(model) = &model {
            self.check_model(model.as_ref())?;
        }
        self.query_model = model;
        Ok(self)
    }

    fn model_matches(&self, model: &dyn Embedder) -> bool {
        self.manifest.model_id == model.id() && self.manifest.dims == model.dims()
    }

    fn check_model(&self, model: &dyn Embedder) -> Result<()> {
        anyhow::ensure!(
            self.model_matches(model),
            "index model mismatch — run 'og build --force'"
        );
        Ok(())
    }

    fn load_pinned_model(&self) -> Result<Box<dyn Embedder>> {
        let model = model::embedder_for(&self.manifest.model_id)?;
        self.check_model(model.as_ref())?;
        Ok(model)
    }

    pub(crate) fn rank_vectors(
        &self,
        query: &str,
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
        let loaded;
        let model = if let Some(model) = &self.query_model {
            model
        } else {
            loaded = self.load_pinned_model()?;
            &loaded
        };
        let embedding = model
            .embed(&[query])?
            .pop()
            .context("model returned no query embedding")?;
        anyhow::ensure!(
            embedding.len() == self.manifest.dims,
            "model returned a query embedding with the wrong dimension"
        );
        Ok(vectors.top_k_where(&embedding, k, eligible))
    }
}
