//! Retrieval: BM25 (FTS5 terms) + trigram + vector exact-scan channels,
//! fused with RRF, then code-aware boosts within the shortlist.
//!
//! Channel details:
//! - bm25: `block_fts` OR-matches identifier-split terms so a partial
//!   term match still contributes a keyword signal.
//! - trigram: `block_trigram` MATCH for substring identifier hits.
//! - vector: exact cosine scan joined by rank. Semantic queries require a
//!   complete vector store in the pinned model's space.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension};

use crate::index::Index;
use crate::scope::Scope;
use crate::search::Filters;
use crate::types::{BlockRef, MatchTier, SearchResult};

/// RRF constant (standard 60 from TREC).
const RRF_K: f32 = 60.0;

/// Channel rankings: (block_id, raw score) in rank order.
type Channel = Vec<(i64, f32)>;

/// Fuse channel rankings with Reciprocal Rank Fusion.
///
/// RRF is rank-based: raw scores only order within a channel; weights
/// scale channel influence. Returns top-k (block_id, fused_score).
fn rrf_fuse(channels: &[(f32, Channel)], k: usize) -> Vec<(i64, f32)> {
    let mut fused: HashMap<i64, f32> = HashMap::new();
    for (weight, ranking) in channels {
        for (rank_idx, (block_id, _)) in ranking.iter().enumerate() {
            let rank = rank_idx as f32 + 1.0;
            *fused.entry(*block_id).or_insert(0.0) += weight / (RRF_K + rank);
        }
    }
    let mut out: Vec<(i64, f32)> = fused.into_iter().collect();
    out.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    out.truncate(k);
    out
}

/// How many candidates each channel fetches before fusion (fusion needs
/// deeper pools than the final k to be meaningful).
fn fetch_k(k: usize) -> usize {
    k.saturating_mul(10).clamp(50, i64::MAX as usize)
}

/// Escape a term for an FTS5 MATCH string literal (double-quote wrapping).
fn fts_quote(term: &str) -> String {
    format!("\"{}\"", term.replace('"', "\"\""))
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
        &Scope::All,
    )
    .map(|(r, _)| r)
}

/// Search result plus the channel-participation signal: when the lexical
/// channels (BM25 + trigram) come up empty, hits are semantic-only noise
/// candidates rather than keyword matches. The CLI surfaces this so a
/// missed identifier looks different from a ranked hit.
pub(crate) fn search_with_signal(
    index: &Index,
    query: &str,
    k: usize,
    with_semantic: bool,
    filters: &Filters,
    scope: &Scope<'_>,
) -> Result<(Vec<SearchResult>, bool)> {
    if k == 0 || query.trim().is_empty() {
        return Ok((Vec::new(), false));
    }
    let conn = index.catalog();
    let pool = fetch_k(k).max(100);
    let eligible = Candidates::new(conn, filters, scope, None)?;
    if eligible.is_empty() {
        return Ok((Vec::new(), false));
    }
    let definitions = exact_definitions(conn, query.trim(), k, &eligible)?;
    if definitions.len() == k {
        return Ok((hydrate(conn, definitions, |_| MatchTier::Exact)?, true));
    }
    let terms = crate::synonyms::QueryTerms::new(query);
    // A compound symbol can match every concept but fall outside the
    // first page of RRF results when it uses different vocabulary.
    let shortlist = k.max(if terms.is_task() { 64 } else { 32 });
    let bm25_hits = bm25_search(conn, &terms.text, pool, &eligible)?;
    let trigram_hits = trigram_search(conn, query, pool, &eligible)?;
    let vector_hits = if with_semantic {
        index.rank_vectors(query, pool, |id| eligible.contains(id))?
    } else {
        Vec::new()
    };

    let lexical_matched =
        !definitions.is_empty() || !bm25_hits.is_empty() || !trigram_hits.is_empty();

    let channels: Vec<(f32, Channel)> =
        vec![(1.0, bm25_hits), (0.7, trigram_hits), (1.0, vector_hits)];
    let mut fused = rrf_fuse(&channels, shortlist);
    if !definitions.is_empty() {
        let exact_ids: HashSet<_> = definitions.iter().map(|&(id, _)| id).collect();
        fused.retain(|(id, _)| !exact_ids.contains(id));
    }

    let lexical_ids: HashSet<_> = channels[..2]
        .iter()
        .flat_map(|(_, hits)| hits.iter().map(|&(id, _)| id))
        .collect();
    let mut discovered = hydrate(conn, fused, |id| {
        if lexical_ids.contains(&id) {
            MatchTier::Lexical
        } else {
            MatchTier::Semantic
        }
    })?;
    crate::boost::boost_results(&mut discovered, &terms);
    discovered.truncate(k - definitions.len());
    let mut results = hydrate(conn, definitions, |_| MatchTier::Exact)?;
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
}

