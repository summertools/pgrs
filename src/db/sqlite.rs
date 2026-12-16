//! SQLite engine backed by bundled SQLite via `rusqlite`.
//!
//! The blocking driver runs on `spawn_blocking`; a session owns one connection
//! behind a mutex so transactions and `last_insert_rowid()` behave as expected
//! across consecutive editor executions.

use std::fs::OpenOptions;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rusqlite::types::ValueRef;
use rusqlite::{Connection, ErrorCode, OpenFlags};

use crate::db::{
    Cell, CellKind, ColumnInfo, MAX_RESULT_BYTES, MAX_RESULT_ROWS, QueryError, QueryOutcome,
    QueryResult, Schema, TableData, TableInfo, TableKind, bounded_text,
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
    let (conn, read_only) =
        match Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE) {
            Ok(conn) => (conn, false),
            Err(rw_err) => {
                match Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY) {
                    Ok(conn) => (conn, true),
                    Err(_) => {
                        return Err(format!(
                            "Cannot open SQLite database {}: {rw_err}",
                            path.display()
                        ));
                    }
                }
            }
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

/// Create a brand-new, empty SQLite database file for the confirmed
/// "create new database" flow. The parent folder must already exist and the
/// target must not exist: `create_new(true)` guarantees an existing file is
/// never overwritten even if another process wins a race.
pub fn create_database(path: &Path) -> Result<PathBuf, String> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| "Enter a folder for the new SQLite database.".to_string())?;
    let parent_meta = std::fs::metadata(parent)
        .map_err(|_| format!("Parent folder does not exist: {}", parent.display()))?;
    if !parent_meta.is_dir() {
        return Err(format!("Parent is not a folder: {}", parent.display()));
    }
    if path.exists() {
        return Err(format!(
            "A file already exists at {}; refusing to overwrite it.",
            path.display()
        ));
    }
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = opts
        .open(path)
        .map_err(|e| format!("Could not create SQLite database {}: {e}", path.display()))?;
    drop(file);
    // A zero-byte file is accepted by SQLite as an empty database, but run a
    // VACUUM so the file immediately contains a valid SQLite header (and is
    // rejected if anything about the path/permissions is wrong). Any failure
    // removes the file we just created.
    let init = (|| -> Result<(), String> {
        let conn = Connection::open(path)
            .map_err(|e| format!("Could not initialize SQLite database: {e}"))?;
        conn.execute_batch("VACUUM;")
            .map_err(|e| format!("Could not initialize SQLite database: {e}"))?;
        Ok(())
    })();
    if let Err(e) = init {
        let _ = std::fs::remove_file(path);
        return Err(e);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()))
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
    let mode = if session.read_only {
        "read-only"
    } else {
        "read-write"
    };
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
        format!("0x{}… ({} bytes)", to_hex(&bytes[..24]), bytes.len())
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
        ValueRef::Text(bytes) => {
            Cell::text(bounded_text(String::from_utf8_lossy(bytes).into_owned()))
        }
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
        let (rows, truncated) = read_rows(&mut prepared, MAX_RESULT_ROWS, MAX_RESULT_BYTES)?;
        Ok(QueryResult {
            columns,
            rows,
            rows_affected: None,
            truncated,
            statement_preview: preview,
        })
    }
}

