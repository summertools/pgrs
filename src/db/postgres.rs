//! PostgreSQL engine using `tokio-postgres` with rustls TLS verification.
//!
//! Queries use the simple-query text protocol so that every PostgreSQL type
//! (including enums, arrays, JSON, numeric, intervals, ...) can be displayed
//! without a giant `FromSql` matrix. Results arrive as a stream and are capped
//! at `MAX_RESULT_ROWS`.

use std::collections::HashMap;
use std::sync::{Arc, Once};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use tokio::task::JoinHandle;
use tokio_postgres::config::SslMode as PgSslMode;
use tokio_postgres::{Client, Config as PgConfig, NoTls, SimpleQueryMessage};
use tokio_postgres_rustls::MakeRustlsConnect;

use crate::db::{
    Cell, ColumnInfo, MAX_RESULT_BYTES, MAX_RESULT_ROWS, QueryError, QueryOutcome, QueryResult,
    Schema, TableData, TableInfo, TableKind, cell_from_pg_text, parse_count,
};
use crate::sql::compact_preview;
use crate::vault::{ConnectionConfig, SslMode};

pub struct PostgresSession {
    client: Arc<Client>,
    task: JoinHandle<()>,
}

#[allow(deprecated)]
fn install_crypto_provider() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        // Ignore the error: another library may already have installed a provider.
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

#[allow(deprecated)]
fn tls_connector() -> Result<MakeRustlsConnect, String> {
    install_crypto_provider();
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    // Also trust certificates installed in the OS store (corporate CAs, etc.).
    let native = rustls_native_certs::load_native_certs();
    let _ = roots.add_parsable_certificates(native.certs);
    let config = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(MakeRustlsConnect::new(config))
}

/// Format a PostgreSQL error, preserving DETAIL and HINT when the server sends them.
pub fn format_pg_error(err: &tokio_postgres::Error) -> String {
    if let Some(db) = err.as_db_error() {
        let mut out = format!("{}: {}", db.severity(), db.message());
        if let Some(detail) = db.detail()
            && !detail.trim().is_empty()
        {
            out.push_str("\nDETAIL: ");
            out.push_str(detail.trim());
        }
        if let Some(hint) = db.hint()
            && !hint.trim().is_empty()
        {
            out.push_str("\nHINT: ");
            out.push_str(hint.trim());
        }
        if let Some(pos) = db.position() {
            match pos {
                tokio_postgres::error::ErrorPosition::Original(n) => {
                    out.push_str(&format!("\nPOSITION: {n}"));
                }
                tokio_postgres::error::ErrorPosition::Internal { position, .. } => {
                    out.push_str(&format!("\nPOSITION: {position}"));
                }
            }
        }
        out
    } else {
        format!("PostgreSQL error: {err}")
    }
}

fn build_pg_config(cfg: &ConnectionConfig) -> Result<PgConfig, String> {
    if cfg.host.trim().is_empty() {
        return Err("PostgreSQL host is empty".to_string());
    }
    if cfg.database.trim().is_empty() {
        return Err("PostgreSQL database name is empty".to_string());
    }
    if cfg.user.trim().is_empty() {
        return Err("PostgreSQL user is empty".to_string());
    }
    if cfg.port == 0 {
        return Err("PostgreSQL port must be between 1 and 65535".to_string());
    }
    let mut pg = PgConfig::new();
    pg.host(cfg.host.trim())
        .port(cfg.port)
        .user(cfg.user.trim())
        .dbname(cfg.database.trim())
        .application_name("pgrs")
        .connect_timeout(Duration::from_secs(10));
    if !cfg.password.is_empty() {
        pg.password(cfg.password.as_bytes());
    }
    pg.ssl_mode(match cfg.ssl_mode {
        SslMode::Disable => PgSslMode::Disable,
        SslMode::Prefer => PgSslMode::Prefer,
        SslMode::Require => PgSslMode::Require,
    });
    Ok(pg)
}

