use std::collections::{HashMap, HashSet};

use crate::synonyms::NameMatch;
use crate::tokenize;
use crate::types::SearchResult;

/// Apply code-aware ranking boosts to search results.
///
/// Boosts:
/// - Exact name match: 2.5x (code queries only)
/// - Term overlap: +30% per matching term (code queries only, camelCase/snake_case aware)
/// - Content match: up to 2x for NL queries (query terms in block content)
/// - Type match: 1.5x if query mentions the type (e.g., "class", "function")
/// - Type hierarchy: function 1.3x, class 1.2x (fallback if no type in query)
/// - File path relevance: 1.15x (code queries only)
/// - Max total boost capped at 4x
///
/// Prefer working implementations over supporting test and fixture
/// material unless the query asks for it. Never exclude a candidate.
pub(crate) fn boost_results(
    results: &mut [SearchResult],
    terms: &crate::synonyms::QueryTerms<'_>,
    semantic: &HashMap<i64, f32>,
) {
    let query = terms.semantic.as_ref();
    if results.is_empty() || query.is_empty() {
        return;
    }

    let query_terms = tokenize::extract_terms(query);
    let query_set: HashSet<&str> = query_terms
        .iter()
        .filter(|t| t.len() >= 3 || SHORT_WHITELIST.contains(&t.as_str()))
        .map(|s| s.as_str())
        .collect();

    let is_code_query = looks_like_code_query(query);
    // Give each concept a single vote, regardless of how many forms or
    // aliases match. A literal owns its spelling even if it is also an
    // alias for another concept. QueryTerms bounds tasks at 24 words.
    let mut concepts = HashMap::new();
    let mut count = 0;
    for forms in terms.forms().filter(|g| !crate::synonyms::is_filler(&g[0])) {
        let bit = 1u32 << count;
        concepts.insert(forms[0].as_str(), bit);
        for alias in &forms[1..] {
            concepts.entry(alias.as_str()).or_insert(bit);
        }
        count += 1;
    }
    // In a task like "lock task directory", the leading action may
    // name the implementation. Don't reward arbitrary shared words.
    let action = query
        .split_whitespace()
        .next()
        .filter(|word| !is_code_query && query_set.len() > 1 && word.len() >= 4);

    let query_wants_class = query_set
        .iter()
        .any(|t| matches!(*t, "class" | "struct" | "type"));
    let query_wants_func = query_set
        .iter()
        .any(|t| matches!(*t, "function" | "func" | "fn" | "method" | "def"));

    let wants_support = query_set.iter().any(|term| {
        matches!(
            *term,
            "test"
                | "tests"
                | "testing"
                | "fixture"
                | "fixtures"
                | "mock"
                | "mocks"
                | "spec"
                | "specs"
                | "benchmark"
                | "benchmarks"
                | "bench"
                | "snapshot"
                | "snapshots"
        )
    });
    for r in results.iter_mut() {
        let mut boost: f64 = 1.0;
        let block_type = r.block_type.to_lowercase();

        // 1. Name and term matching (code queries only)
        if is_code_query {
            let name_lower = r.name.to_lowercase();
            let name_terms = tokenize::extract_terms(&r.name);
            let name_set: HashSet<&str> = name_terms.iter().map(|s| s.as_str()).collect();

            if !name_lower.is_empty() && query_set.contains(name_lower.as_str()) {
                boost *= 2.5;
            } else {
                let overlap = query_set.intersection(&name_set).count();
                if overlap > 0 {
                    boost *= 1.0 + (0.3 * overlap as f64);
                }
            }
        }

        if matches!(block_type.as_str(), "function" | "method")
            && action.is_some_and(|word| r.name.eq_ignore_ascii_case(word))
        {
            boost *= 1.15;
        }

        // 2. Content match (NL queries only)
        // Count how many query terms appear in the block content. Functions whose body/docstring
        // contains most query terms are likely the semantically correct result.
        if !is_code_query
            && !query_set.is_empty()
            && let Some(content) = &r.content
        {
            if count >= 2 {
                let matched = tokenize::extract_terms(content)
                    .iter()
                    .filter_map(|word| concepts.get(word.as_str()))
                    .fold(0u32, |mask, bit| mask | bit);
                boost *= 1.0 + matched.count_ones() as f64 / count as f64;
            } else {
                let content_lower = content.to_lowercase();
                let matching = query_set
                    .iter()
                    .filter(|&&t| content_lower.contains(t))
                    .count();
                boost *= 1.0 + matching as f64 / query_set.len() as f64;
            }
        }

        // 3. Type boost
        let type_matches_query = (query_wants_class
            && matches!(block_type.as_str(), "class" | "struct"))
            || (query_wants_func && matches!(block_type.as_str(), "function" | "method"));

        if type_matches_query {
            boost *= 1.5;
        } else if !query_wants_class && !query_wants_func {
            boost *= match block_type.as_str() {
                "function" | "method" => 1.3,
                "class" | "struct" => 1.2,
                "interface" | "type" | "trait" | "enum" => 1.1,
                _ => 1.0,
            };
        }

        // 4. File path relevance (code queries only)
        if is_code_query {
            let file_path = r.file.to_lowercase();
            if query_set
                .iter()
                .any(|t| t.len() >= 3 && file_path.contains(*t))
            {
                boost *= 1.15;
            }
        }

        if !is_code_query && matches!(block_type.as_str(), "function" | "method" | "class") {
            boost *= match terms.name_match(&r.name) {
                NameMatch::Full => 2.5,
                NameMatch::Qualified => 1.5,
                NameMatch::None => 1.0,
            };
        }
        // A filename can identify the subsystem even when individual
        // methods have generic names. A single word must match literally.
        if !is_code_query
            && terms.is_task()
            && let Some(stem) = std::path::Path::new(&r.file)
                .file_stem()
                .and_then(|s| s.to_str())
        {
            if terms.name_match(stem) == NameMatch::Full {
                boost *= 1.25;
            } else if count >= 2
                && !crate::synonyms::is_filler(stem)
                && query_set.contains(stem.to_ascii_lowercase().as_str())
            {
                boost *= 1.15;
            }
        }
        // File preferences apply to both signals; lexical evidence must
        // not multiply semantic similarity (or vice versa).
        let support = if wants_support {
            1.0
        } else {
            support_weight(&r.file)
        };
        r.score *= (boost.min(4.0) * support) as f32;
        if let Some(score) = semantic.get(&r.block_id) {
            r.score += score * support as f32;
        }
    }

    results.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
}

