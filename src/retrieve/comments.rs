//! Keep a matching standalone comment and its declaration separately citable.
use std::collections::HashSet;
use std::path::Path;

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension};

use crate::retrieve::{Candidates, hydrate};
use crate::types::SearchResult;

fn standalone_comment(file: &str, text: &str) -> bool {
    let text = text.trim();
    if let Some(body) = text.strip_prefix("/*").and_then(|s| s.strip_suffix("*/")) {
        return !body.starts_with('!') && !body.contains("/*") && !body.contains("*/");
    }
    let hash = matches!(
        Path::new(file).extension().and_then(|s| s.to_str()),
        Some("py" | "rb" | "sh" | "bash" | "pl" | "r" | "R")
    );
    !text.is_empty()
        && text.lines().all(|line| {
            let line = line.trim_start();
            if hash {
                line.starts_with('#') && !line.starts_with("#!")
            } else {
                line.starts_with("//") && !line.starts_with("//!")
            }
        })
}

pub(super) fn pair_documentation(
    conn: &Connection,
    hits: &mut Vec<SearchResult>,
    limit: usize,
    eligible: &Candidates,
    lexical_ids: &HashSet<i64>,
) -> Result<()> {
    for (pos, doc) in hits.iter().take(3.min(limit.saturating_sub(1))).enumerate() {
        if doc.block_type != "file"
            || !lexical_ids.contains(&doc.block_id)
            || !doc
                .content
                .as_deref()
                .is_some_and(|s| standalone_comment(&doc.file, s))
        {
            continue;
        }
        // Catalog lines are zero-based; doc.end_line is one-based. Blocks
        // in a file are inserted in source order, including same-line siblings.
        let id = conn
            .query_row(
                "SELECT id FROM blocks WHERE file=?1 AND start_line=?2
             AND block_type IN ('function','method','class') AND name!='anonymous'
             ORDER BY id LIMIT 1",
                rusqlite::params![doc.file, doc.end_line as i64],
                |r| r.get(0),
            )
            .optional()?;
        let Some(id) = id.filter(|id| eligible.contains(*id)) else {
            continue;
        };
        let score = doc.score;
        if let Some(index) = hits.iter().position(|hit| hit.block_id == id) {
            if index <= pos + 1 {
                break;
            }
            hits.remove(index);
        }
        hits.splice(pos + 1..pos + 1, hydrate(conn, vec![(id, score)])?);
        hits.truncate(limit);
        break;
    }
    Ok(())
}