pub(crate) fn similar_filtered(
    index: &Index,
    (file, reference): (&str, &BlockRef),
    k: usize,
    with_semantic: bool,
    filters: &Filters,
    scope: &Scope<'_>,
) -> Result<Vec<SearchResult>> {
    let conn = index.catalog();
    let (block_id, ref_name, ref_content) = resolve_reference(conn, file, reference)?
        .with_context(|| match reference {
            BlockRef::Name(name) => format!("no indexed block named {name:?} in {file}"),
            BlockRef::Line(line) => format!("no indexed block at {file}:{line}"),
        })?;
    if k == 0 {
        return Ok(Vec::new());
    }
    let pool = fetch_k(k);
    let eligible = Candidates::new(conn, filters, scope, Some(block_id))?;
    if eligible.is_empty() {
        return Ok(Vec::new());
    }
    let vector_hits = if with_semantic {
        index.rank_vectors(&ref_content, pool, |id| eligible.contains(id))?
    } else {
        Vec::new()
    };
    let ref_terms = crate::tokenize::similarity_terms(&ref_content);
    let bm25_hits = bm25_search(conn, &ref_terms, pool, &eligible)?;

    let fused = rrf_fuse(&[(1.0, vector_hits), (0.5, bm25_hits)], k);
    let mut results = hydrate(conn, fused, |_| MatchTier::Semantic)?;
    crate::boost::boost_results(&mut results, &crate::synonyms::QueryTerms::new(&ref_name));
    Ok(results)
}

/// One eligibility set for all channels. The common all-files query
/// doesn't need a catalog pass; a similar-code query excludes its seed
/// by rowid (several different blocks can share a start line).
struct Candidates {
    only: Option<HashSet<i64>>,
    except: Option<i64>,
}

impl Candidates {
    fn new(
        conn: &Connection,
        filters: &Filters,
        scope: &Scope<'_>,
        except: Option<i64>,
    ) -> Result<Self> {
        let only = if matches!(scope, Scope::All) && filters.is_empty() {
            None
        } else {
            let content = if filters.regex.is_some() {
                "content"
            } else {
                "NULL"
            };
            let projection = format!("id, file, name, {content}");
            let (sql, args) = scope.select(&projection, "blocks", "file", "");
            let mut ids = HashSet::new();
            let mut stmt = conn.prepare(&sql)?;
            let mut rows = stmt.query(rusqlite::params_from_iter(args))?;
            while let Some(row) = rows.next()? {
                let file = Path::new(row.get_ref(1)?.as_str()?);
                if !filters.matches_file(file) {
                    continue;
                }
                if let Some(regex) = &filters.regex
                    && !regex.is_match(row.get_ref(2)?.as_str()?)
                    && !regex.is_match(row.get_ref(3)?.as_str()?)
                {
                    continue;
                }
                ids.insert(row.get(0)?);
            }
            Some(ids)
        };
        Ok(Self { only, except })
    }

    fn unrestricted(&self) -> bool {
        self.only.is_none() && self.except.is_none()
    }

    fn is_empty(&self) -> bool {
        self.only.as_ref().is_some_and(HashSet::is_empty)
    }

    fn contains(&self, id: i64) -> bool {
        self.except != Some(id) && self.only.as_ref().is_none_or(|ids| ids.contains(&id))
    }
}

// --- channels ---

