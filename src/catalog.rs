//! SQLite catalog: files, blocks, FTS5 (terms + trigram), manifest metadata.
//! Immutable per generation; built fresh, opened read-only for search.

use std::path::Path;

use anyhow::{Context, Result};
use rusqlite::{Connection, OpenFlags, params};

use crate::relations::Relation;
use crate::scan::Fingerprint;
use crate::types::{Block, block_text};

/// Version of indexed data, including extraction, catalog and vector layout.
/// Version 4 adds change timestamps, pending vectors, and source-span keys.
/// Version 5 adds the file-local `relations` table (calls, imports,
/// references) derived deterministically from file contents.
pub const SCHEMA_VERSION: i64 = 6;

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
        "SELECT id, file, block_type, name, start_line, end_line, start_byte, content, skeleton, vector_pending FROM blocks LIMIT 0",
        "SELECT rowid FROM block_fts WHERE block_fts MATCH 'check' LIMIT 0",
        "SELECT rowid FROM block_trigram WHERE block_trigram MATCH 'check' LIMIT 0",
        "SELECT file, name, kind, start_line, end_line, start_column, end_column, start_byte, end_byte FROM relations LIMIT 0",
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
            block_key TEXT NOT NULL UNIQUE, -- extraction key, not the vector rowid
            file TEXT NOT NULL REFERENCES files(path) ON DELETE CASCADE,
            block_type TEXT NOT NULL,
            name TEXT NOT NULL,
            start_line INTEGER NOT NULL,
            end_line INTEGER NOT NULL,
            start_byte INTEGER NOT NULL,
            content TEXT NOT NULL,
            skeleton TEXT NOT NULL,
            vector_pending INTEGER NOT NULL DEFAULT 1 CHECK(vector_pending IN (0, 1))
        );

        CREATE INDEX IF NOT EXISTS idx_blocks_file ON blocks(file);
        CREATE INDEX IF NOT EXISTS idx_pending_vectors ON blocks(id) WHERE vector_pending = 1;

        -- FTS5 with identifier splitting: search terms channel.
        -- split_identifiers appends camelCase/snake_case splits so
        -- "get user profile" matches getUserProfile.
        -- block_id (UNINDEXED) carries the integer blocks.id join key.
        CREATE VIRTUAL TABLE IF NOT EXISTS block_fts USING fts5(
            block_id UNINDEXED,
            terms,
            tokenize = 'unicode61 tokenchars ''_'''
        );

        -- Trigram channel for substring identifiers (ripgrep-in-index).
        -- substring matching of "UserProfile" inside "getUserProfile".
        CREATE VIRTUAL TABLE IF NOT EXISTS block_trigram USING fts5(
            block_id UNINDEXED,
            trigram,
            tokenize = 'trigram'
        );

        CREATE TABLE IF NOT EXISTS meta (
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL
        );

        -- File-local identifier occurrences. `name` is a leaf identifier
        -- as written; no target is resolved. Rows are rewritten with the
        -- owning file on every incremental update and deleted with it.
        CREATE TABLE IF NOT EXISTS relations (
            id INTEGER PRIMARY KEY,
            file TEXT NOT NULL REFERENCES files(path) ON DELETE CASCADE,
            name TEXT NOT NULL,
            kind TEXT NOT NULL CHECK(kind IN ('call', 'import', 'reference')),
            start_line INTEGER NOT NULL,
            end_line INTEGER NOT NULL,
            start_column INTEGER NOT NULL,
            end_column INTEGER NOT NULL,
            start_byte INTEGER NOT NULL,
            end_byte INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_relations_file ON relations(file,kind,start_byte);
        CREATE INDEX IF NOT EXISTS idx_relations_name_kind ON relations(name, kind);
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
    tx.execute("DELETE FROM relations WHERE file = ?1", params![rel_path])?;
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

pub fn count_relations(conn: &Connection) -> Result<usize> {
    Ok(conn.query_row("SELECT COUNT(*) FROM relations", [], |r| r.get::<_, i64>(0))? as usize)
}

pub fn count_files(conn: &Connection) -> Result<usize> {
    Ok(conn.query_row("SELECT COUNT(*) FROM files", [], |r| r.get::<_, i64>(0))? as usize)
}

/// Insert a file and its blocks, initially with vectors pending.
/// Relations are inserted in the same transaction so a file is never
/// published with blocks but without (or with stale) occurrences.
pub(crate) fn insert_file(
    conn: &Connection,
    rel_path: &str,
    fingerprint: Fingerprint,
    hash: &str,
    blocks: &[Block],
    relations: &[Relation],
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

    for block in blocks {
        let text = block_text(&block.block_type, &block.name, &block.content);
        let searchable = crate::tokenize::split_identifiers(&text);
        tx.execute(
            "INSERT INTO blocks(block_key, file, block_type, name, start_line, end_line, content, skeleton, start_byte)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                block.id,
                block.file,
                block.block_type,
                block.name,
                block.start_line as i64,
                block.end_line as i64,
                block.content,
                block.skeleton,
                block.start_byte as i64,
            ],
        )?;
        let block_id = tx.last_insert_rowid();

        // FTS rowid = block rowid: deletes are O(log n) keyed lookups.
        tx.execute(
            "INSERT INTO block_fts(rowid, block_id, terms) VALUES (?1, ?1, ?2)",
            params![block_id, searchable],
        )?;
        tx.execute(
            "INSERT INTO block_trigram(rowid, block_id, trigram) VALUES (?1, ?1, ?2)",
            params![block_id, block.name],
        )?;
    }

    let mut insert_relation=tx.prepare_cached("INSERT INTO relations(file, name, kind, start_line, end_line, start_column, end_column, start_byte, end_byte)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)")?;
    for relation in relations {
        insert_relation.execute(params![
            relation.file,
            relation.name,
            relation.kind.as_str(),
            relation.start_line as i64,
            relation.end_line as i64,
            relation.start_column as i64,
            relation.end_column as i64,
            relation.start_byte as i64,
            relation.end_byte as i64,
        ])?;
    }
    drop(insert_relation);

    tx.commit()?;
    Ok(())
}