async fn open_client(cfg: &ConnectionConfig) -> Result<(Arc<Client>, JoinHandle<()>), String> {
    let pg = build_pg_config(cfg)?;
    let endpoint = format!("{}:{}", cfg.host.trim(), cfg.port);
    if cfg.ssl_mode == SslMode::Disable {
        let (client, connection) = pg.connect(NoTls).await.map_err(|e| {
            format!(
                "Could not connect to PostgreSQL at {endpoint}: {}",
                format_pg_error(&e)
            )
        })?;
        let task = tokio::spawn(async move {
            // The connection future drives the socket. When it ends, pending
            // queries start returning "connection closed" errors.
            let _ = connection.await;
        });
        Ok((Arc::new(client), task))
    } else {
        let tls = tls_connector()?;
        let (client, connection) = pg.connect(tls).await.map_err(|e| {
            format!(
                "Could not connect to PostgreSQL at {endpoint} (TLS: {}): {}",
                cfg.ssl_mode.label(),
                format_pg_error(&e)
            )
        })?;
        let task = tokio::spawn(async move {
            let _ = connection.await;
        });
        Ok((Arc::new(client), task))
    }
}

pub async fn connect(cfg: &ConnectionConfig) -> Result<PostgresSession, String> {
    let (client, task) = open_client(cfg).await?;
    Ok(PostgresSession { client, task })
}

impl Drop for PostgresSession {
    fn drop(&mut self) {
        // All `Arc<Client>` references are gone by the time the session drops;
        // aborting the driver task releases the socket promptly.
        self.task.abort();
    }
}

pub async fn test_connection(cfg: &ConnectionConfig) -> Result<String, String> {
    let (client, task) = open_client(cfg).await?;
    let result = client
        .simple_query("SELECT current_setting('server_version'), current_database(), current_user")
        .await
        .map_err(|e| format!("PostgreSQL error: {}", format_pg_error(&e)));
    task.abort();
    let messages = result?;
    let (_, rows) = rows_from_messages(messages);
    if let Some(row) = rows.first() {
        let version = row.first().and_then(|v| v.clone()).unwrap_or_default();
        let db = row.get(1).and_then(|v| v.clone()).unwrap_or_default();
        let user = row.get(2).and_then(|v| v.clone()).unwrap_or_default();
        Ok(format!(
            "Connected · PostgreSQL {version} · database {db} as {user}"
        ))
    } else {
        Ok("Connected · PostgreSQL".to_string())
    }
}

fn rows_from_messages(
    messages: Vec<SimpleQueryMessage>,
) -> (Vec<String>, Vec<Vec<Option<String>>>) {
    let mut columns = Vec::new();
    let mut rows = Vec::new();
    for msg in messages {
        match msg {
            SimpleQueryMessage::RowDescription(cols) => {
                columns = cols.iter().map(|c| c.name().to_string()).collect();
            }
            SimpleQueryMessage::Row(row) => {
                if columns.is_empty() {
                    columns = row.columns().iter().map(|c| c.name().to_string()).collect();
                }
                let mut cells = Vec::with_capacity(row.len());
                for i in 0..row.len() {
                    cells.push(row.try_get(i).ok().flatten().map(|s| s.to_string()));
                }
                rows.push(cells);
            }
            SimpleQueryMessage::CommandComplete(_) => {}
            _ => {}
        }
    }
    (columns, rows)
}

const TABLES_SQL: &str = "\
SELECT n.nspname::text AS schema, c.relname::text AS name,
       CASE WHEN c.relkind IN ('v', 'm') THEN 'view' ELSE 'table' END AS kind
FROM pg_class c
JOIN pg_namespace n ON n.oid = c.relnamespace
WHERE c.relkind IN ('r', 'p', 'v', 'm', 'f')
  AND n.nspname NOT IN ('pg_catalog', 'information_schema')
  AND n.nspname NOT LIKE 'pg_toast%'
  AND n.nspname NOT LIKE 'pg_temp_%'
ORDER BY n.nspname, c.relname";

const COLUMNS_SQL: &str = "\
SELECT n.nspname::text AS schema, c.relname::text AS table_name,
       a.attname::text AS column_name,
       format_type(a.atttypid, a.atttypmod) AS data_type,
       (NOT a.attnotnull)::text AS nullable,
       EXISTS (
           SELECT 1 FROM pg_index i
           WHERE i.indrelid = c.oid
             AND i.indisprimary
             AND a.attnum = ANY(i.indkey)
       )::text AS is_primary_key
FROM pg_attribute a
JOIN pg_class c ON c.oid = a.attrelid
JOIN pg_namespace n ON n.oid = c.relnamespace
WHERE a.attnum > 0 AND NOT a.attisdropped
  AND c.relkind IN ('r', 'p', 'v', 'm', 'f')
  AND n.nspname NOT IN ('pg_catalog', 'information_schema')
  AND n.nspname NOT LIKE 'pg_toast%'
  AND n.nspname NOT LIKE 'pg_temp_%'