/// A bare identifier may name a definition exactly. Look it up separately
/// so no fuzzy shortlist can displace it. FTS narrows the rows; the name
/// comparison is case-sensitive and excludes titles, filenames and mentions.
/// Consider only local inline links already present in the scoped snapshot.
/// Never open a path or URL from document content.
fn linked_excerpt(
    conn: &Connection,
    hit: &SearchResult,
    terms: &[String],
    eligible: &Candidates,
) -> Result<Option<SearchResult>> {
    use std::path::Component;
    use std::sync::LazyLock;
    static INLINE: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"\[[^\]\n]+\]\(([^\s()#]*)(?:#([^\s()]*))?\)").unwrap()
    });
    let Some(content) = &hit.content else {
        return Ok(None);
    };
    let mut stmt =
        conn.prepare_cached("SELECT id, name, content, start_byte FROM blocks WHERE file=?1 ORDER BY start_byte LIMIT 256")?;
    'link: for capture in INLINE.captures_iter(content).take(8) {
        let target = &capture[1];
        if target.contains(':') {
            continue;
        }
        let mut file = Path::new(&hit.file)
            .parent()
            .unwrap_or(Path::new(""))
            .to_owned();
        if target.is_empty() {
            file = Path::new(&hit.file).to_owned();
        }
        for component in Path::new(target).components() {
            match component {
                Component::Normal(part) => file.push(part),
                Component::CurDir => {}
                Component::ParentDir if file.pop() => {}
                _ => continue 'link,
            }
        }
        let Some(file) = file.to_str() else { continue };
        let fragment = capture
            .get(2)
            .map(|m| m.as_str().to_lowercase())
            .filter(|s| !s.is_empty());
        if file == hit.file && fragment.is_none() {
            continue;
        }
        let mut rows = stmt.query([file])?;
        let mut best = None;
        while let Some(row) = rows.next()? {
            let id = row.get(0)?;
            if !eligible.contains(id)
                || (file == hit.file && hit.start_byte == Some(row.get::<_, i64>(3)? as usize))
            {
                continue;
            }
            let name: String = row.get(1)?;
            let anchor = fragment.as_ref().is_some_and(|f| {
                let slug: String = name
                    .to_lowercase()
                    .chars()
                    .filter(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | ' '))
                    .collect();
                slug.replace(' ', "-") == *f
            });
            let content: String = row.get(2)?;
            let relevance = crate::tokenize::extract_terms(&content)
                .iter()
                .filter(|t| terms.contains(t))
                .count();
            let key = (anchor, relevance);
            if best.is_none_or(|(prev, _)| key > prev) {
                best = Some((key, id));
            }
        }
        if let Some((_, id)) = best {
            return Ok(hydrate(conn, vec![(id, hit.score * 0.8)], |_| MatchTier::Lexical)?.pop());
        }
    }
    Ok(None)
}

