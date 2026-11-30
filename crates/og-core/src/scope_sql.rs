//! Case-sensitive scope comparisons over the catalog's BINARY path indexes.

pub(crate) enum PathScope<'a> {
    All,
    File(&'a str),
    Tree { prefix: &'a str, separator: u8 },
}

impl PathScope<'_> {
    /// SQL fragments must be trusted; `filter` is empty or starts with ` AND `.
    /// The tree separator must be an ASCII path separator (`/` or `\\`).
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
            Self::Tree { prefix, separator } => {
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
    use rusqlite::{Connection, StatementStatus, params_from_iter};

    use crate::scope_sql::PathScope;

    #[test]
    fn tree_select_does_not_scan_unrelated_blocks() -> anyhow::Result<()> {
        let conn = Connection::open_in_memory()?;
        crate::catalog::init_schema(&conn)?;
        conn.execute_batch(
            "INSERT INTO files VALUES ('src/a.rs', 0, 0, 0, ''), ('other/a.rs', 0, 0, 0, '');
             INSERT INTO blocks VALUES (1, 'a', 'src/a.rs', 'function', '', 0, 0, '', '', 1);
             WITH RECURSIVE ids(i) AS (VALUES(2) UNION ALL SELECT i+1 FROM ids WHERE i<100)
             INSERT INTO blocks SELECT i, i, 'other/a.rs', 'function', '', 0, 0, '', '', 1 FROM ids;",
        )?;
        let scope = PathScope::Tree {
            prefix: "src",
            separator: b'/',
        };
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
