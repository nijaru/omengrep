//! SQLite catalog: files, blocks, FTS5 (terms + trigram), manifest metadata.
//! Immutable per generation; built fresh, opened read-only for search.

use std::path::Path;

use anyhow::{Context, Result};
use rusqlite::{Connection, OpenFlags, params};

use crate::scan::Fingerprint;
use crate::types::Block;

/// Version of indexed data, including extraction, catalog and vector layout.
/// Version 15 separates Rust docs and keeps outer attributes on declarations.
pub const SCHEMA_VERSION: i64 = 15;

pub fn open(path: &Path) -> Result<Connection> {
    let conn =
        Connection::open(path).with_context(|| format!("opening catalog {}", path.display()))?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "synchronous", "OFF")?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    Ok(conn)
}

/// Open a published generation's catalog read-only (immutable assumption).
pub fn open_readonly(path: &Path) -> Result<Connection> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| format!("opening catalog {}", path.display()))?;
    // Opening a missing file must not create it, and an empty or unrelated
    // SQLite database must not pass the generation's health check.
    for sql in [
        "SELECT path, size, mtime, ctime, hash FROM files LIMIT 0",
        "SELECT id, file, block_type, name, start_byte, end_byte, start_line, end_line, content, vector_pending FROM blocks LIMIT 0",
        "SELECT rowid FROM block_fts WHERE block_fts MATCH 'check' LIMIT 0",
        "SELECT rowid FROM block_trigram WHERE block_trigram MATCH 'check' LIMIT 0",
    ] {
        conn.prepare(sql)
            .with_context(|| format!("catalog {} has an unreadable schema", path.display()))?;
    }
    Ok(conn)
}

pub fn init_schema(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS files (
            path TEXT PRIMARY KEY,          -- relative to index root
            size INTEGER NOT NULL,
            mtime INTEGER NOT NULL,
            ctime INTEGER NOT NULL,
            hash TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS blocks (
            id INTEGER PRIMARY KEY,         -- row id, stable within generation
            start_byte INTEGER NOT NULL,
            end_byte INTEGER NOT NULL,      -- exclusive; headers stop before members
            file TEXT NOT NULL REFERENCES files(path) ON DELETE CASCADE,
            block_type TEXT NOT NULL,
            name TEXT NOT NULL,
            start_line INTEGER NOT NULL,
            end_line INTEGER NOT NULL,
            content TEXT NOT NULL,
            vector_pending INTEGER NOT NULL DEFAULT 1 CHECK(vector_pending IN (0, 1))
        );

        CREATE UNIQUE INDEX IF NOT EXISTS idx_blocks_file ON blocks(file, start_byte, end_byte);
        CREATE INDEX IF NOT EXISTS idx_pending_vectors ON blocks(id) WHERE vector_pending = 1;

        -- FTS5 with identifier splitting: search terms channel.
        -- split_identifiers appends camelCase/snake_case splits so
        -- "get user profile" matches getUserProfile.
        -- The FTS rowid is blocks.id. Break lexical ties in favor of
        -- production sources without changing the term scores.
        CREATE VIRTUAL TABLE IF NOT EXISTS block_fts USING fts5(
            support UNINDEXED,
            terms, symbol, filename,
            tokenize = 'unicode61 tokenchars ''_'''
        );

        -- Trigram channel for substring identifiers (ripgrep-in-index).
        -- substring matching of "UserProfile" inside "getUserProfile".
        CREATE VIRTUAL TABLE IF NOT EXISTS block_trigram USING fts5(
            support UNINDEXED,
            trigram,
            tokenize = 'trigram'
        );

        CREATE TABLE IF NOT EXISTS meta (
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL
        );
        "#,
    )?;
    Ok(())
}

/// File metadata for the incremental diff.
pub(crate) fn file_fingerprints(
    conn: &Connection,
) -> Result<std::collections::HashMap<String, Fingerprint>> {
    let mut stmt = conn.prepare("SELECT path, size, mtime, ctime FROM files")?;
    let mut result = std::collections::HashMap::new();
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        result.insert(
            row.get(0)?,
            Fingerprint {
                size: row.get(1)?,
                mtime: row.get(2)?,
                ctime: row.get(3)?,
            },
        );
    }
    Ok(result)
}