/// Follow one hop from independent seeds. Never imply a resolved binding:
/// ambiguous names and calls unrelated to the query stay out of the expansion.
pub(crate) fn expand(
    index: &Index,
    query: &str,
    hits: &mut Vec<SearchResult>,
    filters: &Filters,
    scope: &Scope<'_>,
) -> Result<()> {
    let conn = index.catalog();
    let eligible = Candidates::new(conn, filters, scope, None)?;
    let terms = crate::tokenize::extract_terms(query);
    let mut seen = HashSet::new();
    let mut related = Vec::new();
    let mut stmt = conn.prepare_cached(
        "SELECT name FROM relations WHERE file=?1 AND kind IN ('call','import')
         AND start_byte >= ?2 AND start_byte < ?3 ORDER BY start_byte LIMIT 64",
    )?;
    for hit in hits
        .iter()
        .filter(|h| h.tier != MatchTier::Semantic)
        .take(4)
    {
        if matches!(hit.block_type.as_str(), "section" | "text") {
            if let Some(linked) = linked_excerpt(conn, hit, &terms, &eligible)? {
                related.push(linked);
            }
            continue;
        }
        let Some(start) = hit.start_byte else {
            continue;
        };
        let names = stmt.query_map(
            rusqlite::params![
                hit.file,
                start as i64,
                (start + hit.content.as_deref().unwrap_or_default().len()) as i64
            ],
            |row| row.get::<_, String>(0),
        )?;
        // Check query-named calls first, even when the function starts
        // with several unrelated setup calls. Keep the lookup bound.
        let mut names = names.collect::<rusqlite::Result<Vec<_>>>()?;
        let overlap = |name: &str| {
            crate::tokenize::extract_terms(name)
                .iter()
                .filter(|term| terms.contains(term))
                .count()
        };
        names.sort_by_cached_key(|name| {
            std::cmp::Reverse((terms.contains(&name.to_lowercase()), overlap(name)))
        });
        for name in names {
            if seen.len() >= 16 {
                break;
            }
            if name.len() < 3 || !seen.insert(name.clone()) {
                continue;
            }
            let defs = exact_definitions(conn, &name, 2, &eligible)?;
            if let [(id, _)] = defs.as_slice() {
                let mut candidates =
                    hydrate(conn, vec![(*id, hit.score * 0.8)], |_| MatchTier::Lexical)?;
                if let Some(def) = candidates.pop()
                    && (overlap(&name) > 0
                        || def.content.as_deref().is_some_and(|s| overlap(s) > 0))
                {
                    related.push(def);
                    break;
                }
            }
        }
    }
    for (i, def) in related.into_iter().enumerate() {
        let at = (2 + i * 2).min(hits.len());
        if let Some(pos) = hits
            .iter()
            .position(|h| h.file == def.file && h.start_byte == def.start_byte)
        {
            if hits[pos].tier == MatchTier::Exact
                || (pos <= at && hits[pos].tier != MatchTier::Semantic)
            {
                continue;
            }
            hits.remove(pos);
        }
        hits.insert(at.min(hits.len()), def);
    }
    Ok(())
}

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
        "SELECT b.id, b.file FROM {table} JOIN blocks AS b ON b.id = {table}.rowid
         WHERE {table} MATCH ?1 AND b.name = ?2
           AND b.block_type IN ('function', 'class', 'method')
         ORDER BY b.file, b.start_line, b.id"
    );
    // Keep the exact tier intact, but do not let an alphabetically
    // earlier fixture consume the limit before a live definition.
    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query(rusqlite::params![fts_quote(name), name])?;
    let mut definitions = Vec::new();
    let mut supporting = Vec::new();
    while definitions.len() < k
        && let Some(row) = rows.next()?
    {
        let id = row.get(0)?;
        if !eligible.contains(id) {
            continue;
        }
        let file: String = row.get(1)?;
        if crate::boost::support_weight(&file) < 1.0 {
            if supporting.len() < k {
                supporting.push((id, 1.0));
            }
        } else {
            definitions.push((id, 1.0));
        }
    }
    definitions.extend(supporting.into_iter().take(k - definitions.len()));
    Ok(definitions)
}

/// BM25 over identifier-split terms, OR-matched so partial matches rank.
fn bm25_search(conn: &Connection, terms: &str, k: usize, eligible: &Candidates) -> Result<Channel> {
    let split: Vec<&str> = terms.split_whitespace().collect();
    if split.is_empty() {
        return Ok(Vec::new());
    }
    let match_expr = split
        .iter()
        .map(|t| fts_quote(t))
        .collect::<Vec<_>>()
        .join(" OR ");

    fts_search(conn, "block_fts", &match_expr, k, eligible)
}

/// Trigram substring channel over block names.
fn trigram_search(
    conn: &Connection,
    query: &str,
    k: usize,
    eligible: &Candidates,
) -> Result<Channel> {
    let trimmed = query.trim();
    if trimmed.len() < 3 {
        return Ok(Vec::new());
    }
    fts_search(conn, "block_trigram", &fts_quote(trimmed), k, eligible)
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
            .filter(|id| Some(*id) != eligible.except)
            .collect();
        let sql = format!(
            "SELECT rowid, bm25({table}) AS score FROM {table}
             WHERE {table} MATCH ?1 AND rowid IN (SELECT value FROM json_each(?2))
             ORDER BY score, rowid LIMIT ?3"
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
                       WHERE {table} MATCH ?1 ORDER BY score, rowid LIMIT ?2"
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
fn hydrate(
    conn: &rusqlite::Connection,
    ranked: Vec<(i64, f32)>,
    tier: impl Fn(i64) -> MatchTier,
) -> Result<Vec<SearchResult>> {
    if ranked.is_empty() {
        return Ok(Vec::new());
    }
    let mut results = Vec::with_capacity(ranked.len());
    let mut stmt = conn.prepare(
        "SELECT file, block_type, name, start_line, end_line, content, start_byte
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
                tier: tier(block_id),
                start_byte: Some(row.get::<_, i64>(6)? as usize),
            })
        });
        results.push(row?);
    }
    Ok(results)
}

