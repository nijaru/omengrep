//! Evidence from adjacent source comments and bounded one-hop exploration.
//! These are retrieval hints, never resolved symbol bindings.

use std::collections::HashSet;
use std::path::Path;

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension};

use crate::evidence::CallSites;
use crate::index::Index;
use crate::retrieve::{Candidates, exact_definitions, hydrate};
use crate::scope::Scope;
use crate::search::Filters;
use crate::types::{MatchTier, SearchResult};

/// Gap passages can start with imports or unrelated module-level text.
/// Only the trailing run of comment lines describes the next declaration.
fn trailing_comment<'a>(file: &str, text: &'a str) -> Option<&'a str> {
    let text = text.trim();
    if let Some(body) = text.strip_suffix("*/") {
        let start = body.rfind("/*")?;
        let block = &text[start..];
        return (!block.starts_with("/*!")
            && !block[2..].contains("/*")
            && text[..start].rsplit('\n').next()?.trim().is_empty())
        .then_some(block);
    }
    let hash = matches!(
        Path::new(file).extension().and_then(|s| s.to_str()),
        Some("py" | "rb" | "sh" | "bash" | "pl" | "r" | "R")
    );
    let mut start = text.len();
    for line in text.split_inclusive('\n').rev() {
        let trimmed = line.trim_start();
        let comment = if hash {
            trimmed.starts_with('#') && !trimmed.starts_with("#!")
        } else {
            trimmed.starts_with("//") && !trimmed.starts_with("//!")
        };
        if !comment {
            break;
        }
        start -= line.len();
    }
    (start < text.len()).then(|| &text[start..])
}

/// A standalone comment passage can be the only literal match. Keep its
/// citation and use the next slot for the declaration immediately below
/// it. Never combine bytes from separate passages or bypass filters.
pub(super) fn pair_documentation(
    conn: &Connection,
    hits: &mut Vec<SearchResult>,
    limit: usize,
    eligible: &Candidates,
) -> Result<()> {
    for (pos, doc) in hits.iter().take(3.min(limit.saturating_sub(1))).enumerate() {
        if doc.tier != MatchTier::Lexical
            || doc.block_type != "file"
            || doc
                .content
                .as_deref()
                .is_none_or(|s| trailing_comment(&doc.file, s) != Some(s.trim()))
        {
            continue;
        }
        let id = conn
            .query_row(
                "SELECT id FROM blocks WHERE file=?1 AND start_line=?2
            AND block_type IN ('function','method','class') AND name!='anonymous'
            ORDER BY start_byte LIMIT 1",
                rusqlite::params![doc.file, doc.end_line as i64],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(id) = id.filter(|id| eligible.contains(*id))
            && let Some(def) = hydrate(conn, vec![(id, doc.score)], |_| MatchTier::Lexical)?.pop()
        {
            promote(hits, def, pos + 1);
            hits.truncate(limit);
            break;
        }
    }
    Ok(())
}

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

/// Prefer a single declaration in the calling file; otherwise require
/// uniqueness across the scope. Neither is a resolved binding.
fn call_target(
    conn: &Connection,
    caller: Option<&str>,
    name: &str,
    eligible: &Candidates,
) -> Result<Option<i64>> {
    if let Some(file) = caller {
        let mut stmt = conn.prepare_cached(
            "SELECT id FROM blocks WHERE file=?1 AND name=?2
        AND block_type IN ('function','method','class') LIMIT 2",
        )?;
        let mut rows = stmt.query([file, name])?;
        if let Some(row) = rows.next()? {
            let id = row.get(0)?;
            return Ok((rows.next()?.is_none() && eligible.contains(id)).then_some(id));
        }
    }
    let defs = exact_definitions(conn, name, 2, eligible)?;
    Ok(match defs.as_slice() {
        [(id, _)] => Some(*id),
        _ => None,
    })
}

/// Prefer a unique local caller. When there are no local calls, only
/// follow a query-relevant name with one definition across the scope.
fn unique_caller(
    conn: &Connection,
    hit: &SearchResult,
    eligible: &Candidates,
    allow_cross_file: bool,
) -> Result<Option<(SearchResult, CallSites)>> {
    if !matches!(hit.block_type.as_str(), "method" | "function")
        || hit.name == "anonymous"
        || call_target(conn, Some(&hit.file), &hit.name, eligible)?.is_none()
    {
        return Ok(None);
    }
    let mut local = conn.prepare_cached(
        "SELECT file, start_byte FROM relations WHERE file=?1 AND kind='call' AND name=?2
         ORDER BY start_byte LIMIT 9",
    )?;
    let site = |row: &rusqlite::Row<'_>| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?));
    let mut calls = local
        .query_map([&hit.file, &hit.name], site)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if calls.is_empty()
        && allow_cross_file
        && call_target(conn, None, &hit.name, eligible)?.is_some()
    {
        // Bound the name-index lookup even if some calls fall outside scope.
        let mut global = conn.prepare_cached(
            "SELECT file, start_byte FROM relations WHERE name=?1 AND kind='call' LIMIT 9",
        )?;
        calls = global
            .query_map([&hit.name], site)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
    }
    if calls.is_empty() || calls.len() > 8 {
        return Ok(None);
    }
    // Nested definitions overlap. Use the innermost enclosing function.
    let mut enclosing = conn.prepare_cached(
        "SELECT id, ?2 - start_byte FROM blocks WHERE file=?1 AND block_type IN ('function','method')
         AND start_byte <= ?2 AND start_byte + length(CAST(content AS BLOB)) > ?2
         ORDER BY start_byte DESC LIMIT 1",
    )?;
    let mut caller = None;
    for (file, offset) in calls {
        let Some((id, byte)) = enclosing
            .query_row(rusqlite::params![file, offset], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)? as usize))
            })
            .optional()?
        else {
            continue;
        };
        if !eligible.contains(id) {
            continue;
        }
        let (owner, sites) = caller.get_or_insert((
            id,
            CallSites {
                first: byte,
                last: byte,
            },
        ));
        if *owner != id {
            return Ok(None);
        }
        sites.first = sites.first.min(byte);
        sites.last = sites.last.max(byte);
    }
    let Some((id, sites)) = caller else {
        return Ok(None);
    };
    Ok(
        hydrate(conn, vec![(id, hit.score * 0.8)], |_| MatchTier::Lexical)?
            .pop()
            .filter(|hit| {
                hit.content.as_ref().is_some_and(|text| {
                    text.is_char_boundary(sites.first) && text.is_char_boundary(sites.last)
                })
            })
            .map(|hit| (hit, sites)),
    )
}