/// Remove a file and all its blocks. Returns the deleted block rowids so the
/// caller can zero their vector rows. FTS rows are keyed by the same rowids.
pub fn delete_file(conn: &Connection, rel_path: &str) -> Result<Vec<i64>> {
    let tx = conn.unchecked_transaction()?;
    let ids: Vec<i64> = {
        let mut stmt = tx.prepare("SELECT id FROM blocks WHERE file = ?1")?;
        stmt.query_map(params![rel_path], |row| row.get::<_, i64>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?
    };
    for id in &ids {
        tx.execute("DELETE FROM block_fts WHERE rowid = ?1", params![id])?;
        tx.execute("DELETE FROM block_trigram WHERE rowid = ?1", params![id])?;
    }
    // Files row delete cascades to blocks (FK ON DELETE CASCADE).
    tx.execute("DELETE FROM files WHERE path = ?1", params![rel_path])?;
    tx.commit()?;
    Ok(ids)
}

pub fn count_blocks(conn: &Connection) -> Result<usize> {
    Ok(conn.query_row("SELECT COUNT(*) FROM blocks", [], |r| r.get::<_, i64>(0))? as usize)
}

/// Files present in the catalog that yielded no indexed blocks.
pub fn count_empty_files(conn: &Connection) -> Result<usize> {
    let n: i64 = conn.query_row(
        "SELECT COUNT(*) FROM files f WHERE NOT EXISTS (SELECT 1 FROM blocks b WHERE b.file = f.path)",
        [],
        |r| r.get(0),
    )?;
    Ok(n as usize)
}

pub fn count_files(conn: &Connection) -> Result<usize> {
    Ok(conn.query_row("SELECT COUNT(*) FROM files", [], |r| r.get::<_, i64>(0))? as usize)
}

/// Insert a file and its blocks, initially with vectors pending.
pub(crate) fn insert_file(
    conn: &Connection,
    rel_path: &str,
    fingerprint: Fingerprint,
    hash: &str,
    blocks: &[Block],
    mut restore_vector: impl FnMut(&Block, i64) -> Result<bool>,
) -> Result<()> {
    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "INSERT INTO files(path, size, mtime, ctime, hash) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            rel_path,
            fingerprint.size,
            fingerprint.mtime,
            fingerprint.ctime,
            hash
        ],
    )?;

    let support = rel_path
        .split(['/', '\\'])
        .any(|p| matches!(p, "tests" | "test" | "fixtures"));
    let filename = crate::tokenize::extract_terms(
        Path::new(rel_path)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default(),
    )
    .join(" ");
    for block in blocks {
        let searchable = crate::tokenize::extract_terms(&block.content).join(" ");
        let symbol = crate::tokenize::extract_terms(&block.name).join(" ");
        tx.execute(
            "INSERT INTO blocks(start_byte, end_byte, file, block_type, name, start_line, end_line, content)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                block.start_byte as i64,
                (block.start_byte + block.content.len()) as i64,
                block.file,
                block.block_type,
                block.name,
                block.start_line as i64,
                block.end_line as i64,
                block.content,
            ],
        )?;
        let block_id = tx.last_insert_rowid();
        if restore_vector(block, block_id)? {
            tx.prepare_cached("UPDATE blocks SET vector_pending = 0 WHERE id = ?1")?
                .execute([block_id])?;
        }

        // FTS rowid = block rowid: deletes are O(log n) keyed lookups.
        tx.execute(
            "INSERT INTO block_fts(rowid, support, terms, symbol, filename) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![block_id, support, searchable, symbol, filename],
        )?;
        tx.execute(
            "INSERT INTO block_trigram(rowid, support, trigram) VALUES (?1, ?2, ?3)",
            params![block_id, support, block.name],
        )?;
    }

    tx.commit()?;
    Ok(())
}