pub(crate) fn support_weight(path: &str) -> f64 {
    let lower = path.to_ascii_lowercase();
    let mut parts = lower.split(['/', '\\']);
    if parts.clone().any(|p| {
        matches!(
            p,
            "fixtures" | "fixture" | "__fixtures__" | "testdata" | "__snapshots__"
        )
    }) {
        return 0.45;
    }
    if parts
        .clone()
        .any(|p| matches!(p, "tests" | "test" | "__tests__" | "spec" | "specs"))
        || parts.next_back().is_some_and(|p| {
            p.starts_with("test_")
                || p.contains(".test.")
                || p.contains(".spec.")
                || p.contains("_test.")
        })
    {
        return 0.72;
    }
    1.0
}

/// Returns true if the query looks like a code identifier (camelCase or snake_case).
/// NL queries ("parse HTTP headers") return false — they contain no identifier patterns.
fn looks_like_code_query(query: &str) -> bool {
    if query.contains('_') {
        return true;
    }
    let bytes = query.as_bytes();
    for i in 1..bytes.len() {
        if bytes[i - 1].is_ascii_lowercase() && bytes[i].is_ascii_uppercase() {
            return true;
        }
    }
    false
}

const SHORT_WHITELIST: &[&str] = &[
    "db", "fs", "io", "ui", "id", "ok", "fn", "rx", "tx", "api", "vm", "os", "gc", "ip", "sql",
    "cli", "tls", "rpc",
];
