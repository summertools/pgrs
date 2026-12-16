//! SQLite engine backed by bundled SQLite via `rusqlite`.
//!
//! The blocking driver runs on `spawn_blocking`; a session owns one connection
//! behind a mutex so transactions and `last_insert_rowid()` behave as expected
//! across consecutive editor executions.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rusqlite::types::ValueRef;
use rusqlite::{Connection, ErrorCode, OpenFlags};

use crate::db::{
    Cell, ColumnInfo, MAX_RESULT_BYTES, MAX_RESULT_ROWS, QueryError, QueryOutcome, QueryResult,
    Schema, TableData, TableInfo, TableKind, bounded_text,
};
use crate::sql::{compact_preview, quote_ident, to_hex};
use crate::vault::{ConnectionConfig, expand_tilde};

pub struct SqliteSession {
    pub conn: Mutex<Connection>,
    pub path: PathBuf,
    pub read_only: bool,
}

impl std::fmt::Debug for SqliteSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SqliteSession")
            .field("path", &self.path)
            .field("read_only", &self.read_only)
            .finish()
    }
}

fn open_connection(path: &Path) -> Result<(Connection, bool), String> {
    let meta = std::fs::metadata(path).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => format!("Database file not found: {}", path.display()),
        _ => format!("Cannot read database file {}: {e}", path.display()),
    })?;
    if !meta.is_file() {
        return Err(format!("Not a regular file: {}", path.display()));
    }

    // Prefer read-write, but still let people inspect read-only files. Never
    // pass CREATE: a typo in the path must not silently create an empty DB.
    let (conn, read_only) = match Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE) {
        Ok(conn) => (conn, false),
        Err(rw_err) => match Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY) {
            Ok(conn) => (conn, true),
            Err(_) => {
                return Err(format!(
                    "Cannot open SQLite database {}: {rw_err}",
                    path.display()
                ));
            }
        },
    };
    conn.busy_timeout(Duration::from_secs(5))
        .map_err(|e| format!("Cannot configure SQLite connection: {e}"))?;
    conn.set_prepared_statement_cache_capacity(64);
    // Opening a non-database file succeeds lazily; force SQLite to read page 1.
    conn.query_row("PRAGMA schema_version", [], |r| r.get::<_, i64>(0))
        .map_err(|e| {
            if e.sqlite_error_code() == Some(ErrorCode::NotADatabase) {
                format!("Not a valid SQLite database: {}", path.display())
            } else {
                format!("Cannot open SQLite database {}: {e}", path.display())
            }
        })?;
    Ok((conn, read_only))
}

pub fn connect(cfg: &ConnectionConfig) -> Result<SqliteSession, String> {
    let raw = cfg.path.trim();
    if raw.is_empty() {
        return Err("SQLite database path is empty".to_string());
    }
    let path = expand_tilde(raw);
    let (conn, read_only) = open_connection(&path)?;
    let canonical = std::fs::canonicalize(&path).unwrap_or(path);
    Ok(SqliteSession {
        conn: Mutex::new(conn),
        path: canonical,
        read_only,
    })
}

pub fn test_connection(cfg: &ConnectionConfig) -> Result<String, String> {
    let session = connect(cfg)?;
    let conn = session
        .conn
        .lock()
        .map_err(|_| "SQLite connection lock poisoned".to_string())?;
    let version: String = conn
        .query_row("SELECT sqlite_version()", [], |r| r.get(0))
        .map_err(|e| format!("SQLite error: {e}"))?;
    let mode = if session.read_only { "read-only" } else { "read-write" };
    Ok(format!(
        "Connected · SQLite {version} · {} ({mode})",
        session.path.display()
    ))
}

pub fn format_sqlite_error(err: &rusqlite::Error) -> String {
    match err {
        rusqlite::Error::SqliteFailure(code, msg) => {
            let detail = msg.clone().unwrap_or_else(|| code.to_string());
            format!("SQLite error: {detail}")
        }
        other => format!("SQLite error: {other}"),
    }
}

