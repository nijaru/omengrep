//! Native static Model2Vec embedder (potion-code-16M-v2).
//!
//! Re-implements model2vec's StaticModel.encode in Rust: WordPiece tokenize
//! (no special tokens) → filter [UNK] → truncate to max_length → mean-pool
//! embedding rows → L2 normalize. No ONNX runtime, no
//! neural warm-up: inference is a row lookup plus pooling.
//!
//! Reference semantics (MinishLab/model2vec model2vec/model.py):
//! - `tokenize`: encode_batch_fast(add_special_tokens=False); ids with
//!   unk_token_id are dropped; pre-truncate input at
//!   max_length * median_token_length chars, then truncate ids to max_length.
//! - `encode`: mean-pool rows and normalize as required by the pinned
//!   snapshot (config.json: normalize=true); empty input → zero vector.
//! - Identity: the weights file hash + tokenizer hash + dims are pinned in
//!   the index manifest; a mismatch forces a rebuild (no vector-space mixing).

use std::ops::Range;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use tokenizers::{
    DecoderWrapper, NormalizerWrapper, PostProcessorWrapper, PreTokenizerWrapper, Tokenizer,
    TokenizerImpl, models::wordpiece::WordPiece,
};

use crate::model::Embedder;

/// Default model on the Hub.
pub const DEFAULT_REPO: &str = "minishlab/potion-code-16M-v2";
const DEFAULT_REVISION: &str = "e9d2a44ca6a05ac6685f3b23709ea57eb7352d5b";
const MODEL_FILES: [&str; 3] = ["model.safetensors", "tokenizer.json", "config.json"];

// Only this exact tokenizer can use the precomputed vocabulary facts below.
const DEFAULT_TOKENIZER_HASH: &str =
    "1879a46ba0383884393658bbcf7bcf7e7d20e2863245f66f1daa92b97a8a6444";

/// Reference default (model2vec DEFAULT_MAX_LENGTH).
const MAX_LENGTH: usize = 512;

pub struct PotionEmbedder {
    id: String,
    dims: usize,
    tokenizer: Tokenizer,
    /// Original safetensors bytes and the range of the row-major F16 table.
    weights: Vec<u8>,
    embeddings: Range<usize>,
    vocab_size: usize,
    unk_token_id: Option<u32>,
    median_token_length: usize,
}

impl PotionEmbedder {
    /// Load from a local directory containing model.safetensors,
    /// tokenizer.json, and config.json.
    pub fn load_dir(dir: &Path) -> Result<Self> {
        let model_path = dir.join("model.safetensors");
        let tokenizer_path = dir.join("tokenizer.json");
        let config_path = dir.join("config.json");

        let tokenizer_json = std::fs::read_to_string(&tokenizer_path)
            .with_context(|| format!("reading {}", tokenizer_path.display()))?;
        let tokenizer_hash = blake3::hash(tokenizer_json.as_bytes()).to_hex();
        // Parse the vocabulary while reading and hashing the weights.
        let (tokenizer, weights) = rayon::join(
            || load_tokenizer(&tokenizer_json, tokenizer_hash.as_str()),
            || read_weights(&model_path),
        );
        let (tokenizer, vocab_len, median_token_length) =
            tokenizer.with_context(|| format!("loading tokenizer {}", tokenizer_path.display()))?;
        let unk_token_id = tokenizer.token_to_id("[UNK]");

        // Vectors: F16 [vocab, dims] from safetensors.
        let (raw, model_hash) =
            weights.with_context(|| format!("reading {}", model_path.display()))?;
        let (_, metadata) = safetensors::SafeTensors::read_metadata(&raw)
            .with_context(|| format!("parsing {}", model_path.display()))?;
        let tensor = metadata
            .info("embeddings")
            .context("no 'embeddings' tensor")?;
        anyhow::ensure!(
            tensor.dtype == safetensors::Dtype::F16,
            "expected F16 embeddings"
        );
        let shape = &tensor.shape;
        anyhow::ensure!(shape.len() == 2, "expected 2-D embeddings, got {shape:?}");
        let (vocab_size, dims) = (shape[0], shape[1]);
        // read_metadata validates tensor sizes and offsets relative to the data section.
        let base = raw.len() - metadata.data_len();
        let (start, end) = tensor.data_offsets;
        let embeddings = base + start..base + end;

        if vocab_len != vocab_size {
            bail!(
                "tokenizer vocab ({vocab_len}) != embedding rows ({vocab_size}) — \
                 wrong tokenizer for these weights"
            );
        }

        // The index compares dot products as cosines, so this backend
        // accepts only normalized models. A config change must not
        // silently change encoding under the same model identity.
        let config: serde_json::Value = serde_json::from_slice(&std::fs::read(&config_path)?)
            .with_context(|| format!("parsing {}", config_path.display()))?;
        anyhow::ensure!(
            config.get("normalize").and_then(|v| v.as_bool()) == Some(true),
            "Potion config must enable normalization"
        );

        // Identity pins weights + tokenizer bytes.
        let id = format!(
            "{DEFAULT_REPO}@{model_hash}@{tokenizer_hash}",
            tokenizer_hash = &tokenizer_hash[..12],
        );

        Ok(Self {
            id,
            dims,
            tokenizer,
            weights: raw,
            embeddings,
            vocab_size,
            unk_token_id,
            median_token_length,
        })
    }