// --- similar-search helpers ---

/// Resolve a reference to (block_id, name, content).
fn resolve_reference(
    conn: &rusqlite::Connection,
    file: &str,
    reference: &BlockRef,
) -> Result<Option<(i64, String, String)>> {
    let read = |r: &rusqlite::Row<'_>| Ok((r.get(0)?, r.get(1)?, r.get(2)?));
    let row = match reference {
        BlockRef::Name(name) => conn.query_row(
            "SELECT id, name, content FROM blocks WHERE file = ?1 AND name = ?2
             ORDER BY start_line, id LIMIT 1",
            rusqlite::params![file, name],
            read,
        ),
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
                "INSERT INTO blocks VALUES (?1, ?2, ?3, 'function', ?4, 0, 0, 0, ?5, '', 1)",
                rusqlite::params![i as i64 + 1, i.to_string(), path, name, content],
            )?;
        }
        let filters = Filters::new(Some("rs"), &["skip.rs".into()], false, Some("needle"))?;
        let directory = Scope::Directory(base.to_str().unwrap());
        let candidates = Candidates::new(&conn, &filters, &directory, Some(8))?;
        let ids: Vec<_> = (1..=paths.len() as i64)
            .filter(|&id| candidates.contains(id))
            .collect();
        assert_eq!(ids, [1, 2]);

        let file = Scope::File(target.to_str().unwrap());
        let candidates = Candidates::new(&conn, &Filters::default(), &file, None)?;
        assert_eq!(candidates.only, Some(HashSet::from([1])));
        let candidates = Candidates::new(&conn, &filters, &Scope::All, None)?;
        assert_eq!(candidates.only, Some(HashSet::from([1, 2, 3, 4, 8, 9])));
        Ok(())
    }

    #[test]
    fn narrow_fts_search_keeps_corpus_scores_and_filters_before_limit() -> Result<()> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(
            "CREATE VIRTUAL TABLE terms USING fts5(text);
             INSERT INTO terms VALUES ('needle needle needle'), ('needle'),
                                      ('needle'), ('unrelated');",
        )?;
        let all = fts_search(
            &conn,
            "terms",
            "needle",
            3,
            &Candidates {
                only: None,
                except: None,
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
                except: Some(2),
            },
        )?;
        assert_eq!(scoped, all[2..]);
        Ok(())
    }

    #[test]
    fn rrf_basic_ordering() {
        let bm25: Channel = vec![(1, 1.0), (2, 0.9), (3, 0.8)];
        let vec_: Channel = vec![(2, 0.99), (4, 0.5), (1, 0.4)];
        let fused = rrf_fuse(&[(1.0, bm25), (1.0, vec_)], 10);
        // Block 2 appears high in both channels -> tops RRF.
        assert_eq!(fused[0].0, 2);
        // All four blocks represented.
        assert_eq!(fused.len(), 4);
    }

    #[test]
    fn rrf_respects_weights() {
        let a: Channel = vec![(1, 1.0)];
        let b: Channel = vec![(2, 1.0)];
        // Weight 2 channel dominates for rank-1 blocks.
        let fused = rrf_fuse(&[(1.0, a), (2.0, b)], 10);
        assert_eq!(fused[0].0, 2);
    }

    #[test]
    fn rrf_truncates_to_k() {
        let a: Channel = (1..=100).map(|i| (i, 1.0)).collect();
        let fused = rrf_fuse(&[(1.0, a)], 5);
        assert_eq!(fused.len(), 5);
    }

    #[test]
    fn rrf_empty_channels() {
        let fused = rrf_fuse(&[], 10);
        assert!(fused.is_empty());
    }
}