fn format_blob(bytes: &[u8]) -> String {
    if bytes.len() <= 64 {
        format!("X'{}'", to_hex(bytes))
    } else {
        format!(
            "0x{}… ({} bytes)",
            to_hex(&bytes[..24]),
            bytes.len()
        )
    }
}

pub fn cell_from_value(v: ValueRef<'_>) -> Cell {
    match v {
        ValueRef::Null => Cell::null(),
        ValueRef::Integer(i) => Cell::number(i.to_string()),
        ValueRef::Real(f) => {
            if f.is_nan() {
                Cell::text("NaN")
            } else if f == f64::INFINITY {
                Cell::text("Inf")
            } else if f == f64::NEG_INFINITY {
                Cell::text("-Inf")
            } else {
                Cell::number(format!("{f}"))
            }
        }
        ValueRef::Text(bytes) => Cell::text(bounded_text(
            String::from_utf8_lossy(bytes).into_owned(),
        )),
        ValueRef::Blob(bytes) => Cell::blob(format_blob(bytes)),
    }
}

fn columns_of(stmt: &rusqlite::Statement<'_>) -> Vec<String> {
    stmt.column_names()
        .enumerate()
        .map(|(i, name)| {
            if name.is_empty() {
                format!("column_{}", i + 1)
            } else {
                name.to_string()
            }
        })
        .collect()
}

fn read_rows(
    stmt: &mut rusqlite::Statement<'_>,
    cap: usize,
    max_bytes: usize,
) -> Result<(Vec<Vec<Cell>>, bool), rusqlite::Error> {
    let col_count = stmt.column_count();
    let mut rows = Vec::new();
    let mut used_bytes = 0usize;
    let mut truncated = false;
    let mut iter = stmt.query([])?;
    while let Some(row) = iter.next()? {
        if rows.len() >= cap {
            truncated = true;
            break;
        }
        let mut cells = Vec::with_capacity(col_count);
        let mut row_bytes = 0usize;
        for i in 0..col_count {
            let cell = cell_from_value(row.get_ref(i)?);
            row_bytes = row_bytes.saturating_add(cell.text.len());
            cells.push(cell);
        }
        if used_bytes.saturating_add(row_bytes) > max_bytes {
            truncated = true;
            break;
        }
        used_bytes += row_bytes;
        rows.push(cells);
    }
    Ok((rows, truncated))
}

fn execute_one(conn: &Connection, stmt: &str) -> Result<QueryResult, rusqlite::Error> {
    let mut prepared = conn.prepare(stmt)?;
    let preview = compact_preview(stmt, 120);
    if prepared.column_count() == 0 {
        let affected = prepared.execute([])?;
        Ok(QueryResult {
            columns: Vec::new(),
            rows: Vec::new(),
            rows_affected: Some(affected as u64),
            truncated: false,
            statement_preview: preview,
        })
    } else {
        let columns = columns_of(&prepared);
        let (rows, truncated) =
            read_rows(&mut prepared, MAX_RESULT_ROWS, MAX_RESULT_BYTES)?;
        Ok(QueryResult {
            columns,
            rows,
            rows_affected: None,
            truncated,
            statement_preview: preview,
        })
    }
}

fn execute_blocking(session: &SqliteSession, statements: &[String], started: Instant) -> QueryOutcome {
    let conn = match session.conn.lock() {
        Ok(c) => c,
        Err(_) => {
            return QueryOutcome {
                results: Vec::new(),
                error: Some(QueryError {
                    message: "SQLite connection lock poisoned".to_string(),
                    statement_index: None,
                    statement: None,
                }),
                elapsed_ms: started.elapsed().as_millis() as u64,
            };
        }
    };
    let mut results = Vec::new();
    let mut error = None;
    for (idx, stmt) in statements.iter().enumerate() {
        match execute_one(&conn, stmt) {
            Ok(result) => results.push(result),
            Err(e) => {
                error = Some(QueryError {
                    message: format_sqlite_error(&e),
                    statement_index: Some(idx),
                    statement: Some(compact_preview(stmt, 160)),
                });
                break;
            }
        }
    }
    QueryOutcome {
        results,
        error,
        elapsed_ms: started.elapsed().as_millis() as u64,
    }
}

