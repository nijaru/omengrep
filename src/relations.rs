//! File-local identifier occurrences: calls, imports, and references.
//!
//! A [`Relation`] records only that a name occurs at a source location in
//! one file. It is deliberately **not** a resolved edge: no target file,
//! definition, or binding is claimed, and name equality alone does not
//! imply that two occurrences refer to the same symbol. Callers must
//! treat results as candidates for exploration, not as a call graph.

use anyhow::Result;
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};

/// What kind of occurrence a relation records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RelationKind {
    /// A callee name at a call site (leaf identifier of the callee).
    Call,
    /// An imported name binding in an import/use declaration.
    Import,
    /// Any other identifier use that is not a definition, callee, or import.
    Reference,
}

impl RelationKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Call => "call",
            Self::Import => "import",
            Self::Reference => "reference",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "call" => Some(Self::Call),
            "import" => Some(Self::Import),
            "reference" => Some(Self::Reference),
            _ => None,
        }
    }
}

/// One file-local occurrence of an identifier, with source coordinates.
///
/// Lines and columns are 0-indexed (consistent with [`crate::types::Block`]);
/// byte offsets are into the original source text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Relation {
    /// Relative file path from the index root.
    pub file: String,
    /// The identifier as written (leaf component for qualified callees).
    pub name: String,
    pub kind: RelationKind,
    pub start_line: usize,
    pub end_line: usize,
    pub start_column: usize,
    pub end_column: usize,
    pub start_byte: usize,
    pub end_byte: usize,
}

impl Relation {
    pub(crate) fn from_node(
        file: &str,
        node: &tree_sitter::Node<'_>,
        source: &str,
        kind: RelationKind,
    ) -> Option<Self> {
        let name = node.utf8_text(source.as_bytes()).ok()?.to_string();
        if name.is_empty() {
            return None;
        }
        let start = node.start_position();
        let end = node.end_position();
        Some(Self {
            file: file.to_string(),
            name,
            kind,
            start_line: start.row,
            end_line: end.row,
            start_column: start.column,
            end_column: end.column,
            start_byte: node.start_byte(),
            end_byte: node.end_byte(),
        })
    }
}

/// Look up every indexed occurrence of `name`, ordered by file then
/// source position. Pass `None` to return all kinds; otherwise only
/// occurrences of that kind. Matching is exact and case-sensitive:
/// callers get candidates, not resolved references.
pub fn lookup_refs(
    conn: &Connection,
    name: &str,
    kind: Option<RelationKind>,
) -> Result<Vec<Relation>> {
    let sql = match kind {
        Some(_) => {
            "SELECT file, name, kind, start_line, end_line, start_column, end_column,
                    start_byte, end_byte
             FROM relations WHERE name = ?1 AND kind = ?2
             ORDER BY file, start_line, start_column, start_byte"
        }
        None => {
            "SELECT file, name, kind, start_line, end_line, start_column, end_column,
                    start_byte, end_byte
             FROM relations WHERE name = ?1
             ORDER BY file, start_line, start_column, start_byte"
        }
    };
    let mut stmt = conn.prepare(sql)?;
    let map = |row: &rusqlite::Row<'_>| {
        Ok(Relation {
            file: row.get(0)?,
            name: row.get(1)?,
            kind: RelationKind::parse(&row.get::<_, String>(2)?).ok_or_else(|| {
                rusqlite::Error::InvalidColumnName("unknown relation kind".into())
            })?,
            start_line: row.get::<_, i64>(3)? as usize,
            end_line: row.get::<_, i64>(4)? as usize,
            start_column: row.get::<_, i64>(5)? as usize,
            end_column: row.get::<_, i64>(6)? as usize,
            start_byte: row.get::<_, i64>(7)? as usize,
            end_byte: row.get::<_, i64>(8)? as usize,
        })
    };
    let rows: Vec<Relation> = match kind {
        Some(kind) => stmt
            .query_map(params![name, kind.as_str()], map)?
            .collect::<Result<_, _>>()?,
        None => stmt
            .query_map(params![name], map)?
            .collect::<Result<_, _>>()?,
    };
    Ok(rows)
}

