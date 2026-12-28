//! Standalone retrieval experiment. Not part of the og package.
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use anyhow::{Context, Result, ensure};
use omengrep::index::{self, Index};
use omengrep::model::Embedder;
use omengrep::types::{OutputFormat, SearchResult};
use omengrep::{output, retrieve};
use ort::session::Session;
use ort::value::Tensor;
use tokenizers::{Tokenizer, TruncationParams};
use usage::Cli;

/// Try independent DenseRepr and keyword results on one directory.
#[derive(Cli)]
#[usage(bin = "og-dense", unknown_flags = "error")]
struct Args {
    query: String,
    /// Directory to index in full, then refresh on each search
    root: PathBuf,
    #[usage(short = 'n', default = "5")]
    limit: usize,
    #[usage(long)]
    json: bool,
}

struct Dense {
    session: Mutex<Session>,
    tokenizer: Tokenizer,
    documents: AtomicUsize,
}

fn verified(path: &Path, digest: &str) -> Result<Vec<u8>> {
    let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    ensure!(
        blake3::Hasher::new()
            .update_rayon(&bytes)
            .finalize()
            .to_hex()
            .as_str()
            == digest,
        "wrong snapshot: {}",
        path.display()
    );
    Ok(bytes)
}

impl Dense {
    fn load() -> Result<Self> {
        let runtime =
            PathBuf::from(std::env::var_os("ORT_DYLIB_PATH").context("set ORT_DYLIB_PATH")?);
        ensure!(runtime.is_absolute(), "use an absolute ORT_DYLIB_PATH");
        ort::init_from(runtime)?.commit();
        let dir = PathBuf::from(
            std::env::var_os("DENSE_DIR").context("set DENSE_DIR to the pinned snapshot")?,
        );
        let mut tokenizer = Tokenizer::from_bytes(verified(
            &dir.join("tokenizer.json"),
            "3b721047bba3cd729d119a031478c68fe8ea41e3aa91afe618a55ad5b26fe6d0",
        )?)
        .map_err(anyhow::Error::from_boxed)?;
        tokenizer
            .with_padding(None)
            .with_truncation(Some(TruncationParams {
                max_length: 768,
                ..Default::default()
            }))
            .map_err(anyhow::Error::from_boxed)?;
        let weights = verified(
            &dir.join("onnx/model.onnx"),
            "d627a47448748e50f300f9c49655e91b28b500bccc18c8d57f1ab209ee0dcd08",
        )?;
        let session = Session::builder()?
            .with_intra_threads(4)
            .and_then(|b| b.with_prepacking(false))
            .and_then(|b| b.with_config_entry("session.intra_op.allow_spinning", "0"))
            .map_err(|e| anyhow::anyhow!("{e}"))?
            .commit_from_memory(&weights)?;
        Ok(Self {
            session: Mutex::new(session),
            tokenizer,
            documents: AtomicUsize::new(0),
        })
    }
}

impl Embedder for Dense {
    fn id(&self) -> &str {
        "denserepr-code-48M-EN-v1.2@1b571a8d5e95/cls-768"
    }
    fn dims(&self) -> usize {
        384
    }
    // Expose nearest neighbours without claiming a calibrated no-match decision.
    fn similarity_floor(&self) -> f32 {
        f32::MIN_POSITIVE
    }
    fn embed_documents(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>> {
        self.documents.fetch_add(texts.len(), Ordering::Relaxed);
        texts.iter().map(|s| self.embed_query(s)).collect()
    }
    fn embed_query(&self, text: &str) -> Result<Vec<f32>> {
        let tokens = self
            .tokenizer
            .encode(text.trim(), true)
            .map_err(anyhow::Error::from_boxed)?;
        let ids: Vec<i64> = tokens.get_ids().iter().copied().map(i64::from).collect();
        let shape = [1, ids.len()];
        let mut session = self
            .session
            .lock()
            .map_err(|_| anyhow::anyhow!("session poisoned"))?;
        let outputs = session.run(ort::inputs![
            "input_ids" => Tensor::from_array((shape, ids))?,
            "attention_mask" => Tensor::from_array((shape, vec![1i64;shape[1]]))?,
        ])?;
        let (shape, hidden) = outputs[0].try_extract_tensor::<f32>()?;
        ensure!(
            **shape == [1, tokens.len() as i64, self.dims() as i64],
            "unexpected hidden size"
        );
        let cls = &hidden[..self.dims()];
        let norm = cls.iter().map(|x| x * x).sum::<f32>().sqrt();
        ensure!(norm.is_finite() && norm > 0., "invalid embedding");
        Ok(cls.iter().map(|x| x / norm).collect())
    }
}

fn merge(
    query: &str,
    limit: usize,
    mut words: Vec<SearchResult>,
    semantic: Vec<SearchResult>,
) -> Vec<SearchResult> {
    let exact = words
        .iter()
        .take_while(|r| {
            r.name == query.trim()
                && matches!(r.block_type.as_str(), "class" | "function" | "method")
        })
        .count();
    let mut keywords = words.split_off(exact).into_iter();
    let mut vectors = semantic.into_iter();
    // Skip duplicates within each turn so a shared hit doesn't cost a slot.
    while words.len() < limit {
        let before = words.len();
        for channel in [&mut vectors, &mut keywords] {
            if words.len() == limit {
                break;
            }
            if let Some(hit) = channel.find(|r| !words.iter().any(|w| same_block(w, r))) {
                words.push(hit);
            }
        }
        if words.len() == before {
            break;
        }
    }
    words
}

fn same_block(a: &SearchResult, b: &SearchResult) -> bool {
    a.file == b.file
        && a.line == b.line
        && a.end_line == b.end_line
        && a.name == b.name
        && a.block_type == b.block_type
        && a.content == b.content
}

fn main() -> Result<()> {
    let args = Args::parse();
    ensure!(
        std::env::var_os("OG_CACHE_DIR").is_some_and(|s| !s.is_empty()),
        "set OG_CACHE_DIR to a separate experimental cache"
    );
    ensure!(
        !args.query.trim().is_empty() && args.limit > 0,
        "expected a query and a positive limit"
    );
    let root = args.root.canonicalize()?;
    ensure!(root.is_dir(), "expected a directory");
    let start = Instant::now();
    let model = Dense::load()?;
    let load = start.elapsed();
    if let Ok(snapshot) = Index::open(&root) {
        ensure!(
            snapshot.manifest().model_id == model.id(),
            "choose a separate OG_CACHE_DIR"
        );
    }
    index::build(&root, &model, true)?;
    let count = model.documents.load(Ordering::Relaxed);
    let index = Index::open(&root)?.with_embedder(Box::new(model))?;
    let indexed = start.elapsed();
    let words = retrieve::search(&index, &args.query, args.limit, false)?;
    let vectors = retrieve::semantic(&index, &args.query, args.limit)?;
    let hits = merge(&args.query, args.limit, words, vectors);
    eprintln!(
        "load {load:.1?}, refresh {:.1?} ({count} embedded), query {:.1?}",
        indexed - load,
        start.elapsed() - indexed
    );
    output::print_results(
        hits.into_iter().map(|r| (root.clone(), r)).collect(),
        if args.json {
            OutputFormat::Json
        } else {
            OutputFormat::Default
        },
        false,
        3,
        output::Preview::Query(&args.query),
        Some(&args.query),
        &[],
    )
}
