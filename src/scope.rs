//! One scope contract for search, similarity, outline, and context.

use std::path::Path;

use anyhow::{Context, Result};

pub(crate) enum Scope<'a> {
    All,
    File(&'a str),
    Directory(&'a str),
    Empty,
}

impl<'a> Scope<'a> {
    /// Both paths are resolved by the caller. Catalog paths are relative
    /// and UTF-8; a non-UTF-8 path can't name any indexed entries.
    pub(crate) fn within(root: &Path, path: &'a Path) -> Result<Self> {
        let relative = path.strip_prefix(root).with_context(|| {
            format!(
                "search path {} is outside index root {}",
                path.display(),
                root.display()
            )
        })?;
        Ok(match relative.to_str() {
            Some("") => Self::All,
            Some(dir) if path.is_dir() => Self::Directory(dir),
            Some(file) => Self::File(file),
            None => Self::Empty,
        })
    }

    /// SQL fragments must be trusted; `filter` is empty or starts with ` AND `.
    pub(crate) fn select(
        &self,
        projection: &str,
        table: &str,
        column: &str,
        filter: &str,
    ) -> (String, Vec<String>) {
        let select = format!("SELECT {projection} FROM {table} WHERE");
        let col = format!("{column} COLLATE BINARY");
        match *self {
            Self::All => (format!("{select} 1 = 1{filter}"), Vec::new()),
            Self::File(path) => (
                format!("{select} {col} = ?1{filter}"),
                vec![path.to_string()],
            ),
            Self::Empty => (format!("{select} 0{filter}"), Vec::new()),
            Self::Directory(prefix) => {
                let separator = std::path::MAIN_SEPARATOR as u8;
                // Every descendant starts with `prefix + separator`. Bumping
                // the last ASCII byte gives the exclusive upper bound without
                // LIKE's case folding or wildcard semantics.
                let lower = format!("{prefix}{}", char::from(separator));
                let upper = format!("{prefix}{}", char::from(separator + 1));
                // The branches cannot overlap. Separate them so SQLite plans
                // each index lookup independently instead of scanning for an OR.
                (
                    format!(
                        "{select} {col} = ?1{filter} UNION ALL \
                         {select} {col} >= ?2 AND {col} < ?3{filter}"
                    ),
                    vec![prefix.to_string(), lower, upper],
                )
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use anyhow::Result;
    use rusqlite::{Connection, StatementStatus, params_from_iter};

    use crate::scope::Scope;

    #[test]
    fn file_and_tree_use_case_sensitive_component_bounds() -> Result<()> {
        let conn = Connection::open_in_memory()?;
        crate::catalog::init_schema(&conn)?;
        let native = |path: &str| path.replace('/', std::path::MAIN_SEPARATOR_STR);
        for file in [
            "M_od/a.rs",
            "M_od/sub/b.rs",
            "m_od/a.rs",
            "M_od2/a.rs",
            "MXod/a.rs",
        ] {
            conn.execute("INSERT INTO files VALUES (?1, 0, 0, 0, '')", [native(file)])?;
        }
        let select = |scope: Scope<'_>| -> Result<Vec<String>> {
            let (sql, args) = scope.select("path", "files", "path", "");
            let mut stmt = conn.prepare(&format!("{sql} ORDER BY path"))?;
            Ok(stmt
                .query_map(params_from_iter(args), |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?)
        };
        assert_eq!(
            select(Scope::Directory("M_od"))?,
            ["M_od/a.rs", "M_od/sub/b.rs"].map(native)
        );
        assert_eq!(
            select(Scope::File(&native("M_od/a.rs")))?,
            [native("M_od/a.rs")]
        );
        assert!(select(Scope::Empty)?.is_empty());
        Ok(())
    }

    #[test]
    fn tree_select_does_not_scan_unrelated_blocks() -> anyhow::Result<()> {
        let conn = Connection::open_in_memory()?;
        crate::catalog::init_schema(&conn)?;
        conn.execute_batch(
            &"INSERT INTO files VALUES ('src/a.rs', 0, 0, 0, ''), ('other/a.rs', 0, 0, 0, '');
             INSERT INTO blocks VALUES (1, 'a', 'src/a.rs', 'function', '', 0, 0, 0, '', '', 1);
             WITH RECURSIVE ids(i) AS (VALUES(2) UNION ALL SELECT i+1 FROM ids WHERE i<100)
             INSERT INTO blocks SELECT i, i, 'other/a.rs', 'function', '', 0, 0, 0, '', '', 1 FROM ids;"
                .replace('/', std::path::MAIN_SEPARATOR_STR),
        )?;
        let scope = Scope::Directory("src");
        let (sql, args) = scope.select("id, file, name, content", "blocks", "file", "");
        let mut stmt = conn.prepare(&sql)?;
        let ids = stmt
            .query_map(params_from_iter(args), |row| row.get::<_, i64>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        assert_eq!(ids, [1]);
        assert_eq!(stmt.get_status(StatementStatus::FullscanStep), 0);
        Ok(())
    }
}
