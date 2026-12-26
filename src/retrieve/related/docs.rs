//! One-hop leads from source comments and documentation passages.
use std::path::Path;
use std::sync::LazyLock;

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension};

use crate::evidence::Focus;
use crate::retrieve::related::{call_target, promote};
use crate::retrieve::{Candidates, hydrate};
use crate::types::{MatchTier, SearchResult};

/// Gap passages can start with imports or unrelated module-level text.
/// Only the trailing run of comment lines describes the next declaration.
pub(super) fn trailing_comment<'a>(file: &str, text: &'a str) -> Option<&'a str> {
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
pub(in crate::retrieve) fn pair_documentation(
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

/// Match explicit API references, not arbitrary inline code, filenames
/// or examples of command-line flags. Qualifiers are hints only: the
/// leaf name must still identify one definition in the requested scope.
fn api_names(line: &str) -> impl Iterator<Item = &str> {
    static API: LazyLock<regex::Regex> = LazyLock::new(|| {
        let path = r"[A-Za-z_]\w*(?:(?:::|\.)[A-Za-z_]\w*)*";
        // Consume Markdown link labels before looking for names: a
        // destination outside the scope must not turn into a local lead.
        regex::Regex::new(&format!(
            r"(?x)
              \[ [^\[\]]* \] [\[(]
            | \[ `({path})(?:\(\))?` \]         # rustdoc
            | :(?:func|meth|class): `~?({path})` # Sphinx
            | \{{@link \s+ ({path}) \}}         # JSDoc
            | `({path}) \([^()`]*\) `           # inline call
        "
        ))
        .unwrap()
    });
    API.captures_iter(line).filter_map(|capture| {
        let path = capture.iter().skip(1).flatten().next()?.as_str();
        path.rsplit([':', '.'])
            .next()
            .filter(|name| name.len() >= 3)
    })
}

fn nearby_apis<'a>(hit: &'a SearchResult, focus: &Focus) -> Vec<&'a str> {
    let content = hit.content.as_deref().unwrap_or_default();
    if !content.contains('`') && !content.contains("{@link") {
        return Vec::new();
    }
    // Look next to the query, not at the first API in a long guide.
    // A source gap may include unrelated code before a comment.
    let lines: Vec<_> = content.trim_end().lines().collect();
    let anchor = focus.anchor(&lines, hit, 1);
    let comment_start = if hit.block_type == "file" {
        let Some(comment) = trailing_comment(&hit.file, content) else {
            return Vec::new();
        };
        let start = lines.len() - comment.lines().count();
        if anchor < start {
            return Vec::new();
        }
        start
    } else {
        0
    };
    let mut nearby: Vec<_> =
        (anchor.saturating_sub(2).max(comment_start)..(anchor + 3).min(lines.len())).collect();
    nearby.sort_by_key(|&i| i.abs_diff(anchor));
    // An ambiguous reference isn't evidence for a more distant API.
    nearby
        .into_iter()
        .map(|i| api_names(lines[i]).take(4).collect::<Vec<_>>())
        .find(|names| !names.is_empty())
        .unwrap_or_default()
}

pub(super) fn lead(
    conn: &Connection,
    hit: &SearchResult,
    focus: &Focus,
    terms: &[String],
    eligible: &Candidates,
) -> Result<Option<SearchResult>> {
    for name in nearby_apis(hit, focus) {
        if let Some(id) = call_target(conn, None, name, eligible)? {
            return Ok(hydrate(conn, vec![(id, hit.score * 0.8)], |_| MatchTier::Lexical)?.pop());
        }
    }
    if hit.block_type == "file" {
        Ok(None)
    } else {
        linked_excerpt(conn, hit, terms, eligible)
    }
}
