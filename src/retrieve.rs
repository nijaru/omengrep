//! Retrieval: BM25 (FTS5 terms) + trigram + vector exact-scan channels.
//! Lexical ranks and semantic similarity contribute independently.
//!
//! Channel details:
//! - bm25: `block_fts` OR-matches identifier-split terms so a partial
//!   term match still contributes a keyword signal.
//! - names: literal substrings and complete split identifiers.
//! - vector: exact cosine scan. Semantic queries require a
//!   complete vector store in the pinned model's space.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension};

use crate::index::{Index, VectorQuery};
use crate::scope::Scope;
use crate::search::Filters;
use crate::types::{BlockRef, SearchResult};

mod comments;

/// RRF constant (standard 60 from TREC).
const RRF_K: f32 = 60.0;

/// Channel rankings: (block_id, raw score) in rank order.
type Channel = Vec<(i64, f32)>;

/// Reciprocal rank fusion keeps unrelated score scales out of the merge.
fn fuse(channels: &[Channel], k: usize) -> Channel {
    // Stable ties follow the channel rankings, not SQLite insertion order.
    let mut positions = HashMap::new();
    let mut ranked = Channel::new();
    for channel in channels {
        for (i, &(id, _)) in channel.iter().enumerate() {
            let pos = *positions.entry(id).or_insert_with(|| {
                ranked.push((id, 0.0));
                ranked.len() - 1
            });
            ranked[pos].1 += 1.0 / (RRF_K + i as f32 + 1.0);
        }
    }
    ranked.sort_by(|a, b| b.1.total_cmp(&a.1));
    ranked.truncate(k);
    ranked
}

/// How many candidates each channel fetches before fusion (fusion needs
/// deeper pools than the final k to be meaningful).
fn fetch_k(k: usize) -> usize {
    k.saturating_mul(10).clamp(100, i64::MAX as usize)
}

/// Escape a term for an FTS5 MATCH string literal (double-quote wrapping).
fn fts_quote(term: &str) -> String {
    format!("\"{}\"", term.replace('"', "\"\""))
}

/// Retrieve the vector channel alone, in descending cosine order.
pub fn semantic(index: &Index, query: &str, k: usize) -> Result<Vec<SearchResult>> {
    if k == 0 || query.trim().is_empty() {
        return Ok(Vec::new());
    }
    let ranked = index.rank_vectors(VectorQuery::Text(query), k, |_| true)?;
    hydrate(index.catalog(), ranked)
}

/// Hybrid search over the published generation.
pub fn search(
    index: &Index,
    query: &str,
    k: usize,
    with_semantic: bool,
) -> Result<Vec<SearchResult>> {
    search_with_signal(
        index,
        query,
        k,
        with_semantic,
        &Filters::default(),
        &[Scope::All],
    )
    .map(|(r, _)| r)
}