/// Gather leads across all seeds before spending the bounded lookup
/// budget. A long preamble of setup calls must not starve later seeds.
/// If we insert a caller, return its rank and block-relative call sites
/// so the excerpt shows the actual reason for following this edge.
pub(crate) fn expand(
    index: &Index,
    query: &str,
    hits: &mut Vec<SearchResult>,
    filters: &Filters,
    scope: &Scope<'_>,
) -> Result<Option<(usize, CallSites)>> {
    let conn = index.catalog();
    let eligible = Candidates::new(conn, filters, scope, None)?;
    let terms = crate::tokenize::extract_terms(query);
    let vocabulary = crate::synonyms::QueryTerms::new(query);
    let mut calls = Vec::new();
    let mut related = Vec::new();
    let mut stmt = conn.prepare_cached(
        "SELECT name, kind='call' FROM relations WHERE file=?1 AND kind IN ('call','import')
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
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?)),
        )?;
        for name in names {
            let (name, is_call) = name?;
            if name.len() < 3 || name == hit.name {
                continue;
            }
            let direct = terms.contains(&name.to_lowercase());
            let overlap = if vocabulary.is_task() {
                vocabulary.name_overlap(&name)
            } else {
                crate::tokenize::extract_terms(&name)
                    .iter()
                    .filter(|t| terms.contains(t))
                    .count()
            };
            calls.push((direct, overlap, hit, name, is_call));
        }
    }
    calls.sort_by_key(|(direct, overlap, ..)| std::cmp::Reverse((*direct, *overlap)));
    let mut seen = HashSet::new();
    let mut targets = HashSet::new();
    let mut leads = Vec::new();
    let mut docs = conn.prepare_cached(
        "SELECT content FROM blocks WHERE file=?1 AND block_type='file' AND end_line=?2
         ORDER BY start_byte DESC LIMIT 1",
    )?;
    let overlap_count = |s: &str| {
        crate::tokenize::extract_terms(s)
            .iter()
            .filter(|term| {
                term.len() >= 3
                    && !matches!(
                        term.as_str(),
                        "the" | "and" | "for" | "how" | "are" | "does" | "with"
                    )
                    && terms.contains(term)
            })
            .count()
    };
    let min_body_terms = if vocabulary.is_task() { 2 } else { 1 };
    for (direct, overlap, hit, name, is_call) in calls {
        if seen.len() >= 16 {
            break;
        }
        let seed = (&hit.file, hit.start_byte);
        let caller = is_call.then_some(hit.file.as_str());
        if !seen.insert((caller, name.clone())) {
            continue;
        }
        let Some(id) = call_target(conn, caller, &name, &eligible)? else {
            continue;
        };
        if !targets.insert(id) {
            continue;
        }
        let Some(def) = hydrate(conn, vec![(id, hit.score * 0.8)], |_| MatchTier::Lexical)?.pop()
        else {
            continue;
        };
        if hits
            .iter()
            .filter(|h| h.tier != MatchTier::Semantic)
            .take(2)
            .any(|h| same_block(h, &def))
        {
            continue;
        }
        // A leading explanation is more specific than incidental words
        // in a long function body. Rank it before body-only matches.
        let comment: Option<String> = docs
            .query_row(rusqlite::params![def.file, def.line as i64 - 2], |row| {
                row.get(0)
            })
            .optional()?;
        let documented = comment
            .as_deref()
            .and_then(|s| trailing_comment(&def.file, s))
            .map_or(0, overlap_count);
        if direct
            || overlap + documented > 0
            || def
                .content
                .as_deref()
                .is_some_and(|s| overlap_count(s) >= min_body_terms)
        {
            leads.push(((direct, overlap + documented, documented), seed, def));
        }
    }
    leads.sort_by_key(|(key, _, _)| std::cmp::Reverse(*key));
    let mut followed = HashSet::new();
    for (_, seed, def) in leads {
        if followed.insert(seed) {
            related.push(def);
        }
    }
    let mut reverse = None;
    if vocabulary.is_task() {
        for (rank, hit) in hits
            .iter()
            .filter(|hit| hit.tier != MatchTier::Semantic)
            .take(8)
            .enumerate()
        {
            // For deeper or cross-file leads require a literal name
            // component, not just a broad alias such as "get".
            let named = crate::tokenize::extract_terms(&hit.name)
                .iter()
                .any(|word| {
                    word.len() >= 3 && !crate::synonyms::is_filler(word) && terms.contains(word)
                });
            if rank >= 3 {
                if reverse.is_some() {
                    break;
                }
                if !named {
                    continue;
                }
            }
            if let Some((caller, sites)) = unique_caller(conn, hit, &eligible, named)?
                && !hits.iter().take(3).any(|h| same_block(h, &caller))
            {
                // Prefer a caller already found independently by the
                // original query to a name-only edge from an earlier seed.
                if hits.iter().take(8).any(|h| same_block(h, &caller)) {
                    reverse = Some((caller, sites));
                    break;
                }
                reverse.get_or_insert((caller, sites));
            }
        }
    }
    let mut at = 2;
    for def in related {
        if promote(hits, def, at) {
            at += 2;
        }
    }
    if let Some((caller, sites)) = reverse {
        let at = at.min(hits.len());
        if promote(hits, caller, at) {
            return Ok(Some((at, sites)));
        }
    }
    Ok(None)
}

fn same_block(a: &SearchResult, b: &SearchResult) -> bool {
    a.file == b.file && a.start_byte == b.start_byte
}

fn promote(hits: &mut Vec<SearchResult>, def: SearchResult, at: usize) -> bool {
    if let Some(pos) = hits.iter().position(|h| same_block(h, &def)) {
        if hits[pos].tier == MatchTier::Exact || pos <= at {
            if hits[pos].tier == MatchTier::Semantic {
                hits[pos].tier = MatchTier::Lexical;
            }
            return false;
        }
        hits.remove(pos);
    }
    hits.insert(at.min(hits.len()), def);
    true
}
