//! Opened generations are immutable. Keep the catalog, manifest, and vector
//! store together; callers can search the snapshot but cannot replace its parts.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use rusqlite::Connection;

use crate::catalog;
use crate::manifest::Manifest;
use crate::model::{Embedder, QueryModels};
use crate::vectors::{SIMILARITY_FLOOR, VectorStore};

use crate::index::{
    CATALOG_FILE, CURRENT_FILE, GENERATIONS_DIR, MANIFEST_FILE, VECTORS_FILE, build_root, cache,
    source_plan, valid_generation_name,
};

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
        query: &str,
        k: usize,
        check_terms: bool,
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
        let embedding = model
            .embed(&[query])?
            .pop()
            .context("model returned no query embedding")?;
        anyhow::ensure!(
            embedding.len() == self.manifest.dims,
            "model returned a query embedding with the wrong dimension"
        );
        // Only a multiword text query can admit a borderline candidate.
        // If any full block qualifies, keep the original ranking unchanged.
        const NEAR_MISS_FLOOR: f32 = 0.25;
        let floor = if check_terms {
            NEAR_MISS_FLOOR
        } else {
            SIMILARITY_FLOOR
        };
        let mut hits = vectors.top_k_where(&embedding, k, floor, eligible);
        let strong = hits.partition_point(|&(_, score)| score >= SIMILARITY_FLOOR);
        if strong == 0
            && let Some(&(id, _)) = hits.first()
        {
            let content: String = self.conn.query_row(
                "SELECT substr(content, 1, 4096) FROM blocks WHERE id = ?1",
                [id],
                |row| row.get(0),
            )?;
            if terms_agree(model, query, &content)? {
                hits.truncate(1);
                return Ok(hits);
            }
        }
        hits.truncate(strong);
        Ok(hits)
    }
}

/// A weak block average can reflect a single accidental association.
/// Require two query words whose nearest matches are different source
/// words. This bounded second pass uses the already loaded model.
fn terms_agree(model: &dyn Embedder, query: &str, content: &str) -> Result<bool> {
    fn words(text: &str) -> impl Iterator<Item = String> {
        crate::tokenize::similarity_terms(text)
            .into_iter()
            .filter(|term| term.len() >= 3 && !crate::synonyms::is_filler(term))
    }
    let mut terms: Vec<_> = words(query).take(24).collect();
    let n = terms.len();
    terms.extend(words(content).take(64));
    let input: Vec<_> = terms.iter().map(String::as_str).collect();
    if n < 2 || input.len() < n + 2 {
        return Ok(false);
    }
    let vectors = model.embed(&input)?;
    anyhow::ensure!(
        vectors.len() == input.len() && vectors.iter().all(|v| v.len() == model.dims()),
        "model returned invalid term embeddings"
    );
    let (queries, words) = vectors.split_at(n);
    let mut first = None;
    for q in queries {
        let best = words
            .iter()
            .enumerate()
            .map(|(i, w)| (i, w.iter().zip(q).map(|(a, b)| a * b).sum::<f32>()))
            .filter(|(_, score)| *score >= SIMILARITY_FLOOR)
            .max_by(|a, b| a.1.total_cmp(&b.1));
        if let Some((i, _)) = best
            && *first.get_or_insert(i) != i
        {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestModel;

    impl Embedder for TestModel {
        fn id(&self) -> &str {
            "term-agreement-test"
        }
        fn dims(&self) -> usize {
            3
        }
        fn embed(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>> {
            Ok(texts
                .iter()
                .map(|&s| match s {
                    "hotel" | "lodging" | "inn" => vec![0., 1., 0.],
                    "costs" | "expenses" => vec![0., 0., 1.],
                    s if s.starts_with("text ") => {
                        let score: f32 = if s.contains("strong") { 0.5 } else { 0.27 };
                        vec![score, (1.0 - score * score).sqrt(), 0.]
                    }
                    _ => vec![1., 0., 0.],
                })
                .collect())
        }
    }

    #[test]
    fn confirmation_requires_distinct_terms_on_both_sides() -> Result<()> {
        assert!(terms_agree(&TestModel, "hotel costs", "lodging expenses")?);
        assert!(!terms_agree(&TestModel, "hotel inn", "lodging expenses")?);
        assert!(!terms_agree(&TestModel, "hotel hotel", "lodging expenses")?);
        assert!(!terms_agree(&TestModel, "hotel costs", "lodging only")?);
        Ok(())
    }

    #[test]
    fn shared_weights_still_require_matching_identity_and_dimensions() -> Result<()> {
        let models = crate::model::QueryModels::from_model(Box::new(TestModel));
        let sibling = models.clone();
        let model = models.load()?;
        let pinned = sibling.pinned(model.id(), model.dims())?;
        assert!(std::ptr::eq(model, pinned));
        assert!(sibling.pinned("other-weights", model.dims()).is_err());
        assert!(sibling.pinned(model.id(), model.dims() + 1).is_err());
        Ok(())
    }

    #[test]
    fn only_confirm_a_near_miss_when_no_eligible_block_qualifies() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        std::fs::write(root.join("a.txt"), "lodging expenses")?;
        std::fs::write(root.join("b.txt"), "strong")?;
        crate::index::build(root, &TestModel, true)?;
        let index = Index::open(root)?.with_models(Some(&crate::model::QueryModels::from_model(
            Box::new(TestModel),
        )));
        let id: i64 =
            index
                .conn
                .query_row("SELECT id FROM blocks WHERE file='a.txt'", [], |r| r.get(0))?;
        let query = "hotel costs";
        let all = index.rank_vectors(query, 10, true, |_| true)?;
        assert_eq!(all.len(), 1);
        assert_ne!(all[0].0, id);
        let scoped = index.rank_vectors(query, 10, true, |i| i == id)?;
        assert_eq!(scoped.len(), 1);
        assert_eq!(scoped[0].0, id);
        assert!(scoped[0].1 < SIMILARITY_FLOOR);
        assert!(
            index
                .rank_vectors(query, 10, false, |i| i == id)?
                .is_empty()
        );
        drop(index);
        std::fs::remove_dir_all(crate::index::cache_dir(root)?)?;
        Ok(())
    }
}
