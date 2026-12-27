//! Embedding models with stable IDs. A generation pins the ID and shape
//! so a query doesn't mix vectors from different model weights.

pub mod potion;

use std::sync::{Arc, OnceLock};

use anyhow::Result;

/// A text embedding model.
///
/// Implementations must be deterministic for a given model id: the same
/// input text must always produce the same vector, or generation-qualified
/// rebuilds will silently mix vector spaces.
pub trait Embedder: Send + Sync {
    /// Stable identity string pinned in the manifest (e.g. "deterministic-v1",
    /// "minishlab/potion-code-16M-v2@<weights-hash>").
    fn id(&self) -> &str;

    /// Vector dimensionality.
    fn dims(&self) -> usize;

    /// Encode source blocks in order, one unit vector per input.
    fn embed_documents(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>>;

    /// Asymmetric encoders can apply their query prompt and pooling here.
    fn embed_query(&self, query: &str) -> Result<Vec<f32>> {
        let [vector] = self
            .embed_documents(&[query])?
            .try_into()
            .map_err(|_| anyhow::anyhow!("model returned the wrong number of query embeddings"))?;
        Ok(vector)
    }

    /// Minimum relevant cosine in this model's vector space.
    fn similarity_floor(&self) -> f32;
}

/// One lazy weight table per search invocation, shared across snapshots.
/// Each snapshot still checks its own pinned identity and dimensions.
#[derive(Clone, Default)]
pub(crate) struct QueryModels {
    default: Arc<OnceLock<Box<dyn Embedder>>>,
    deterministic: DeterministicEmbedder,
}

impl QueryModels {
    pub(crate) fn load(&self) -> Result<&dyn Embedder> {
        if let Some(model) = self.default.get() {
            return Ok(model.as_ref());
        }
        let model = default_embedder()?;
        Ok(self.default.get_or_init(|| model).as_ref())
    }

    pub(crate) fn pinned(&self, id: &str, dims: usize) -> Result<&dyn Embedder> {
        let model: &dyn Embedder = if let Some(model) = self.default.get().filter(|m| m.id() == id)
        {
            model.as_ref()
        } else if id == DeterministicEmbedder::ID {
            &self.deterministic
        } else {
            anyhow::ensure!(
                id.starts_with(potion::DEFAULT_REPO),
                "unknown model id: {id}"
            );
            self.load()?
        };
        anyhow::ensure!(
            model.id() == id && model.dims() == dims,
            "index model mismatch — run 'og build --force'"
        );
        Ok(model)
    }

    pub(crate) fn from_model(model: Box<dyn Embedder>) -> Self {
        Self {
            default: Arc::new(OnceLock::from(model)),
            ..Self::default()
        }
    }
}

/// Load the default static code model. Never substitute a test model
/// if download or loading fails.
pub(crate) fn default_embedder() -> Result<Box<dyn Embedder>> {
    Ok(Box::new(potion::PotionEmbedder::load_default()?))
}

/// Hash-based test embedder. Same text in, same unit vector out, so
/// tests exercise the vector channel offline. It has no semantic signal.
#[derive(Clone)]
pub struct DeterministicEmbedder {
    dims: usize,
}

impl DeterministicEmbedder {
    pub const ID: &'static str = "deterministic-v1";

    pub fn new(dims: usize) -> Self {
        Self { dims }
    }
}

impl Default for DeterministicEmbedder {
    fn default() -> Self {
        Self::new(256)
    }
}

impl Embedder for DeterministicEmbedder {
    fn id(&self) -> &str {
        Self::ID
    }

    fn dims(&self) -> usize {
        self.dims
    }

    fn similarity_floor(&self) -> f32 {
        0.30
    }

    fn embed_documents(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>> {
        Ok(texts
            .iter()
            .map(|text| embed_deterministic(text, self.dims))
            .collect())
    }
}

/// Hash a text to a unit-normalized f32 vector of `dims` dimensions.
fn embed_deterministic(text: &str, dims: usize) -> Vec<f32> {
    // Counter mode: blake3(text || counter) blocks expand into f32 lanes.
    let mut hasher = blake3::Hasher::new();
    hasher.update(text.as_bytes());

    let mut out = vec![0.0f32; dims];
    let mut filled = 0;

    // Each blake3 block yields 8 u32 values (as 8 f32 lanes via xorshift mix).
    let mut counter: u32 = 0;
    while filled < dims {
        let mut h = hasher.clone();
        h.update(&counter.to_le_bytes());
        let digest = h.finalize();
        for word in digest.as_bytes().chunks_exact(4) {
            if filled >= dims {
                break;
            }
            let bits = u32::from_le_bytes([word[0], word[1], word[2], word[3]]);
            // Map u32 to (-1, 1), avoiding zero-division in normalize.
            out[filled] = (bits as f64 / u32::MAX as f64 * 2.0 - 1.0) as f32;
            filled += 1;
        }
        counter += 1;
    }

    // L2 normalize so dot product == cosine similarity.
    let norm = out
        .iter()
        .map(|v| (*v as f64) * (*v as f64))
        .sum::<f64>()
        .sqrt();
    if norm > 0.0 {
        for v in &mut out {
            *v = (*v as f64 / norm) as f32;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deterministic_and_normalized() {
        let a = embed_deterministic("fn main() {}", 256);
        let b = embed_deterministic("fn main() {}", 256);
        assert_eq!(a, b);

        let norm: f64 = a.iter().map(|v| (*v as f64) * (*v as f64)).sum();
        assert!((norm - 1.0).abs() < 1e-4, "not unit length: {norm}");
    }

    #[test]
    fn different_texts_differ() {
        let a = embed_deterministic("alpha", 256);
        let b = embed_deterministic("beta", 256);
        assert_ne!(a, b);

        // Distinct texts should not be collinear.
        let dot: f32 = a.iter().zip(&b).map(|(x, y)| x * y).sum();
        assert!(dot.abs() < 0.9, "unexpectedly similar: {dot}");
    }

    #[test]
    fn trait_plumbing() {
        let e = DeterministicEmbedder::default();
        assert_eq!(e.id(), "deterministic-v1");
        assert_eq!(e.dims(), 256);
        let out = e.embed_documents(&["x", "y"]).unwrap();
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].len(), 256);
    }
}