/// All indexed occurrences in one file, ordered by source position.
pub fn refs_in_file(conn: &Connection, file: &str) -> Result<Vec<Relation>> {
    let mut stmt = conn.prepare(
        "SELECT file, name, kind, start_line, end_line, start_column, end_column,
                start_byte, end_byte
         FROM relations WHERE file = ?1
         ORDER BY start_line, start_column, start_byte",
    )?;
    let rows = stmt
        .query_map(params![file], |row| {
            Ok(Relation {
                file: row.get(0)?,
                name: row.get(1)?,
                kind: RelationKind::parse(&row.get::<_, String>(2)?).ok_or_else(|| {
                    rusqlite::Error::InvalidColumnName("unknown relation kind".into())
                })?,
                start_line: row.get::<_, i64>(3)? as usize,
                end_line: row.get::<_, i64>(4)? as usize,
                start_column: row.get::<_, i64>(5)? as usize,
                end_column: row.get::<_, i64>(6)? as usize,
                start_byte: row.get::<_, i64>(7)? as usize,
                end_byte: row.get::<_, i64>(8)? as usize,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// Distinct call names seen in `relations`, in first-occurrence order.
///
/// This is the "likely called names" view for exploration: it reports
/// which names a file calls, without claiming any definition was found.
pub fn likely_called_names(relations: &[Relation]) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut names = Vec::new();
    for relation in relations {
        if relation.kind == RelationKind::Call && seen.insert(relation.name.clone()) {
            names.push(relation.name.clone());
        }
    }
    names
}

/// Distinct call names indexed for `file`, in first-occurrence order.
pub fn likely_called_names_in_file(conn: &Connection, file: &str) -> Result<Vec<String>> {
    Ok(likely_called_names(&refs_in_file(conn, file)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::{delete_file, init_schema, insert_file};
    use crate::scan::Fingerprint;

    fn relation(file: &str, name: &str, kind: RelationKind, line: usize) -> Relation {
        Relation {
            file: file.into(),
            name: name.into(),
            kind,
            start_line: line,
            end_line: line,
            start_column: 0,
            end_column: name.len(),
            start_byte: line * 10,
            end_byte: line * 10 + name.len(),
        }
    }

    #[test]
    fn likely_called_names_dedupes_in_first_seen_order() {
        let rels = [
            relation("a.rs", "parse_config", RelationKind::Call, 0),
            relation("a.rs", "parse_config", RelationKind::Call, 1),
            relation("a.rs", "HashMap", RelationKind::Import, 2),
            relation("a.rs", "run", RelationKind::Call, 3),
            relation("a.rs", "helper", RelationKind::Reference, 4),
        ];
        assert_eq!(likely_called_names(&rels), ["parse_config", "run"]);
    }

    #[test]
    fn lookup_and_file_queries_use_indexed_rows() {
        let conn = Connection::open_in_memory().unwrap();
        init_schema(&conn).unwrap();
        insert_file(
            &conn,
            "a.rs",
            Fingerprint {
                size: 10,
                mtime: 1,
                ctime: 1,
            },
            "hash",
            &[],
            &[
                relation("a.rs", "parse_config", RelationKind::Call, 2),
                relation("a.rs", "HashMap", RelationKind::Import, 0),
                relation("a.rs", "parse_config", RelationKind::Reference, 5),
            ],
        )
        .unwrap();

        let calls = lookup_refs(&conn, "parse_config", Some(RelationKind::Call)).unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].start_line, 2);
        assert_eq!(lookup_refs(&conn, "parse_config", None).unwrap().len(), 2);
        assert!(lookup_refs(&conn, "missing", None).unwrap().is_empty());
        assert_eq!(
            likely_called_names_in_file(&conn, "a.rs").unwrap(),
            ["parse_config"]
        );
        assert_eq!(refs_in_file(&conn, "a.rs").unwrap().len(), 3);
    }

    #[test]
    fn deleting_a_file_removes_its_relations() {
        let conn = Connection::open_in_memory().unwrap();
        init_schema(&conn).unwrap();
        insert_file(
            &conn,
            "a.rs",
            Fingerprint {
                size: 10,
                mtime: 1,
                ctime: 1,
            },
            "hash",
            &[],
            &[relation("a.rs", "parse_config", RelationKind::Call, 2)],
        )
        .unwrap();
        assert_eq!(lookup_refs(&conn, "parse_config", None).unwrap().len(), 1);
        delete_file(&conn, "a.rs").unwrap();
        assert!(lookup_refs(&conn, "parse_config", None).unwrap().is_empty());
    }
}