pub async fn execute_script(
    session: &Arc<SqliteSession>,
    statements: &[String],
    started: Instant,
) -> QueryOutcome {
    // Cheap early exit for empty scripts.
    if statements.is_empty() {
        return QueryOutcome {
            elapsed_ms: started.elapsed().as_millis() as u64,
            ..Default::default()
        };
    }
    let session = Arc::clone(session);
    let statements = statements.to_vec();
    match tokio::task::spawn_blocking(move || execute_blocking(&session, &statements, started)).await {
        Ok(outcome) => outcome,
        Err(e) => QueryOutcome {
            results: Vec::new(),
            error: Some(QueryError {
                message: format!("SQLite execution task failed: {e}"),
                statement_index: None,
                statement: None,
            }),
            elapsed_ms: started.elapsed().as_millis() as u64,
        },
    }
}

fn load_schema_blocking(session: &SqliteSession) -> Result<Schema, String> {
    let conn = session
        .conn
        .lock()
        .map_err(|_| "SQLite connection lock poisoned".to_string())?;
    let mut stmt = conn
        .prepare(
            "SELECT name, type FROM sqlite_master \
             WHERE type IN ('table', 'view') AND name NOT LIKE 'sqlite_%' \
             ORDER BY CASE type WHEN 'table' THEN 0 ELSE 1 END, name COLLATE NOCASE",
        )
        .map_err(|e| format_sqlite_error(&e))?;
    let entries: Vec<(String, String)> = stmt
        .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))
        .map_err(|e| format_sqlite_error(&e))?
        .filter_map(|r| r.ok())
        .take(2000)
        .collect();
    drop(stmt);

    let mut tables = Vec::with_capacity(entries.len());
    for (name, kind) in entries {
        let kind = if kind == "view" {
            TableKind::View
        } else {
            TableKind::Table
        };
        let mut columns = Vec::new();
        // PRAGMA does not accept bound parameters for the table name; quoting
        // the identifier with doubled quotes keeps odd names safe.
        let pragma = format!("PRAGMA table_info({})", quote_ident(&name));
        if let Ok(mut cstmt) = conn.prepare(&pragma) {
            if let Ok(mut rows) = cstmt.query([]) {
                while let Ok(Some(row)) = rows.next() {
                    let col_name: String = row.get(1).unwrap_or_default();
                    let decl: String = row.get(2).unwrap_or_default();
                    let notnull: i64 = row.get(3).unwrap_or(0);
                    let pk: i64 = row.get(5).unwrap_or(0);
                    columns.push(ColumnInfo {
                        name: col_name,
                        data_type: if decl.trim().is_empty() {
                            "ANY".to_string()
                        } else {
                            decl
                        },
                        nullable: notnull == 0 && pk == 0,
                        primary_key: pk > 0,
                    });
                }
            }
        }
        tables.push(TableInfo {
            schema: None,
            name,
            kind,
            columns,
        });
    }
    Ok(Schema { tables })
}

pub async fn load_schema(session: &Arc<SqliteSession>) -> Result<Schema, String> {
    let session = Arc::clone(session);
    tokio::task::spawn_blocking(move || load_schema_blocking(&session))
        .await
        .map_err(|e| format!("SQLite schema task failed: {e}"))?
}

fn load_table_data_blocking(
    session: &SqliteSession,
    count_sql: &str,
    data_sql: &str,
) -> Result<TableData, String> {
    let conn = session
        .conn
        .lock()
        .map_err(|_| "SQLite connection lock poisoned".to_string())?;
    let total: i64 = conn
        .query_row(count_sql, [], |row| row.get(0))
        .map_err(|e| format_sqlite_error(&e))?;
    let mut stmt = conn
        .prepare(data_sql)
        .map_err(|e| format_sqlite_error(&e))?;
    let columns = columns_of(&stmt);
    let (rows, _) = read_rows(&mut stmt, MAX_RESULT_ROWS, MAX_RESULT_BYTES)
        .map_err(|e| format_sqlite_error(&e))?;
    Ok(TableData {
        columns,
        rows,
        total_rows: Some(total.max(0) as u64),
    })
}