ORDER BY n.nspname, c.relname, a.attnum";

pub async fn load_schema(session: &PostgresSession) -> Result<Schema, String> {
    let messages = session
        .client
        .simple_query(TABLES_SQL)
        .await
        .map_err(|e| format!("PostgreSQL schema error: {}", format_pg_error(&e)))?;
    let (_, table_rows) = rows_from_messages(messages);
    let mut tables: Vec<TableInfo> = Vec::with_capacity(table_rows.len());
    let mut index: HashMap<(String, String), usize> = HashMap::new();
    for row in table_rows {
        if row.len() < 3 {
            continue;
        }
        let schema = row[0].clone().unwrap_or_default();
        let name = row[1].clone().unwrap_or_default();
        let kind = match row[2].as_deref() {
            Some("view") => TableKind::View,
            _ => TableKind::Table,
        };
        let key = (schema.clone(), name.clone());
        if index.contains_key(&key) {
            continue;
        }
        index.insert(key, tables.len());
        tables.push(TableInfo {
            schema: if schema.is_empty() {
                None
            } else {
                Some(schema)
            },
            name,
            kind,
            columns: Vec::new(),
        });
    }

    let messages = session
        .client
        .simple_query(COLUMNS_SQL)
        .await
        .map_err(|e| format!("PostgreSQL schema error: {}", format_pg_error(&e)))?;
    let (_, column_rows) = rows_from_messages(messages);
    for row in column_rows {
        if row.len() < 5 {
            continue;
        }
        let schema = row[0].clone().unwrap_or_default();
        let table = row[1].clone().unwrap_or_default();
        if let Some(&idx) = index.get(&(schema, table)) {
            // `::text` casts render booleans as "true"/"false" (wire-format
            // `bool` columns arrive as "t"/"f"); accept both.
            let as_bool = |v: Option<&str>| {
                matches!(
                    v.map(str::to_ascii_lowercase).as_deref(),
                    Some("t") | Some("true") | Some("1")
                )
            };
            let primary_key = as_bool(row.get(5).and_then(|v| v.as_deref()));
            // Primary key columns are implicitly NOT NULL in PostgreSQL even
            // when `attnotnull` was not set explicitly (e.g. some domains).
            let nullable = if primary_key {
                false
            } else {
                as_bool(row[4].as_deref())
            };
            tables[idx].columns.push(ColumnInfo {
                name: row[2].clone().unwrap_or_default(),
                data_type: row[3].clone().unwrap_or_else(|| "any".to_string()),
                nullable,
                primary_key,
            });
        }
    }
    Ok(Schema { tables })
}

async fn execute_pg_statement(client: &Client, stmt: &str) -> Result<QueryResult, String> {
    // The stream lives inside this block so that leaving it (including via a
    // truncated result) drops the stream and lets the connection driver drain
    // the rest of the server response in the background.
    let (columns, rows, affected, truncated) = {
        let stream = client
            .simple_query_raw(stmt)
            .await
            .map_err(|e| format_pg_error(&e))?;
        futures_util::pin_mut!(stream);
        let mut columns: Vec<String> = Vec::new();
        let mut rows: Vec<Vec<Cell>> = Vec::new();
        let mut affected: u64 = 0;
        let mut truncated = false;
        let mut used_bytes = 0usize;

        loop {
            match stream.next().await {
                Some(Ok(SimpleQueryMessage::RowDescription(cols))) => {
                    columns = cols.iter().map(|c| c.name().to_string()).collect();
                }
                Some(Ok(SimpleQueryMessage::Row(row))) => {
                    if rows.len() >= MAX_RESULT_ROWS {
                        truncated = true;
                        break;
                    }
                    if columns.is_empty() {
                        columns = row.columns().iter().map(|c| c.name().to_string()).collect();
                    }
                    let mut cells = Vec::with_capacity(row.len());
                    for i in 0..row.len() {
                        match row.try_get(i) {
                            Ok(Some(value)) => cells.push(cell_from_pg_text(value)),
                            Ok(None) => cells.push(Cell::null()),
                            Err(e) => {
                                return Err(format!("PostgreSQL could not decode a value: {e}"));
                            }
                        }
                    }
                    let row_bytes: usize = cells.iter().map(|c| c.text.len()).sum();
                    if used_bytes.saturating_add(row_bytes) > MAX_RESULT_BYTES {
                        truncated = true;
                        break;
                    }
                    used_bytes += row_bytes;
                    rows.push(cells);
                }
                Some(Ok(SimpleQueryMessage::CommandComplete(n))) => {
                    affected = n;
                }
                Some(Ok(_)) => {}
                Some(Err(e)) => return Err(format_pg_error(&e)),
                None => break,
            }
        }
        (columns, rows, affected, truncated)
    };

    let preview = compact_preview(stmt, 120);
    if columns.is_empty() {
        Ok(QueryResult {
            columns,
            rows: Vec::new(),
            rows_affected: Some(affected),
            truncated: false,
            statement_preview: preview,
        })
    } else {
        Ok(QueryResult {
            columns,
            rows,
            rows_affected: None,
            truncated,
            statement_preview: preview,
        })
    }
}