    /// Resolve the default model directory, downloading to the hf-hub cache
    /// on first use. Errors carry actionable messages for offline users.
    pub fn load_default() -> Result<Self> {
        let dir = download_default_model(false)
            .context("embedding model unavailable; use --no-semantic for keyword search or run 'og model install' with network")?;
        Self::load_dir(&dir).context("cached model unreadable; run 'og model install' to repair it")
    }

    /// Explicit installation can replace a damaged cached download.
    /// Ordinary searches and status never redownload an existing snapshot.
    pub fn install_default() -> Result<Self> {
        if let Some(dir) = default_model_cached() {
            match Self::load_dir(&dir) {
                Ok(model) => return Ok(model),
                Err(err) => eprintln!("Repairing cached model: {err:#}"),
            }
        }
        let dir = download_default_model(true)?;
        Self::load_dir(&dir).context("downloaded model unreadable")
    }

    pub fn vocab_size(&self) -> usize {
        self.vocab_size
    }

    /// Tokenize one text to embedding-row ids, reference semantics:
    /// no special tokens, [UNK] dropped, truncated to MAX_LENGTH.
    fn token_ids(&self, text: &str) -> Vec<u32> {
        // Pre-truncate input: max_length * median_token_length chars.
        let char_limit = MAX_LENGTH * self.median_token_length;
        let input: String = if text.len() > char_limit {
            text.chars().take(char_limit).collect()
        } else {
            text.to_string()
        };

        let encoding = self
            .tokenizer
            .encode_char_offsets(input, false)
            .unwrap_or_default();

        let mut ids: Vec<u32> = encoding.get_ids().to_vec();
        if let Some(unk) = self.unk_token_id {
            ids.retain(|&id| id != unk);
        }
        ids.truncate(MAX_LENGTH);
        ids
    }

    fn mean_pool(&self, ids: &[u32]) -> Vec<f32> {
        let mut out = vec![0.0f32; self.dims];
        if ids.is_empty() {
            return out;
        }
        let (table, _) = self.weights[self.embeddings.clone()].as_chunks::<2>();
        for &id in ids {
            let start = id as usize * self.dims;
            let row = &table[start..start + self.dims];
            for (o, &bytes) in out.iter_mut().zip(row) {
                *o += half::f16::from_le_bytes(bytes).to_f32();
            }
        }
        for o in &mut out {
            *o /= ids.len() as f32;
        }
        out
    }

    fn l2_normalize(v: &mut [f32]) {
        let norm: f32 = v.iter().map(|x| x * x).sum::<f32>().sqrt();
        if norm > 1e-12 {
            for x in v {
                *x /= norm;
            }
        }
    }
}

impl Embedder for PotionEmbedder {
    fn id(&self) -> &str {
        &self.id
    }

    fn dims(&self) -> usize {
        self.dims
    }

    fn similarity_floor(&self) -> f32 {
        0.30
    }

