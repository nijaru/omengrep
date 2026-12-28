//! Try word-level reranking on the first ten ordinary search hits:
//! `cargo run --release --example words -- "why do some emoji take up two columns" ./src`
//!
//! This checkout-only experiment uses the normal search cache. It loads a
//! separate Potion scorer and keeps word matches only for this invocation.
//! Scores are mean best positive word cosines, not probabilities. Long blocks
//! have more chances to match. No additional threshold or stored vectors.
use std::collections::HashMap;
use std::io::{self, Write};
use std::path::PathBuf;
use std::time::Instant;

use anyhow::{Result, ensure};
use omengrep::model::{Embedder, potion::PotionEmbedder};
use omengrep::types::OutputFormat;
use omengrep::{output, search, tokenize};
use usage::Cli;

/// Inspect which words support each result, alongside its original rank.
#[derive(Cli)]
#[usage(bin = "words", unknown_flags = "error")]
struct Args {
    query: String,
    path: PathBuf,
}

struct Alignment {
    score: f32,
    matches: Vec<(f32, String)>,
}

fn align(
    query: &[Vec<f32>],
    words: impl IntoIterator<Item = String>,
    cache: &mut HashMap<String, Vec<f32>>,
    model: &dyn Embedder,
) -> Result<Alignment> {
    let mut matches = vec![(0.0, String::new()); query.len()];
    for word in words {
        let scores = match cache.entry(word.clone()) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                let vector = model.embed_query(&word)?;
                entry.insert(
                    query
                        .iter()
                        .map(|q| q.iter().zip(&vector).map(|(a, b)| a * b).sum())
                        .collect(),
                )
            }
        };
        for (best, &score) in matches.iter_mut().zip(scores.iter()) {
            if score > best.0 {
                *best = (score, word.clone());
            }
        }
    }
    let score = matches.iter().map(|m| m.0).sum::<f32>() / query.len() as f32;
    Ok(Alignment { score, matches })
}

fn main() -> Result<()> {
    let args = Args::parse();
    let terms = tokenize::query_words(&args.query);
    ensure!(!terms.is_empty(), "expected query words");
    let (hits, _) = search::search_paths(
        &args.query,
        vec![args.path],
        10,
        true,
        false,
        &Default::default(),
        Default::default(),
    )?;
    if hits.is_empty() {
        std::process::exit(omengrep::EXIT_NO_MATCH);
    }
    let model = PotionEmbedder::load_default()?;
    let start = Instant::now();
    // Potion uses the same encoder on both sides.
    let query = terms
        .iter()
        .map(|term| model.embed_query(term))
        .collect::<Result<Vec<_>>>()?;
    let mut cache = HashMap::new();
    let mut ranked = Vec::new();
    for (i, hit) in hits.into_iter().enumerate() {
        let words = tokenize::words(hit.1.content.as_deref().unwrap_or_default());
        let alignment = align(&query, words, &mut cache, &model)?;
        let exact = hit.1.name == args.query.trim()
            && matches!(hit.1.block_type.as_str(), "function" | "method" | "class");
        ranked.push((exact, alignment, i + 1, hit));
    }
    ranked.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.score.total_cmp(&a.1.score)));
    eprintln!(
        "Reranked {} hits in {:.1?} ({} unique words)",
        ranked.len(),
        start.elapsed(),
        cache.len()
    );
    for (_, alignment, original, hit) in ranked {
        let mut out = io::stdout().lock();
        write!(out, "\nog #{original}  word score {:.2}", alignment.score)?;
        for (term, (score, word)) in terms.iter().zip(alignment.matches) {
            write!(
                out,
                "  {term}→{} {score:.2}",
                if word.is_empty() { "—" } else { &word }
            )?;
        }
        writeln!(out)?;
        drop(out);
        output::print_results(
            vec![hit],
            OutputFormat::Default,
            false,
            3,
            Some(&args.query),
            None,
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use omengrep::model::DeterministicEmbedder;

    #[test]
    fn each_word_contributes_its_best_match_in_this_block() -> Result<()> {
        let model = DeterministicEmbedder::default();
        let query = model.embed_documents(&["store", "event"])?;
        let mut cache = HashMap::new();
        let both = align(&query, tokenize::words("storeEvent"), &mut cache, &model)?;
        assert!((both.score - 1.0).abs() < 1e-5);
        assert_eq!(both.matches[0].1, "store");
        assert_eq!(both.matches[1].1, "event");

        let one = align(&query, tokenize::words("store store"), &mut cache, &model)?;
        assert!(one.score < both.score);
        assert_eq!(cache.len(), 3);
        Ok(())
    }
}