fn execute_blocking(
    session: &SqliteSession,
    statements: &[String],
    started: Instant,
) -> QueryOutcome {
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
    match tokio::task::spawn_blocking(move || execute_blocking(&session, &statements, started))
        .await
    {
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
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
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
        if let Ok(mut cstmt) = conn.prepare(&pragma)
            && let Ok(mut rows) = cstmt.query([])
        {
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

fn cell_to_pk_value(cell: &Cell, pk_name: &str) -> Result<rusqlite::types::Value, String> {
    match cell.kind {
        CellKind::Null => Ok(rusqlite::types::Value::Null),
        CellKind::Text => Ok(rusqlite::types::Value::Text(cell.raw().to_string())),
        CellKind::Number => {
            let raw = cell.raw().trim();
            if let Ok(i) = raw.parse::<i64>() {
                Ok(rusqlite::types::Value::Integer(i))
            } else if let Ok(f) = raw.parse::<f64>() {
                Ok(rusqlite::types::Value::Real(f))
            } else {
                Err(format!(
                    "Cannot bind numeric primary key \"{pk_name}\" for inline edit."
                ))
            }
        }
        CellKind::Blob => Err(format!(
            "Primary key column \"{pk_name}\" holds a BLOB; inline editing is not supported for this row. Use SQL instead."
        )),
    }
}

/// Update one cell using bound parameters. The caller (db::Session::update_cell)
/// has already validated that the table is editable and all primary-key cells
/// are present. `?1` is the new value (NULL or text, coerced by SQLite column
/// affinity), `?2..` are the original primary-key values.
#[allow(clippy::too_many_arguments)]
pub async fn update_cell(
    session: &Arc<SqliteSession>,
    table: &TableInfo,
    pk_cols: &[&ColumnInfo],
    row_columns: &[String],
    row: &[Cell],
    target_idx: usize,
    new_value: Option<&str>,
) -> Result<(), String> {
    let target_column = row_columns
        .get(target_idx)
        .ok_or_else(|| "Column is missing from the current rows.".to_string())?;
    let where_sql = pk_cols
        .iter()
        .enumerate()
        .map(|(i, pk)| format!("{} = ?{}", quote_ident(&pk.name), i + 2))
        .collect::<Vec<_>>()
        .join(" AND ");
    let sql = format!(
        "UPDATE {} SET {} = ?1 WHERE {where_sql}",
        table.qualified(),
        quote_ident(target_column)
    );
    let mut params: Vec<rusqlite::types::Value> = Vec::with_capacity(pk_cols.len() + 1);
    params.push(match new_value {
        None => rusqlite::types::Value::Null,
        Some(value) => rusqlite::types::Value::Text(value.to_string()),
    });
    for pk in pk_cols {
        let idx = row_columns
            .iter()
            .position(|c| c == &pk.name)
            .ok_or_else(|| format!("Primary key column \"{}\" is missing.", pk.name))?;
        let cell = row
            .get(idx)
            .ok_or_else(|| format!("Primary key column \"{}\" value is missing.", pk.name))?;
        params.push(cell_to_pk_value(cell, &pk.name)?);
    }
    let session = Arc::clone(session);
    tokio::task::spawn_blocking(move || -> Result<(), String> {
        let conn = session
            .conn
            .lock()
            .map_err(|_| "SQLite connection lock poisoned".to_string())?;
        let mut stmt = conn.prepare(&sql).map_err(|e| format_sqlite_error(&e))?;
        let changed = stmt
            .execute(rusqlite::params_from_iter(params.iter()))
            .map_err(|e| format_sqlite_error(&e))?;
        match changed {
            1 => Ok(()),
            0 => Err("No row was updated — it may have been deleted or its primary key changed since this page loaded. Refresh and try again.".to_string()),
            n => Err(format!(
                "Refused to update: the statement matched {n} rows (expected 1). Refresh and try again."
            )),
        }
    })
    .await
    .map_err(|e| format!("SQLite update task failed: {e}"))?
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

        let out = run_blocking(
            &session,
            "SELECT id, name, score, bio FROM users ORDER BY id;",
        );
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
        assert!(
            err.contains("Not a valid SQLite database") || err.contains("SQLite"),
            "{err}"
        );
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

    #[tokio::test]
    async fn create_database_creates_a_valid_sqlite_file_and_never_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fresh.db");
        let created = create_database(&path).unwrap();
        assert_eq!(created, std::fs::canonicalize(&path).unwrap());
        let bytes = std::fs::read(&path).unwrap();
        assert!(
            bytes.starts_with(b"SQLite format 3\0"),
            "missing SQLite header"
        );
        assert!(bytes.len() >= 4096);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        // A newly created DB opens and has an empty schema.
        let cfg = cfg_for(&path);
        let session = Arc::new(connect(&cfg).unwrap());
        assert!(
            crate::db::Session::Sqlite(session.clone())
                .load_schema()
                .await
                .unwrap()
                .tables
                .is_empty()
        );

        // Refuses to overwrite an existing file, even an empty one.
        let err = create_database(&path).unwrap_err();
        assert!(err.contains("already exists"), "{err}");
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        let empty = dir.path().join("empty.db");
        std::fs::write(&empty, b"").unwrap();
        assert!(
            create_database(&empty)
                .unwrap_err()
                .contains("already exists")
        );
        assert_eq!(std::fs::read(&empty).unwrap(), b"");

        // Missing parent directories are not created implicitly.
        let nested = dir.path().join("missing").join("x.db");
        let err = create_database(&nested).unwrap_err();
        assert!(err.contains("Parent folder does not exist"), "{err}");
        assert!(!nested.exists());
    }

    #[tokio::test]
    async fn update_cell_updates_exactly_one_row_via_primary_key() {
        use crate::db::TableKind;
        use crate::vault::DbKind;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("edit.db");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE items (id INTEGER PRIMARY KEY, code TEXT UNIQUE, qty INTEGER, note TEXT);
                 INSERT INTO items VALUES (1, 'a', 10, NULL), (2, 'b', 20, 'hello'), (3, 'c', 30, 'world');
                 CREATE TABLE pairs (a INTEGER, b TEXT, val TEXT, PRIMARY KEY (a, b));
                 INSERT INTO pairs VALUES (1, 'x', 'one'), (1, 'y', 'two'), (2, 'x', 'three');
                 CREATE TABLE nopk (v TEXT);
                 INSERT INTO nopk VALUES ('z');
                 CREATE VIEW item_view AS SELECT id, code FROM items;",
            )
            .unwrap();
        }
        let mut cfg = cfg_for(&path);
        cfg.kind = DbKind::Sqlite;
        let session = crate::db::Session::Sqlite(Arc::new(connect(&cfg).unwrap()));
        let schema = session.load_schema().await.unwrap();
        let items = schema.find(None, "items").unwrap();
        assert_eq!(items.kind, TableKind::Table);
        assert!(items.columns[0].primary_key);
        assert!(!items.columns[1].primary_key);
        assert!(items.columns[3].nullable);

        let data = session
            .load_table_data(items, None, Some(("id", false)), 100, 0)
            .await
            .unwrap();
        assert_eq!(data.total_rows, Some(3));
        let cols = data.columns.clone();
        let row1 = data.rows[0].clone(); // id=1
        let row2 = data.rows[1].clone(); // id=2

        // Update a regular text cell with quote characters (bound parameter).
        session
            .update_cell(items, &cols, &row2, "note", Some("updated 'quote' ✓"))
            .await
            .unwrap();
        // Set a nullable integer cell to NULL.
        session
            .update_cell(items, &cols, &row1, "qty", None)
            .await
            .unwrap();
        // Change another row's primary key value through the normal path.
        session
            .update_cell(items, &cols, &row2, "code", Some("z"))
            .await
            .unwrap();

        let conn = Connection::open(&path).unwrap();
        let note2: String = conn
            .query_row("SELECT note FROM items WHERE id = 2", [], |r| r.get(0))
            .unwrap();
        assert_eq!(note2, "updated 'quote' ✓");
        let qty1: Option<i64> = conn
            .query_row("SELECT qty FROM items WHERE id = 1", [], |r| r.get(0))
            .unwrap();
        assert!(qty1.is_none());
        let code2: String = conn
            .query_row("SELECT code FROM items WHERE id = 2", [], |r| r.get(0))
            .unwrap();
        assert_eq!(code2, "z");
        let code1: String = conn
            .query_row("SELECT code FROM items WHERE id = 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(code1, "a", "other rows must be untouched");

        // Editing the integer primary key to a new value works; old id disappears.
        let row3 = data.rows[2].clone(); // id=3
        session
            .update_cell(items, &cols, &row3, "id", Some("30"))
            .await
            .unwrap();
        let moved: i64 = conn
            .query_row("SELECT id FROM items WHERE code = 'c'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(moved, 30);

        // UNIQUE violation is reported cleanly and leaves data unchanged.
        let err = session
            .update_cell(items, &cols, &row2, "code", Some("a"))
            .await
            .unwrap_err();
        assert!(err.contains("UNIQUE"), "{err}");
        let unchanged: String = conn
            .query_row("SELECT code FROM items WHERE id = 2", [], |r| r.get(0))
            .unwrap();
        assert_eq!(unchanged, "z");

        // Stale primary key (row no longer exists) affects zero rows -> error.
        let mut stale = row2.clone();
        stale[0] = Cell::number("999");
        let err = session
            .update_cell(items, &cols, &stale, "note", Some("ghost"))
            .await
            .unwrap_err();
        assert!(err.contains("No row was updated"), "{err}");

        // NUL bytes are refused before touching SQLite.
        let err = session
            .update_cell(items, &cols, &row2, "note", Some("a\0b"))
            .await
            .unwrap_err();
        assert!(err.contains("NUL"), "{err}");

        // Composite primary keys use all key columns in WHERE.
        let pairs = schema.find(None, "pairs").unwrap();
        let pdata = session
            .load_table_data(pairs, None, None, 100, 0)
            .await
            .unwrap();
        let prow = pdata.rows[1].clone(); // (1, 'y', 'two')
        session
            .update_cell(pairs, &pdata.columns, &prow, "val", Some("TWO"))
            .await
            .unwrap();
        let val_y: String = conn
            .query_row("SELECT val FROM pairs WHERE a = 1 AND b = 'y'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(val_y, "TWO");
        let val_x: String = conn
            .query_row("SELECT val FROM pairs WHERE a = 1 AND b = 'x'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(val_x, "one");
        // Edit the text part of the composite key.
        session
            .update_cell(pairs, &pdata.columns, &prow, "b", Some("z"))
            .await
            .unwrap();
        let moved: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pairs WHERE a = 1 AND b = 'z' AND val = 'TWO'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(moved, 1);

        // Views, tables without primary keys and missing target rows are refused.
        let view = schema.find(None, "item_view").unwrap();
        let vdata = session
            .load_table_data(view, None, None, 100, 0)
            .await
            .unwrap();
        let err = session
            .update_cell(view, &vdata.columns, &vdata.rows[0], "code", Some("x"))
            .await
            .unwrap_err();
        assert!(err.contains("Views are read-only"), "{err}");
        let nopk = schema.find(None, "nopk").unwrap();
        let ndata = session
            .load_table_data(nopk, None, None, 100, 0)
            .await
            .unwrap();
        let err = session
            .update_cell(nopk, &ndata.columns, &ndata.rows[0], "v", Some("q"))
            .await
            .unwrap_err();
        assert!(err.contains("no primary key"), "{err}");
        let err = session
            .update_cell(items, &cols, &row2, "not_a_column", Some("x"))
            .await
            .unwrap_err();
        assert!(err.contains("not part of the table schema"), "{err}");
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