    fn embed_documents(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>> {
        Ok(texts.iter().map(|t| self.embed_one(t)).collect())
    }
}

impl PotionEmbedder {
    fn embed_one(&self, text: &str) -> Vec<f32> {
        let ids = self.token_ids(text);
        let mut v = self.mean_pool(&ids);
        Self::l2_normalize(&mut v);
        v
    }
}

fn load_tokenizer(json: &str, hash: &str) -> Result<(Tokenizer, usize, usize)> {
    if hash == DEFAULT_TOKENIZER_HASH {
        // Deserialize directly into WordPiece: ModelWrapper otherwise builds an
        // intermediate JSON tree for the entire vocabulary.
        type PotionTokenizer = TokenizerImpl<
            WordPiece,
            NormalizerWrapper,
            PreTokenizerWrapper,
            PostProcessorWrapper,
            DecoderWrapper,
        >;
        let tokenizer = serde_json::from_str::<PotionTokenizer>(json)?;
        // Both added tokens already occur in the base vocabulary. Counting
        // with added tokens would clone the entire map in tokenizers 0.23.1.
        let len = tokenizer.get_vocab_size(false);
        const MEDIAN_TOKEN_BYTES: usize = 7;
        return Ok((tokenizer.into(), len, MEDIAN_TOKEN_BYTES));
    }

    let tokenizer = serde_json::from_str::<Tokenizer>(json)?;
    let vocab = tokenizer.get_vocab(true);
    let mut lengths: Vec<_> = vocab.keys().map(String::len).collect();
    Ok((tokenizer, vocab.len(), median(&mut lengths).clamp(1, 8)))
}

fn read_weights(path: &Path) -> std::io::Result<(Vec<u8>, String)> {
    let raw = std::fs::read(path)?;
    let hash = blake3::hash(&raw).to_hex()[..12].to_string();
    Ok((raw, hash))
}

fn median(sorted: &mut [usize]) -> usize {
    sorted.sort_unstable();
    sorted[sorted.len() / 2]
}

fn default_repo() -> hf_hub::Repo {
    hf_hub::Repo::with_revision(
        DEFAULT_REPO.into(),
        hf_hub::RepoType::Model,
        DEFAULT_REVISION.into(),
    )
}

/// Local-only presence check. Look directly in the pinned snapshot so an
/// existing download via the main branch is reusable without networking.
pub fn default_model_cached() -> Option<PathBuf> {
    let cache = hf_hub::Cache::from_env();
    let dir = cache.repo(default_repo()).pointer_path(DEFAULT_REVISION);
    MODEL_FILES
        .iter()
        .all(|name| dir.join(name).is_file())
        .then_some(dir)
}

fn download_default_model(repair: bool) -> Result<PathBuf> {
    if !repair && let Some(dir) = default_model_cached() {
        return Ok(dir);
    }

    let cache = hf_hub::Cache::from_env();
    eprintln!(
        "Downloading embedding model {DEFAULT_REPO} (~33 MB) to {}",
        cache.path().display()
    );
    let api = hf_hub::api::sync::ApiBuilder::from_cache(cache)
        .build()
        .context("creating HF API client (offline?)")?;
    let repo = api.repo(default_repo());
    for name in MODEL_FILES {
        let file = if repair {
            repo.download(name)
        } else {
            repo.get(name)
        };
        file.with_context(|| {
            format!("downloading {name} from {DEFAULT_REPO}; run 'og model install' with network to prefetch")
        })?;
    }
    default_model_cached().context("model download did not populate the pinned snapshot")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pools_only_the_embedding_tensor() -> Result<()> {
        use safetensors::tensor::{Dtype, TensorView, serialize};

        let dir = tempfile::tempdir()?;
        let path = dir.path();
        std::fs::write(path.join("config.json"), r#"{"normalize":true}"#)?;
        std::fs::write(
            path.join("tokenizer.json"),
            r#"{
            "model":{"type":"WordLevel","vocab":{"[UNK]":0,"one":1,"two":2},"unk_token":"[UNK]"}
        }"#,
        )?;
        let bytes: Vec<_> = [0.0, 0.0, 1.0, -2.0, 0.5, 4.0]
            .into_iter()
            .flat_map(|v| half::f16::from_f32(v).to_le_bytes())
            .collect();
        let prefix = TensorView::new(Dtype::F32, vec![1], &[0; 4])?;
        let table = TensorView::new(Dtype::F16, vec![3, 2], &bytes)?;
        let weights = serialize([("bias", prefix), ("embeddings", table)], None)?;
        std::fs::write(path.join("model.safetensors"), weights)?;

        let model = PotionEmbedder::load_dir(path)?;
        assert_eq!(model.median_token_length, 3);
        assert_eq!(model.mean_pool(&[2, 1, 2]), [2.0 / 3.0, 2.0]);
        assert_eq!(model.embed_one("missing"), [0.0, 0.0]);
        Ok(())
    }

    #[test]
    #[ignore = "requires the cached default Potion snapshot"]
    fn pinned_tokenizer_matches_generic_loader() -> Result<()> {
        let dir = default_model_cached().expect("missing default Potion snapshot");
        let json = std::fs::read_to_string(dir.join("tokenizer.json"))?;
        let hash = blake3::hash(json.as_bytes()).to_hex();
        assert_eq!(hash.as_str(), DEFAULT_TOKENIZER_HASH);
        let (fast, count, median) = load_tokenizer(&json, hash.as_str())?;
        let (generic, expected_count, expected_median) = load_tokenizer(&json, "")?;
        assert_eq!((count, median), (expected_count, expected_median));
        assert_eq!(
            fast.to_string(false).unwrap(),
            generic.to_string(false).unwrap()
        );
        Ok(())
    }

    #[test]
    fn median_sane() {
        assert_eq!(median(&mut [3, 1, 2]), 2);
        assert_eq!(median(&mut [5, 1, 2, 4]), 4); // upper median on even splits
    }

    #[test]
    fn l2() {
        let mut v = vec![3.0, 4.0];
        PotionEmbedder::l2_normalize(&mut v);
        let norm: f32 = v.iter().map(|x| x * x).sum::<f32>().sqrt();
        assert!((norm - 1.0).abs() < 1e-5);
    }
}