/// Search result plus the channel-participation signal: when the lexical
/// channels come up empty, the hits are semantic neighbors rather
/// than keyword matches. The CLI surfaces this so a
/// missed identifier looks different from a ranked hit.
pub(crate) fn search_with_signal(
    index: &Index,
    query: &str,
    k: usize,
    with_semantic: bool,
    filters: &Filters,
    scopes: &[Scope<'_>],
) -> Result<(Vec<SearchResult>, bool)> {
    if k == 0 || query.trim().is_empty() {
        return Ok((Vec::new(), false));
    }
    let conn = index.catalog();
    let pool = fetch_k(k);
    let eligible = Candidates::new(conn, filters, scopes, None)?;
    if eligible.is_empty() {
        return Ok((Vec::new(), false));
    }
    let definitions = exact_definitions(conn, query.trim(), k, &eligible)?;
    if definitions.len() == k {
        return Ok((hydrate(conn, definitions)?, true));
    }
    let mut phrases: Vec<_> = crate::tokenize::lexical_phrases(query)
        .iter()
        .map(|term| fts_quote(term))
        .collect();
    // Search both spellings of word pairs without a compound dictionary.
    let words: Vec<_> = query.split_whitespace().collect();
    for pair in words.windows(2) {
        if pair
            .iter()
            .all(|w| w.len() >= 2 && w.chars().all(char::is_alphabetic))
        {
            phrases.push(fts_quote(&pair.concat()));
        }
    }
    phrases.sort_unstable();
    phrases.dedup();
    let names = name_search(conn, query, &words, pool, &eligible)?;
    let terms = bm25_search(conn, &phrases, pool, &eligible)?;
    let lexical_ids: HashSet<_> = names.iter().chain(&terms).map(|&(id, _)| id).collect();
    let lexical_matched = !definitions.is_empty() || !lexical_ids.is_empty();
    let vectors = if with_semantic {
        index.rank_vectors(VectorQuery::Text(query), pool, |id| eligible.contains(id))?
    } else {
        Vec::new()
    };
    let exact_ids: HashSet<_> = definitions.iter().map(|&(id, _)| id).collect();
    // On equal evidence, prefer a name match, then a semantic
    // neighbor over a hit that may match only one word of the query.
    let mut fused = fuse(&[names, vectors, terms], k);
    fused.retain(|(id, _)| !exact_ids.contains(id));
    let remaining = k - definitions.len();
    fused.truncate(remaining);
    let mut discovered = hydrate(conn, fused)?;
    comments::pair_documentation(conn, &mut discovered, remaining, &eligible, &lexical_ids)?;
    let mut results = hydrate(conn, definitions)?;
    results.extend(discovered);
    Ok((results, lexical_matched))
}

/// Similar-code search from a reference block: vector scan joined with
/// BM25 on the reference's own terms.
pub fn similar(
    index: &Index,
    file: &str,
    reference: &BlockRef,
    k: usize,
) -> Result<Vec<SearchResult>> {
    similar_filtered(
        index,
        (file, reference),
        k,
        true,
        &Filters::default(),
        &Scope::All,
    )
    .map(|matches| matches.hits)
}

#[derive(Default)]
pub struct SimilarMatches {
    pub hits: Vec<SearchResult>,
    /// Normalized shared terms, rarest first, before FTS quoting.
    pub terms: Vec<String>,
}

pub(crate) fn similar_filtered(
    index: &Index,
    (file, reference): (&str, &BlockRef),
    k: usize,
    with_semantic: bool,
    filters: &Filters,
    scope: &Scope<'_>,
) -> Result<SimilarMatches> {
    let conn = index.catalog();
    let (block_id, name, ref_content) =
        resolve_reference(conn, file, reference)?.with_context(|| match reference {
            BlockRef::Name(name) => format!("no indexed block named {name:?} in {file}"),
            BlockRef::Line(line) => format!("no indexed block at {file}:{line}"),
        })?;
    if k == 0 {
        return Ok(SimilarMatches::default());
    }
    let pool = fetch_k(k);
    let eligible = Candidates::new(conn, filters, std::slice::from_ref(scope), Some(block_id))?;
    if eligible.is_empty() {
        return Ok(SimilarMatches::default());
    }
    let vector_hits = if with_semantic {
        index.rank_vectors(VectorQuery::Block(block_id), pool, |id| {
            eligible.contains(id)
        })?
    } else {
        Vec::new()
    };
    // Choose shared, discriminating terms from this corpus, rather than
    // maintaining lists of programming keywords for each language.
    // With just one independent neighbor there is no third document to
    // distinguish boilerplate. Enclosing blocks repeat the seed's terms.
    conn.execute_batch(
        "CREATE VIRTUAL TABLE IF NOT EXISTS temp.og_words USING fts5vocab(main, block_fts, row)",
    )?;
    let mut stmt = conn.prepare_cached(
        "SELECT term FROM temp.og_words WHERE term IN (SELECT value FROM json_each(?1))
         AND doc > 1 AND doc < (SELECT max(?2, count(*)) FROM blocks)
         ORDER BY doc, term LIMIT 64",
    )?;
    let terms = crate::tokenize::extract_terms(&ref_content);
    let shared = stmt
        .query_map(
            rusqlite::params![
                serde_json::to_string(&terms)?,
                eligible.except.len() as i64 + 2
            ],
            |r| r.get::<_, String>(0),
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut ref_terms: Vec<_> = shared.iter().map(|term| fts_quote(term)).collect();
    // Even if it occurs in every file, the referenced symbol itself
    // is direct evidence (including a call in another language).
    ref_terms.extend(
        crate::tokenize::extract_terms(&name)
            .first()
            .map(|term| fts_quote(term)),
    );
    ref_terms.sort_unstable();
    ref_terms.dedup();
    let bm25_hits = bm25_search(conn, &ref_terms, pool, &eligible)?;

    Ok(SimilarMatches {
        hits: hydrate(conn, fuse(&[vector_hits, bm25_hits], k))?,
        terms: shared,
    })
}

/// One eligibility set for all channels. The common all-files query
/// doesn't need a catalog pass. Similarity excludes the seed's source
/// range, including nested captures, before either channel takes its limit.
struct Candidates {
    only: Option<HashSet<i64>>,
    except: Vec<i64>,
}

impl Candidates {
    fn new(
        conn: &Connection,
        filters: &Filters,
        scopes: &[Scope<'_>],
        seed: Option<i64>,
    ) -> Result<Self> {
        let all = scopes.iter().any(|scope| matches!(scope, Scope::All));
        let only =
            if all && filters.is_empty() {
                None
            } else {
                let mut ids = HashSet::new();
                let filtered = !filters.is_empty();
                for scope in if all { &[Scope::All] } else { scopes } {
                    let (sql, args) = scope.select_blocks(!filters.regexes.is_empty());
                    let mut stmt = conn.prepare_cached(&sql)?;
                    let mut rows = stmt.query(rusqlite::params_from_iter(args))?;
                    while let Some(row) = rows.next()? {
                        if filtered && !filters.matches_file(Path::new(row.get_ref(1)?.as_str()?)) {
                            continue;
                        }
                        if !filters.regexes.is_empty() {
                            let name = row.get_ref(2)?.as_str()?;
                            let content = row.get_ref(3)?.as_str()?;
                            let name = (!name.is_empty()).then_some(name);
                            if !filters.regexes.iter().all(|re| {
                                name.is_some_and(|n| re.is_match(n)) || re.is_match(content)
                            }) {
                                continue;
                            }
                        }
                        ids.insert(row.get(0)?);
                    }
                }
                Some(ids)
            };
        let except = if let Some(id) = seed {
            // Use indexed byte ranges, not lines or full AST spans: sibling
            // arrows may share a line, and a class header omits its methods.
            let mut stmt = conn.prepare_cached(
                "SELECT b.id FROM blocks AS s JOIN blocks AS b ON b.file = s.file
                 WHERE s.id = ?1 AND b.start_byte < s.end_byte AND b.end_byte > s.start_byte
                 ORDER BY b.id",
            )?;
            stmt.query_map([id], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?
        } else {
            Vec::new()
        };
        Ok(Self { only, except })
    }

    // Files tend to occupy adjacent rowids after a build. Let FTS skip
    // postings outside their span; updates and filters can leave gaps,
    // so membership is still checked before applying the result limit.
    fn fts_bounds(&self, table: &str) -> String {
        let Some(ids) = &self.only else {
            return String::new();
        };
        let (Some(lo), Some(hi)) = (ids.iter().min(), ids.iter().max()) else {
            return String::new();
        };
        format!("AND {table}.rowid BETWEEN {lo} AND {hi}")
    }

    fn unrestricted(&self) -> bool {
        self.only.is_none() && self.except.is_empty()
    }

    fn is_empty(&self) -> bool {
        self.only.as_ref().is_some_and(HashSet::is_empty)
    }

    fn contains(&self, id: i64) -> bool {
        self.except.binary_search(&id).is_err()
            && self.only.as_ref().is_none_or(|ids| ids.contains(&id))
    }
}

// --- channels ---

/// A bare identifier may name a definition exactly. Look it up separately
/// so no fuzzy shortlist can displace it. FTS narrows the rows; the name
/// comparison is case-sensitive and excludes titles, filenames and mentions.
fn exact_definitions(
    conn: &Connection,
    name: &str,
    k: usize,
    eligible: &Candidates,
) -> Result<Channel> {
    let mut chars = name.chars();
    if !chars
        .next()
        .is_some_and(|ch| ch.is_alphabetic() || ch == '_')
        || !chars.all(|ch| ch.is_alphanumeric() || ch == '_')
    {
        return Ok(Vec::new());
    }
    // Trigram MATCH cannot find names shorter than three characters.
    let table = if name.chars().take(3).count() == 3 {
        "block_trigram"
    } else {
        "block_fts"
    };
    let sql = format!(
        "SELECT b.id FROM {table} JOIN blocks AS b ON b.id = {table}.rowid
         WHERE {table} MATCH ?1 {} AND b.name = ?2
           AND b.block_type IN ('function', 'class', 'method')
         ORDER BY {table}.support, b.file, b.start_line, b.id",
        eligible.fts_bounds(table)
    );
    // Keep the exact tier intact, but do not let an alphabetically
    // earlier fixture consume the limit before a live definition.
    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query(rusqlite::params![fts_quote(name), name])?;
    let mut definitions = Vec::new();
    while definitions.len() < k
        && let Some(row) = rows.next()?
    {
        let id = row.get(0)?;
        if eligible.contains(id) {
            definitions.push((id, 1.0));
        }
    }
    Ok(definitions)
}

/// BM25 over identifier-split terms, OR-matched so partial matches rank.
fn bm25_search(
    conn: &Connection,
    phrases: &[String],
    k: usize,
    eligible: &Candidates,
) -> Result<Channel> {
    if phrases.is_empty() {
        return Ok(Vec::new());
    }
    let expr = phrases.join(" OR ");
    // File context can distinguish otherwise identical methods, but
    // matching only a filename should not return every block in it.
    // Only positive FTS5 phrases contribute to BM25. Subtract filename-only
    // hits so the eligibility check doesn't score source terms a second time
    // using a different document frequency.
    let expr = format!("({expr}) NOT (filename : ({expr}) NOT {{terms symbol}} : ({expr}))");
    fts_search(conn, "block_fts", &expr, k, eligible)
}

/// A phrase can spell a whole identifier in another order: "image resize"
/// names resizeImage, but not ImageResizeWorker. Literal name hits come
/// first, and each block gets at most one vote from this channel.
fn name_search(
    conn: &Connection,
    query: &str,
    words: &[&str],
    k: usize,
    eligible: &Candidates,
) -> Result<Channel> {
    let trimmed = query.trim();
    if trimmed.len() < 3 {
        return Ok(Vec::new());
    }
    let mut names = fts_search(conn, "block_trigram", &fts_quote(trimmed), k, eligible)?;
    if names.len() == k {
        return Ok(names);
    }
    let Some(wanted) = crate::tokenize::identifier_words(words) else {
        return Ok(names);
    };

    // Use the existing stemmed symbol postings to narrow the scan. Verify
    // the unstemmed words before limiting: "settings" is not "set".
    let terms = crate::tokenize::extract_terms(&wanted.join(" "));
    let expr = format!(
        "symbol : ({})",
        terms
            .iter()
            .map(|s| fts_quote(s))
            .collect::<Vec<_>>()
            .join(" ")
    );
    let sql = format!(
        "SELECT b.id, b.name, bm25(block_fts) AS score
         FROM block_fts JOIN blocks b ON b.id = block_fts.rowid
         WHERE block_fts MATCH ?1 {} AND b.block_type IN ('function', 'class', 'method')
         ORDER BY score, block_fts.support, b.id",
        eligible.fts_bounds("block_fts")
    );
    let literal: HashSet<_> = names.iter().map(|&(id, _)| id).collect();
    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query([expr])?;
    while names.len() < k
        && let Some(row) = rows.next()?
    {
        let id = row.get(0)?;
        if eligible.contains(id)
            && !literal.contains(&id)
            && crate::tokenize::matches_identifier(row.get_ref(1)?.as_str()?, &wanted)
        {
            names.push((id, row.get(2)?));
        }
    }
    Ok(names)
}

fn fts_search(
    conn: &Connection,
    table: &str,
    query: &str,
    k: usize,
    eligible: &Candidates,
) -> Result<Channel> {
    // For a narrow scope, let FTS5 intersect MATCH with the eligible rowids
    // before ranking. Broader filters still stream ranked hits, applying the
    // limit only after filtering. BM25 uses the same corpus in either case.
    const MAX_FTS_ROWID_PROBES: usize = 64;
    if let Some(ids) = &eligible.only
        && ids.len() <= MAX_FTS_ROWID_PROBES
    {
        let ids: Vec<_> = ids
            .iter()
            .copied()
            .filter(|id| eligible.contains(*id))
            .collect();
        let sql = format!(
            "SELECT rowid, bm25({table}) AS score FROM {table}
             WHERE {table} MATCH ?1 AND rowid IN (SELECT value FROM json_each(?2))
             ORDER BY score, support, rowid LIMIT ?3"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(
            rusqlite::params![query, serde_json::to_string(&ids)?, k as i64],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        return Ok(rows.collect::<rusqlite::Result<_>>()?);
    }
    let sql = format!(
        "SELECT rowid, bm25({table}) AS score FROM {table}
                       WHERE {table} MATCH ?1 {} ORDER BY score, support, rowid LIMIT ?2",
        eligible.fts_bounds(table)
    );
    let limit = if eligible.unrestricted() {
        k as i64
    } else {
        -1
    };
    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query(rusqlite::params![query, limit])?;
    let mut hits = Vec::new();
    while hits.len() < k
        && let Some(row) = rows.next()?
    {
        let id = row.get(0)?;
        if eligible.contains(id) {
            hits.push((id, row.get(1)?));
        }
    }
    Ok(hits)
}

// --- hydration ---

/// Materialize ranked block ids as SearchResults with fused scores.
fn hydrate(conn: &rusqlite::Connection, ranked: Vec<(i64, f32)>) -> Result<Vec<SearchResult>> {
    if ranked.is_empty() {
        return Ok(Vec::new());
    }
    let mut results = Vec::with_capacity(ranked.len());
    let mut stmt = conn.prepare(
        "SELECT file, block_type, name, start_line, end_line, content
                                 FROM blocks WHERE id = ?1",
    )?;
    for (block_id, fused) in ranked {
        let row = stmt.query_row([block_id], |row| {
            Ok(SearchResult {
                file: row.get(0)?,
                block_type: row.get(1)?,
                name: row.get(2)?,
                line: row.get::<_, i64>(3)? as usize + 1,
                end_line: row.get::<_, i64>(4)? as usize + 1,
                content: Some(row.get(5)?),
                score: fused,
                block_id,
            })
        });
        results.push(row?);
    }
    Ok(results)
}

// --- similar-search helpers ---

/// Resolve a reference to (block_id, indexed name, content).
fn resolve_reference(
    conn: &rusqlite::Connection,
    file: &str,
    reference: &BlockRef,
) -> Result<Option<(i64, String, String)>> {
    let read = |r: &rusqlite::Row<'_>| Ok((r.get(0)?, r.get(1)?, r.get(2)?));
    let row = match reference {
        BlockRef::Name(name) => {
            let mut stmt = conn.prepare(
                "SELECT id, start_line + 1 FROM blocks WHERE file = ?1 AND name = ?2
                 ORDER BY start_line, id",
            )?;
            let matches = stmt
                .query_map([file, name], |r| {
                    Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let Some(&(id, line)) = matches.first() else {
                return Ok(None);
            };
            if matches.len() > 1 {
                let mut lines: Vec<_> = matches.into_iter().map(|(_, n)| n).collect();
                lines.dedup();
                if lines.len() == 1 {
                    anyhow::bail!("ambiguous block {name:?}: multiple matches on line {line}");
                }
                // The catalog path is index-relative, not necessarily usable
                // from the caller's directory. Suggest only the selector.
                let choices = lines.iter().map(|n| format!(":{n}")).collect::<Vec<_>>();
                anyhow::bail!(
                    "ambiguous block {name:?}; use a line reference instead ({})",
                    choices.join(", ")
                );
            }
            conn.query_row(
                "SELECT id, name, content FROM blocks WHERE id = ?1",
                [id],
                read,
            )
        }
        BlockRef::Line(line) => {
            let Ok(zero_based) = i64::try_from(line.get() - 1) else {
                return Ok(None);
            };
            conn.query_row(
                "SELECT id, name, content FROM blocks
                 WHERE file = ?1 AND start_line <= ?2 AND end_line >= ?2
                 ORDER BY (block_type = 'file'), (end_line - start_line), id LIMIT 1",
                rusqlite::params![file, zero_based],
                read,
            )
        }
    };
    Ok(row.optional()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn candidates_restrict_scope_and_apply_filters() -> Result<()> {
        let conn = Connection::open_in_memory()?;
        crate::catalog::init_schema(&conn)?;
        let base = Path::new("D_%ir");
        let target = base.join("a.rs");
        let paths = [
            (target.clone(), "needle", ""),
            (base.join("nested").join("b.rs"), "other", "needle"),
            (Path::new("d_%ir").join("a.rs"), "needle", ""),
            (Path::new("D_%ir-extra").join("a.rs"), "needle", ""),
            (base.join("skip.rs"), "needle", ""),
            (base.join("c.md"), "needle", ""),
            (base.join("d.rs"), "other", ""),
            (base.join("A.rs"), "needle", ""),
            (Path::new("D_Xir").join("a.rs"), "needle", ""),
        ];
        for (i, (path, name, content)) in paths.iter().enumerate() {
            let path = path.to_str().unwrap();
            conn.execute("INSERT INTO files VALUES (?1, 0, 0, 0, '')", [path])?;
            conn.execute(
                "INSERT INTO blocks VALUES (?1, 0, 1, ?2, 'function', ?3, 0, 0, ?4, 1)",
                rusqlite::params![i as i64 + 1, path, name, content],
            )?;
        }
        let filters = Filters::new(Some("rs"), &["skip.rs".into()], false, &["needle".into()])?;
        let directory = Scope::Directory(base.to_str().unwrap());
        let candidates = Candidates::new(&conn, &filters, &[directory], Some(8))?;
        let ids: Vec<_> = (1..=paths.len() as i64)
            .filter(|&id| candidates.contains(id))
            .collect();
        assert_eq!(ids, [1, 2]);

        let file = Scope::File(target.to_str().unwrap());
        let candidates = Candidates::new(&conn, &Filters::default(), &[file], None)?;
        assert_eq!(candidates.only, Some(HashSet::from([1])));
        let candidates = Candidates::new(&conn, &filters, &[Scope::All], None)?;
        assert_eq!(candidates.only, Some(HashSet::from([1, 2, 3, 4, 8, 9])));
        Ok(())
    }

    #[test]
    fn filename_gate_preserves_single_pass_bm25_scores() -> Result<()> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(
            "CREATE VIRTUAL TABLE block_fts USING fts5(support UNINDEXED, terms, symbol, filename);
             INSERT INTO block_fts VALUES
               (0, 'read', 'load', 'journal'),
               (0, 'read journal', 'load', 'other'),
               (0, 'write', 'save', 'journal'),
               (0, 'write', 'read', 'other');",
        )?;
        let all = Candidates {
            only: None,
            except: vec![],
        };
        let phrases = [fts_quote("read"), fts_quote("journal")];
        let mut expected = fts_search(&conn, "block_fts", &phrases.join(" OR "), 4, &all)?;
        assert_eq!(expected.len(), 4);
        expected.retain(|&(id, _)| id != 3);
        assert_eq!(bm25_search(&conn, &phrases, 4, &all)?, expected);
        Ok(())
    }

    #[test]
    fn narrow_fts_search_keeps_corpus_scores_and_filters_before_limit() -> Result<()> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(
            "CREATE VIRTUAL TABLE terms USING fts5(text, support UNINDEXED);
             INSERT INTO terms(text) VALUES ('needle needle needle'), ('needle'),
                                      ('needle'), ('unrelated');",
        )?;
        let all = fts_search(
            &conn,
            "terms",
            "needle",
            3,
            &Candidates {
                only: None,
                except: vec![],
            },
        )?;
        assert_eq!(all.iter().map(|hit| hit.0).collect::<Vec<_>>(), [1, 2, 3]);
        let scoped = fts_search(
            &conn,
            "terms",
            "needle",
            1,
            &Candidates {
                only: Some(HashSet::from([2, 3, 4])),
                except: vec![2],
            },
        )?;
        assert_eq!(scoped, all[2..]);

        // Above the individual-probe cutoff, a hole inside the span must
        // not consume the limit, even when it outranks every eligible row.
        let broad = Candidates {
            only: Some((2..=80).filter(|&id| id != 3).collect()),
            except: vec![],
        };
        conn.execute("INSERT INTO terms(rowid, text) VALUES (5, 'needle')", [])?;
        let complete = fts_search(
            &conn,
            "terms",
            "needle",
            4,
            &Candidates {
                only: None,
                except: vec![],
            },
        )?;
        let hits = fts_search(&conn, "terms", "needle", 2, &broad)?;
        assert_eq!(hits, [complete[1], complete[3]]);
        Ok(())
    }

    #[test]
    fn fusion_combines_signals_before_limiting() {
        let hits = fuse(&[vec![(1, 0.9), (2, 0.8)], vec![(3, 0.8), (2, 0.7)]], 1);
        assert_eq!(hits, [(2, 2.0 / (RRF_K + 2.0))]);
    }

    #[test]
    fn equal_fusion_scores_follow_channel_priority_before_limiting() {
        for (first, second) in [(1, 9), (9, 1)] {
            let hits = fuse(&[vec![(first, 0.4)], vec![(second, 0.9)]], 1);
            assert_eq!(hits, [(first, 1.0 / (RRF_K + 1.0))]);
            let tied = fuse(
                &[
                    vec![(first, 0.4), (second, 0.3)],
                    vec![(second, 0.9), (first, 0.8)],
                ],
                2,
            );
            assert_eq!(tied[0].1, tied[1].1);
            assert_eq!(tied[0].0, first);
        }
    }

    #[test]
    fn rrf_basic_ordering() {
        let bm25: Channel = vec![(1, 1.0), (2, 0.9), (3, 0.8)];
        let vec_: Channel = vec![(2, 0.99), (4, 0.5), (1, 0.4)];
        let fused = fuse(&[bm25, vec_], 10);
        // Block 2 appears high in both channels -> tops RRF.
        assert_eq!(fused[0].0, 2);
        // All four blocks represented.
        assert_eq!(fused.len(), 4);
    }

    #[test]
    fn rrf_truncates_to_k() {
        let a: Channel = (1..=100).map(|i| (i, 1.0)).collect();
        let fused = fuse(&[a], 5);
        assert_eq!(fused.len(), 5);
    }

    #[test]
    fn rrf_empty_channels() {
        let fused = fuse(&[], 10);
        assert!(fused.is_empty());
    }
}