pub async fn execute_script(
    session: &PostgresSession,
    statements: &[String],
    started: Instant,
) -> QueryOutcome {
    let mut results = Vec::new();
    let mut error = None;
    for (idx, stmt) in statements.iter().enumerate() {
        match execute_pg_statement(&session.client, stmt).await {
            Ok(result) => results.push(result),
            Err(message) => {
                error = Some(QueryError {
                    message,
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

pub async fn load_table_data(
    session: &PostgresSession,
    count_sql: &str,
    data_sql: &str,
) -> Result<TableData, String> {
    let count_messages = session
        .client
        .simple_query(count_sql)
        .await
        .map_err(|e| format!("PostgreSQL error: {}", format_pg_error(&e)))?;
    let (_, count_rows) = rows_from_messages(count_messages);
    let total = count_rows
        .first()
        .and_then(|r| r.first())
        .and_then(|v| v.as_deref())
        .and_then(|s| parse_count(&Cell::text(s)));

    let result = execute_pg_statement(&session.client, data_sql).await?;
    Ok(TableData {
        columns: result.columns,
        rows: result.rows,
        total_rows: total,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vault::DbKind;

    #[test]
    fn invalid_configs_are_rejected_before_network() {
        let mut cfg = ConnectionConfig::new_postgres("bad");
        cfg.host.clear();
        assert!(build_pg_config(&cfg).unwrap_err().contains("host"));

        let mut cfg = ConnectionConfig::new_postgres("bad");
        cfg.database.clear();
        assert!(build_pg_config(&cfg).unwrap_err().contains("database"));

        let mut cfg = ConnectionConfig::new_postgres("bad");
        cfg.database = "app".into();
        cfg.user.clear();
        assert!(build_pg_config(&cfg).unwrap_err().contains("user"));

        let mut cfg = ConnectionConfig::new_postgres("bad");
        cfg.database = "app".into();
        cfg.user = "alice".into();
        cfg.port = 0;
        assert!(build_pg_config(&cfg).unwrap_err().contains("port"));
    }

    #[test]
    fn config_maps_ssl_modes_and_password() {
        let mut cfg = ConnectionConfig::new_postgres("ok");
        cfg.kind = DbKind::Postgres;
        cfg.host = " db.example ".into();
        cfg.database = "app".into();
        cfg.user = "alice".into();
        cfg.password = "pw".into();
        cfg.ssl_mode = SslMode::Require;
        let pg = build_pg_config(&cfg).unwrap();
        assert_eq!(pg.get_ssl_mode(), PgSslMode::Require);
        assert_eq!(pg.get_hosts().len(), 1);
        assert_eq!(pg.get_ports(), &[5432]);
        assert_eq!(pg.get_user(), Some("alice"));
        assert_eq!(pg.get_dbname(), Some("app"));
    }

    #[tokio::test]
    async fn connect_to_closed_port_reports_error_quickly() {
        let mut cfg = ConnectionConfig::new_postgres("local");
        cfg.host = "127.0.0.1".into();
        cfg.port = 1; // almost certainly closed
        cfg.database = "postgres".into();
        cfg.user = "postgres".into();
        cfg.ssl_mode = SslMode::Disable;
        let err = connect(&cfg).await.err().expect("connection should fail");
        assert!(err.contains("Could not connect to PostgreSQL"), "{err}");
    }
}