pub async fn load_table_data(
    session: &Arc<SqliteSession>,
    count_sql: &str,
    data_sql: &str,
) -> Result<TableData, String> {
    let session = Arc::clone(session);
    let count_sql = count_sql.to_string();
    let data_sql = data_sql.to_string();
    tokio::task::spawn_blocking(move || load_table_data_blocking(&session, &count_sql, &data_sql))
        .await
        .map_err(|e| format!("SQLite table task failed: {e}"))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vault::DbKind;

    fn cfg_for(path: &Path) -> ConnectionConfig {
        let mut c = ConnectionConfig::new_sqlite("test", path.to_string_lossy());
        c.kind = DbKind::Sqlite;
        c
    }

    fn create_db(path: &Path) {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(
            "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL, score REAL, bio BLOB);
             INSERT INTO users (name, score, bio) VALUES ('Ada', 9.5, X'DEADBEEF'), ('Bob', NULL, NULL);
             CREATE VIEW top_users AS SELECT id, name FROM users WHERE score > 5;
             CREATE TABLE audit (msg TEXT);
             CREATE TRIGGER users_ai AFTER INSERT ON users BEGIN
                INSERT INTO audit (msg) VALUES ('added;' || NEW.name);
             END;",
        )
        .unwrap();
    }

    fn run_blocking(session: &SqliteSession, sql: &str) -> QueryOutcome {
        let statements = crate::sql::split_statements(sql, DbKind::Sqlite);
        execute_blocking(session, &statements, Instant::now())
    }

    #[test]
    fn schema_tables_views_columns() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        create_db(&path);
        let session = connect(&cfg_for(&path)).unwrap();
        let schema = load_schema_blocking(&session).unwrap();
        let names: Vec<String> = schema.tables.iter().map(|t| t.display_name()).collect();
        assert_eq!(names, vec!["audit", "users", "top_users"]);
        let users = schema.find(None, "users").unwrap();
        assert_eq!(users.kind, TableKind::Table);
        assert_eq!(users.columns.len(), 4);
        assert!(users.columns[0].primary_key);
        assert!(!users.columns[1].nullable);
        assert!(users.columns[2].nullable);
        let view = schema.find(None, "top_users").unwrap();
        assert_eq!(view.kind, TableKind::View);
        assert_eq!(view.columns.len(), 2);
    }

    #[test]
    fn execute_queries_commands_errors_and_text_protocol() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        create_db(&path);
        let session = connect(&cfg_for(&path)).unwrap();

        let out = run_blocking(&session, "SELECT id, name, score, bio FROM users ORDER BY id;");
        assert!(out.error.is_none());
        assert_eq!(out.results.len(), 1);
        let r = &out.results[0];
        assert_eq!(r.columns, vec!["id", "name", "score", "bio"]);
        assert_eq!(r.rows.len(), 2);
        assert_eq!(r.rows[0][0], Cell::number("1"));
        assert_eq!(r.rows[0][1], Cell::text("Ada"));
        assert_eq!(r.rows[0][2], Cell::number("9.5"));
        assert_eq!(r.rows[0][3], Cell::blob("X'DEADBEEF'"));
        assert_eq!(r.rows[1][2], Cell::null());
        assert!(r.rows_affected.is_none());

        // Multi-statement: command + command + query.
        let out = run_blocking(
            &session,
            "INSERT INTO users (name) VALUES ('Cyd'); UPDATE users SET score = 1 WHERE name='Bob'; SELECT COUNT(*) AS n FROM users;",
        );
        assert!(out.error.is_none(), "{:?}", out.error);
        assert_eq!(out.results.len(), 3);
        assert_eq!(out.results[0].rows_affected, Some(1));
        assert!(!out.results[0].is_tabular());
        assert_eq!(out.results[1].rows_affected, Some(1));
        assert_eq!(out.results[2].columns, vec!["n"]);
        assert_eq!(out.results[2].rows[0][0], Cell::number("3"));

        // Trigger body created and fired correctly (our splitter kept it whole).
        let out = run_blocking(&session, "SELECT msg FROM audit;");
        assert!(out.error.is_none(), "{:?}", out.error);
        assert_eq!(out.results[0].rows[0][0], Cell::text("added;Cyd"));

        // Error stops further statements and keeps earlier results.
        let out = run_blocking(&session, "SELECT 1 AS a; SELECT * FROM nope; SELECT 2;");
        assert_eq!(out.results.len(), 1);
        let err = out.error.unwrap();
        assert_eq!(err.statement_index, Some(1));
        assert!(err.message.contains("no such table"));
    }

    #[test]
    fn empty_query_has_no_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        create_db(&path);
        let session = connect(&cfg_for(&path)).unwrap();
        let out = run_blocking(&session, "  -- nothing\n");
        assert!(out.error.is_none());
        assert!(out.results.is_empty());
    }

    #[test]
    fn missing_file_is_not_created_and_non_db_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing.db");
        let err = connect(&cfg_for(&missing)).unwrap_err();
        assert!(err.contains("not found"), "{err}");
        assert!(!missing.exists());

        let bogus = dir.path().join("bogus.db");
        std::fs::write(&bogus, b"this is not a database file at all").unwrap();
        let err = connect(&cfg_for(&bogus)).unwrap_err();
        assert!(err.contains("Not a valid SQLite database") || err.contains("SQLite"), "{err}");
    }

    #[test]
    fn table_data_pagination_filter_sort() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        create_db(&path);
        let session = connect(&cfg_for(&path)).unwrap();
        let schema = load_schema_blocking(&session).unwrap();
        let users = schema.find(None, "users").unwrap();

        let (count_sql, data_sql) =
            crate::db::build_table_queries(users, None, Some(("name", false)), 1, 0);
        let data = load_table_data_blocking(&session, &count_sql, &data_sql).unwrap();
        assert_eq!(data.total_rows, Some(2));
        assert_eq!(data.columns, vec!["id", "name", "score", "bio"]);
        assert_eq!(data.rows.len(), 1);
        assert_eq!(data.rows[0][1], Cell::text("Ada"));

        let (count_sql, data_sql) =
            crate::db::build_table_queries(users, Some("name LIKE 'B%'"), None, 100, 0);
        let data = load_table_data_blocking(&session, &count_sql, &data_sql).unwrap();
        assert_eq!(data.total_rows, Some(1));
        assert_eq!(data.rows[0][1], Cell::text("Bob"));

        // A broken filter becomes a friendly SQL error, not a panic.
        let (count_sql, data_sql) =
            crate::db::build_table_queries(users, Some("no_such_col = 1"), None, 100, 0);
        let err = load_table_data_blocking(&session, &count_sql, &data_sql).unwrap_err();
        assert!(err.contains("no such column"), "{err}");
    }

    #[test]
    fn rows_are_capped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        create_db(&path);
        let session = connect(&cfg_for(&path)).unwrap();
        let sql = format!(
            "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM c WHERE x < {}) SELECT x FROM c;",
            MAX_RESULT_ROWS + 50
        );
        let out = run_blocking(&session, &sql);
        assert!(out.error.is_none());
        let r = &out.results[0];
        assert_eq!(r.rows.len(), MAX_RESULT_ROWS);
        assert!(r.truncated);
    }

    #[test]
    fn test_connection_reports_version() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        create_db(&path);
        let msg = test_connection(&cfg_for(&path)).unwrap();
        assert!(msg.contains("SQLite"));
        assert!(msg.contains("read-write"));
    }
}
