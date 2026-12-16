//! Database engines. Both drivers expose the same small async surface:
//! schema discovery, script execution and paginated table browsing.

pub mod postgres;
pub mod sqlite;

use std::sync::Arc;
use std::time::Instant;

use crate::sql::{pg_text_literal, qualified_table, quote_ident, trim_trailing_semicolon};
use crate::vault::{ConnectionConfig, DbKind};

/// A single result grid is capped so a careless `SELECT *` cannot exhaust memory.
pub const MAX_RESULT_ROWS: usize = 10_000;
/// Total text payload cap per statement/page, in addition to the row cap.
pub const MAX_RESULT_BYTES: usize = 64 * 1024 * 1024;
/// Very large individual text values are truncated for display/copy safety.
pub const MAX_CELL_TEXT_BYTES: usize = 1024 * 1024;
/// Rows fetched per page in the table browser.
pub const PAGE_SIZE: u32 = 100;

/// Bound an individual text cell at `MAX_CELL_TEXT_BYTES`.
pub fn bounded_text(mut text: String) -> String {
    if text.len() <= MAX_CELL_TEXT_BYTES {
        return text;
    }
    let original = text.len();
    let mut end = MAX_CELL_TEXT_BYTES;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    text.push_str(&format!(
        "\n… [value truncated for display: {original} bytes]"
    ));
    text
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CellKind {
    Null,
    Text,
    Number,
    Blob,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cell {
    pub kind: CellKind,
    pub text: String,
}

impl Cell {
    pub fn null() -> Self {
        Self {
            kind: CellKind::Null,
            text: String::new(),
        }
    }

    pub fn text(text: impl Into<String>) -> Self {
        Self {
            kind: CellKind::Text,
            text: text.into(),
        }
    }

    pub fn number(text: impl Into<String>) -> Self {
        Self {
            kind: CellKind::Number,
            text: text.into(),
        }
    }

    pub fn blob(text: impl Into<String>) -> Self {
        Self {
            kind: CellKind::Blob,
            text: text.into(),
        }
    }

    pub fn is_null(&self) -> bool {
        self.kind == CellKind::Null
    }

    /// Text shown inside a grid: `NULL` for SQL NULL.
    pub fn display(&self) -> &str {
        if self.is_null() { "NULL" } else { &self.text }
    }

    /// Raw text for copying/exporting: empty string for SQL NULL.
    pub fn raw(&self) -> &str {
        if self.is_null() { "" } else { &self.text }
    }
}

#[derive(Clone, Debug)]
pub struct QueryResult {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Cell>>,
    /// `Some(n)` for statements without a row set (INSERT/UPDATE/DDL/...).
    pub rows_affected: Option<u64>,
    pub truncated: bool,
    pub statement_preview: String,
}

impl QueryResult {
    pub fn is_tabular(&self) -> bool {
        !self.columns.is_empty()
    }

    pub fn row_count(&self) -> usize {
        self.rows.len()
    }

    pub fn affected_text(&self) -> String {
        match self.rows_affected {
            Some(1) => "1 row affected".to_string(),
            Some(n) => format!("{n} rows affected"),
            None => String::new(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct QueryError {
    pub message: String,
    pub statement_index: Option<usize>,
    pub statement: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct QueryOutcome {
    pub results: Vec<QueryResult>,
    pub error: Option<QueryError>,
    pub elapsed_ms: u64,
}

impl QueryOutcome {
    pub fn statement_count(&self) -> usize {
        self.results.len() + usize::from(self.error.is_some())
    }

    pub fn summary(&self) -> String {
        if let Some(err) = &self.error {
            let first = err.message.lines().next().unwrap_or("error");
            return first.to_string();
        }
        let mut rows = 0u64;
        let mut affected = 0u64;
        for r in &self.results {
            if r.is_tabular() {
                rows += r.rows.len() as u64;
            } else if let Some(n) = r.rows_affected {
                affected += n;
            }
        }
        if rows > 0 || self.results.iter().any(|r| r.is_tabular()) {
            format!("{rows} rows")
        } else {
            format!("{affected} rows affected")
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TableKind {
    Table,
    View,
}

impl TableKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Table => "table",
            Self::View => "view",
        }
    }
}

#[derive(Clone, Debug)]
pub struct ColumnInfo {
    pub name: String,
    pub data_type: String,
    pub nullable: bool,
    pub primary_key: bool,
}

#[derive(Clone, Debug)]
pub struct TableInfo {
    pub schema: Option<String>,
    pub name: String,
    pub kind: TableKind,
    pub columns: Vec<ColumnInfo>,
}

impl TableInfo {
    pub fn qualified(&self) -> String {
        qualified_table(self.schema.as_deref(), &self.name)
    }

    /// Unique key for data tabs.
    pub fn key(&self) -> String {
        format!("{}.{}", self.schema.as_deref().unwrap_or(""), self.name)
    }

    /// Sidebar label: `schema.name` for PostgreSQL, plain name for SQLite.
    pub fn display_name(&self) -> String {
        match &self.schema {
            Some(s) if !s.is_empty() => format!("{s}.{}", self.name),
            _ => self.name.clone(),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Schema {
    pub tables: Vec<TableInfo>,
}

impl Schema {
    pub fn find(&self, schema: Option<&str>, name: &str) -> Option<&TableInfo> {
        self.tables
            .iter()
            .find(|t| t.name == name && t.schema.as_deref() == schema)
    }

    /// Compact schema description used as context for local AI tools. It
    /// contains object definitions only — never connection secrets or rows.
    pub fn describe_for_ai(&self, max_chars: usize) -> String {
        let mut out = String::new();
        for (shown, table) in self.tables.iter().enumerate() {
            let mut block = String::new();
            match table.kind {
                TableKind::Table => block.push_str("TABLE "),
                TableKind::View => block.push_str("VIEW "),
            }
            block.push_str(&table.display_name());
            block.push_str(" (");
            if table.columns.is_empty() {
                block.push_str("columns unknown");
            } else {
                for (i, col) in table.columns.iter().enumerate() {
                    if i > 0 {
                        block.push_str(", ");
                    }
                    block.push_str(&col.name);
                    if !col.data_type.is_empty() {
                        block.push(' ');
                        block.push_str(&col.data_type);
                    }
                    if col.primary_key {
                        block.push_str(" PK");
                    }
                    if !col.nullable && !col.primary_key {
                        block.push_str(" NOT NULL");
                    }
                }
            }
            block.push_str(")\n");
            if out.chars().count() + block.chars().count() > max_chars {
                let remaining = self.tables.len().saturating_sub(shown);
                out.push_str(&format!(
                    "-- ... and {remaining} more objects (truncated)\n"
                ));
                break;
            }
            out.push_str(&block);
        }
        if out.is_empty() {
            out.push_str("-- No tables or views found (or schema not loaded yet).\n");
        }
        out
    }
}

#[derive(Clone, Debug)]
pub struct TableData {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Cell>>,
    pub total_rows: Option<u64>,
}

// ---------------------------------------------------------------------------
// Session dispatch
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub enum Session {
    Sqlite(Arc<sqlite::SqliteSession>),
    Postgres(Arc<postgres::PostgresSession>),
}

impl Session {
    pub fn kind(&self) -> DbKind {
        match self {
            Self::Sqlite(_) => DbKind::Sqlite,
            Self::Postgres(_) => DbKind::Postgres,
        }
    }

    pub async fn load_schema(&self) -> Result<Schema, String> {
        match self {
            Self::Sqlite(s) => sqlite::load_schema(s).await,
            Self::Postgres(p) => postgres::load_schema(p).await,
        }
    }

    pub async fn execute(&self, sql: &str) -> QueryOutcome {
        let started = Instant::now();
        let dialect = self.kind();
        let statements = crate::sql::split_statements(sql, dialect);
        if statements.is_empty() {
            return QueryOutcome {
                results: Vec::new(),
                error: None,
                elapsed_ms: started.elapsed().as_millis() as u64,
            };
        }

        match self {
            Self::Sqlite(s) => sqlite::execute_script(s, &statements, started).await,
            Self::Postgres(p) => postgres::execute_script(p, &statements, started).await,
        }
    }

    /// Update exactly one cell of one row. The row is identified by *all*
    /// primary-key columns from the loaded page; views, tables without a
    /// primary key, and rows with BLOB/NULL primary keys are refused. SQLite
    /// uses bound parameters; PostgreSQL uses safely escaped `E'...'` literals
    /// with quoted identifiers and verifies that exactly one row matched.
    pub async fn update_cell(
        &self,
        table: &TableInfo,
        row_columns: &[String],
        row: &[Cell],
        target_column: &str,
        new_value: Option<&str>,
    ) -> Result<(), String> {
        if table.kind != TableKind::Table {
            return Err(
                "Views are read-only. Edit the underlying table with SQL instead.".to_string(),
            );
        }
        let pk_cols: Vec<&ColumnInfo> = table.columns.iter().filter(|c| c.primary_key).collect();
        if pk_cols.is_empty() {
            return Err(
                "This table has no primary key; inline editing is disabled for safety. Use SQL instead."
                    .to_string(),
            );
        }
        if !table.columns.iter().any(|c| c.name == target_column) {
            return Err(format!(
                "Column \"{target_column}\" is not part of the table schema. Refresh the page and try again."
            ));
        }
        let Some(target_idx) = row_columns.iter().position(|c| c == target_column) else {
            return Err(format!(
                "Column \"{target_column}\" is missing from the current rows. Refresh the page and try again."
            ));
        };
        if target_idx >= row.len() {
            return Err("Row data is incomplete. Refresh the page and try again.".to_string());
        }
        let mut pk_indexes = Vec::with_capacity(pk_cols.len());
        for pk in &pk_cols {
            let Some(idx) = row_columns.iter().position(|c| c == &pk.name) else {
                return Err(format!(
                    "Primary key column \"{}\" is missing from the current rows; refresh and try again.",
                    pk.name
                ));
            };
            let Some(cell) = row.get(idx) else {
                return Err(format!(
                    "Row data for primary key \"{}\" is missing; refresh and try again.",
                    pk.name
                ));
            };
            if cell.is_null() {
                return Err(format!(
                    "Primary key column \"{}\" is NULL in this row; edit it with SQL instead.",
                    pk.name
                ));
            }
            if cell.kind == CellKind::Blob {
                return Err(format!(
                    "Primary key column \"{}\" holds a BLOB value; inline editing is not supported for this row. Use SQL instead.",
                    pk.name
                ));
            }
            pk_indexes.push(idx);
        }
        if let Some(value) = new_value
            && value.contains('\0')
        {
            return Err("NUL bytes are not supported in inline cell edits.".to_string());
        }
        match self {
            Self::Sqlite(s) => {
                sqlite::update_cell(s, table, &pk_cols, row_columns, row, target_idx, new_value)
                    .await
            }
            Self::Postgres(_) => {
                let qual = table.qualified();
                let set_expr = match new_value {
                    None => "NULL".to_string(),
                    Some(value) => pg_text_literal(value),
                };
                // Bind WHERE conditions to the snapshot values of every
                // primary-key column. Using IS NOT DISTINCT FROM would also
                // match NULLs, but PK NULLs were rejected above.
                let mut conditions = Vec::with_capacity(pk_cols.len());
                for (pk, &idx) in pk_cols.iter().zip(pk_indexes.iter()) {
                    let cell = &row[idx];
                    if cell.is_null() {
                        return Err(format!(
                            "Primary key column \"{}\" is NULL in this row; edit it with SQL instead.",
                            pk.name
                        ));
                    }
                    conditions.push(format!(
                        "{} = {}",
                        quote_ident(&pk.name),
                        pg_text_literal(cell.raw())
                    ));
                }
                let sql = format!(
                    "UPDATE {qual} SET {} = {set_expr} WHERE {}",
                    quote_ident(target_column),
                    conditions.join(" AND ")
                );
                let outcome = self.execute(&sql).await;
                if let Some(err) = outcome.error {
                    return Err(err.message);
                }
                let affected = outcome
                    .results
                    .first()
                    .and_then(|result| result.rows_affected);
                match affected {
                    Some(1) => Ok(()),
                    Some(0) => Err(
                        "No row was updated — it may have been deleted or its primary key changed since this page loaded. Refresh and try again."
                            .to_string(),
                    ),
                    Some(n) => Err(format!(
                        "Refused to update: the statement matched {n} rows (expected 1). Refresh and try again."
                    )),
                    None => Err(
                        "Unexpected database response while updating the cell.".to_string()
                    ),
                }
            }
        }
    }

    pub async fn load_table_data(
        &self,
        table: &TableInfo,
        filter: Option<&str>,
        sort: Option<(&str, bool)>,
        limit: u32,
        offset: u64,
    ) -> Result<TableData, String> {
        let (count_sql, data_sql) = build_table_queries(table, filter, sort, limit, offset);
        match self {
            Self::Sqlite(s) => sqlite::load_table_data(s, &count_sql, &data_sql).await,
            Self::Postgres(p) => postgres::load_table_data(p, &count_sql, &data_sql).await,
        }
    }
}

/// Connect to a profile from the vault. The password is used only for this
/// connection attempt and is never logged or written elsewhere.
pub async fn connect(config: &ConnectionConfig) -> Result<Session, String> {
    match config.kind {
        DbKind::Sqlite => {
            let cfg = config.clone();
            let session = tokio::task::spawn_blocking(move || sqlite::connect(&cfg))
                .await
                .map_err(|e| format!("SQLite connection task failed: {e}"))??;
            Ok(Session::Sqlite(Arc::new(session)))
        }
        DbKind::Postgres => {
            let session = postgres::connect(config).await?;
            Ok(Session::Postgres(Arc::new(session)))
        }
    }
}

/// Test a connection and return a short description of the server.
pub async fn test_connection(config: &ConnectionConfig) -> Result<String, String> {
    match config.kind {
        DbKind::Sqlite => {
            let cfg = config.clone();
            tokio::task::spawn_blocking(move || sqlite::test_connection(&cfg))
                .await
                .map_err(|e| format!("SQLite test task failed: {e}"))?
        }
        DbKind::Postgres => postgres::test_connection(config).await,
    }
}

/// Build the `COUNT(*)` and paginated `SELECT *` statements for the browser.
/// `filter` is treated as a raw SQL `WHERE` expression written by the user.
pub fn build_table_queries(
    table: &TableInfo,
    filter: Option<&str>,
    sort: Option<(&str, bool)>,
    limit: u32,
    offset: u64,
) -> (String, String) {
    let qual = table.qualified();
    let mut where_clause = String::new();
    if let Some(f) = filter {
        let trimmed = trim_trailing_semicolon(f);
        if !trimmed.is_empty() {
            // Newlines around the expression keep a trailing `-- comment` from
            // swallowing the closing parenthesis.
            where_clause = format!(" WHERE (\n{trimmed}\n)");
        }
    }
    let order = match sort {
        Some((col, desc)) => format!(
            " ORDER BY {} {}",
            quote_ident(col),
            if desc { "DESC" } else { "ASC" }
        ),
        None => String::new(),
    };
    let count_sql = format!("SELECT COUNT(*) FROM {qual}{where_clause}");
    let data_sql =
        format!("SELECT * FROM {qual}{where_clause}{order} LIMIT {limit} OFFSET {offset}");
    (count_sql, data_sql)
}

/// Parse a count result from either engine.
pub fn parse_count(cell: &Cell) -> Option<u64> {
    cell.raw().trim().parse::<u64>().ok()
}

/// Heuristic cell classification for PostgreSQL's text-protocol values.
pub fn cell_from_pg_text(s: &str) -> Cell {
    if s.len() > MAX_CELL_TEXT_BYTES {
        return Cell::text(bounded_text(s.to_string()));
    }
    let t = s.trim();
    if !t.is_empty() && t.len() <= 24 {
        if t.parse::<i64>().is_ok() {
            return Cell::number(s);
        }
        if let Ok(f) = t.parse::<f64>()
            && (t.contains('.') || t.contains('e') || t.contains('E'))
            && f.is_finite()
        {
            return Cell::number(s);
        }
    }
    Cell::text(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table() -> TableInfo {
        TableInfo {
            schema: Some("public".into()),
            name: "we\"ird".into(),
            kind: TableKind::Table,
            columns: vec![],
        }
    }

    #[test]
    fn table_query_builder_quotes_identifiers_and_wraps_filter() {
        let (count, data) = build_table_queries(
            &table(),
            Some("status = 'active' -- only active;"),
            Some(("na\"me", true)),
            100,
            200,
        );
        assert_eq!(
            count,
            "SELECT COUNT(*) FROM \"public\".\"we\"\"ird\" WHERE (\nstatus = 'active' -- only active\n)"
        );
        assert!(data.contains("ORDER BY \"na\"\"me\" DESC LIMIT 100 OFFSET 200"));
        assert!(data.contains("status = 'active' -- only active\n)"));

        let (count, data) = build_table_queries(&table(), None, None, 50, 0);
        assert_eq!(count, "SELECT COUNT(*) FROM \"public\".\"we\"\"ird\"");
        assert_eq!(
            data,
            "SELECT * FROM \"public\".\"we\"\"ird\" LIMIT 50 OFFSET 0"
        );

        // A filter of only semicolons/whitespace is ignored.
        let (count, _) = build_table_queries(&table(), Some("  ;; "), None, 50, 0);
        assert!(!count.contains("WHERE"));
    }

    #[test]
    fn cell_display_and_classification() {
        assert_eq!(Cell::null().display(), "NULL");
        assert_eq!(Cell::null().raw(), "");
        assert_eq!(cell_from_pg_text("42").kind, CellKind::Number);
        assert_eq!(cell_from_pg_text("-3.14").kind, CellKind::Number);
        assert_eq!(cell_from_pg_text("hello").kind, CellKind::Text);
        assert_eq!(cell_from_pg_text("00123").kind, CellKind::Number);
        assert_eq!(cell_from_pg_text("1e999").kind, CellKind::Text);
    }

    #[test]
    fn schema_ai_description_truncates_safely() {
        let schema = Schema {
            tables: vec![
                TableInfo {
                    schema: None,
                    name: "users".into(),
                    kind: TableKind::Table,
                    columns: vec![ColumnInfo {
                        name: "id".into(),
                        data_type: "INTEGER".into(),
                        nullable: false,
                        primary_key: true,
                    }],
                },
                TableInfo {
                    schema: None,
                    name: "orders".into(),
                    kind: TableKind::View,
                    columns: vec![],
                },
            ],
        };
        let text = schema.describe_for_ai(10_000);
        assert!(text.contains("TABLE users (id INTEGER PK)"));
        assert!(text.contains("VIEW orders (columns unknown)"));
        let tiny = schema.describe_for_ai(10);
        assert!(tiny.contains("truncated"));
    }
}
