//! Keep the ordinary lead and promote one word-level winner from the first ten hits:
//! `cargo run --release --example words -- "why do some emoji take up two columns" ./src`
//!
//! This checkout-only experiment uses the normal search cache. It loads a
//! separate Potion scorer and keeps word matches only for this invocation.
//! Scores are mean best positive word cosines, not probabilities. Long blocks
//! have more chances to match. No additional threshold or stored vectors.
//! The # numbers are original ranks. A query with an exact definition keeps
//! its original order, as does a search where both scorers prefer the lead.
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

struct Candidate {
    original: usize,
    hit: search::LocatedHit,
    alignment: Alignment,
}

// Treat adjacent documentation and its definition as one result for moves.
fn paired(left: &Candidate, right: &Candidate) -> bool {
    let (root, a) = &left.hit;
    let (other, b) = &right.hit;
    root == other
        && a.file == b.file
        && a.block_type == "file"
        && a.end_line + 1 == b.line
        && matches!(b.block_type.as_str(), "function" | "method" | "class")
}

fn promote(hits: &mut [Candidate], query: &str) {
    let mut groups = hits.chunk_by(paired);
    let Some(lead) = groups.next() else { return };
    let first = &lead[0].hit.1;
    if first.name == query.trim()
        && matches!(first.block_type.as_str(), "function" | "method" | "class")
    {
        return;
    }

    // Score a pair by its stronger member. Keep the first maximum so a
    // tie never displaces an earlier hit. The original ranks are one-based.
    let score = |group: &[Candidate]| {
        group
            .iter()
            .map(|hit| hit.alignment.score)
            .fold(0.0, f32::max)
    };
    let mut winner = lead;
    for group in groups {
        if score(group) > score(winner) {
            winner = group;
        }
    }
    let start = winner[0].original - 1;
    if start > lead.len() {
        let after_lead = lead.len();
        let count = winner.len();
        hits[after_lead..start + count].rotate_right(count);
    }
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
        ranked.push(Candidate {
            original: i + 1,
            hit,
            alignment,
        });
    }
    promote(&mut ranked, &args.query);
    eprintln!(
        "Reranked {} hits in {:.1?} ({} unique words)",
        ranked.len(),
        start.elapsed(),
        cache.len()
    );
    for Candidate {
        alignment,
        original,
        hit,
    } in ranked
    {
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
            output::Preview::Query(&args.query),
            None,
            &[],
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use omengrep::model::DeterministicEmbedder;

    fn candidate(original: usize, kind: &str, score: f32) -> Candidate {
        let hit = serde_json::from_value(serde_json::json!({
            "file": "source.rs", "type": kind, "name": "item",
            "line": original, "end_line": original, "score": 0.0
        }))
        .unwrap();
        Candidate {
            original,
            hit: (PathBuf::new(), hit),
            alignment: Alignment {
                score,
                matches: vec![],
            },
        }
    }

    #[test]
    fn only_the_winning_group_moves_and_the_leading_pair_stays_intact() {
        let mut hits = [
            candidate(1, "file", 0.1),
            candidate(2, "function", 0.2),
            candidate(3, "method", 0.3),
            candidate(4, "file", 0.1),
            candidate(5, "class", 0.8),
            candidate(6, "function", 0.8),
        ];
        promote(&mut hits, "query");
        assert_eq!(hits.map(|h| h.original), [1, 2, 4, 5, 3, 6]);
    }

    #[test]
    fn exact_leads_and_shared_winners_keep_the_original_order() {
        for (query, score) in [("item", 0.2), ("query", 0.9)] {
            let mut hits = [
                candidate(1, "function", score),
                candidate(2, "function", 0.1),
                candidate(3, "method", 0.9),
            ];
            promote(&mut hits, query);
            assert_eq!(hits.map(|h| h.original), [1, 2, 3]);
        }
    }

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
