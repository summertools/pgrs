//! Live PostgreSQL integration test. Skipped unless `PGRS_TEST_PG=1` is set.
//!
//! Example (against a local test server on port 55432):
//! ```sh
//! PGRS_TEST_PG=1 \
//! PGRS_PG_DUMP=/path/to/pg_dump \
//! PGRS_TEST_PG_DIR=/tmp/pgrs-backups \
//! cargo test --test postgres_live -- --test-threads=1 --nocapture
//! ```

use std::time::Duration;

use pgrs::backup::{self, BackupRequest};
use pgrs::db;
use pgrs::vault::{BackupFormat, ConnectionConfig, DbKind, SslMode, new_id};

fn enabled() -> bool {
    matches!(std::env::var("PGRS_TEST_PG").as_deref(), Ok("1"))
}

fn test_config() -> ConnectionConfig {
    let mut cfg = ConnectionConfig::new_postgres("PG live test");
    cfg.host = std::env::var("PGRS_TEST_PG_HOST").unwrap_or_else(|_| "127.0.0.1".into());
    cfg.port = std::env::var("PGRS_TEST_PG_PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(55432);
    cfg.database = std::env::var("PGRS_TEST_PG_DB").unwrap_or_else(|_| "pgrs_demo".into());
    cfg.user = std::env::var("PGRS_TEST_PG_USER").unwrap_or_else(|_| "postgres".into());
    cfg.password =
        std::env::var("PGRS_TEST_PG_PASSWORD").unwrap_or_else(|_| "postgres-secret".into());
    cfg.ssl_mode = SslMode::Disable;
    cfg
}

#[tokio::test]
async fn postgres_connect_schema_queries_and_truncation() {
    if !enabled() {
        eprintln!("skipping live PostgreSQL test (set PGRS_TEST_PG=1)");
        return;
    }
    let cfg = test_config();
    let desc = db::test_connection(&cfg).await.expect("test_connection");
    assert!(desc.contains("PostgreSQL 16"), "{desc}");
    assert!(desc.contains("pgrs_demo"), "{desc}");

    let session = db::connect(&cfg).await.expect("connect");
    assert_eq!(session.kind(), DbKind::Postgres);
    let schema = tokio::time::timeout(Duration::from_secs(10), session.load_schema())
        .await
        .expect("schema timeout")
        .expect("schema load");
    let users = schema.find(Some("public"), "users").expect("users table");
    assert_eq!(users.kind, pgrs::db::TableKind::Table);
    assert!(
        users.columns[0].primary_key,
        "users.id must be detected as primary key"
    );
    assert!(!users.columns[1].primary_key);
    let col_names: Vec<&str> = users.columns.iter().map(|c| c.name.as_str()).collect();
    for expected in [
        "id",
        "name",
        "email",
        "active",
        "balance",
        "tags",
        "meta",
        "avatar",
        "created_at",
    ] {
        assert!(
            col_names.contains(&expected),
            "missing {expected} in {col_names:?}"
        );
    }
    let active = schema.find(Some("public"), "active_users").expect("view");
    assert_eq!(active.kind, pgrs::db::TableKind::View);
    assert!(active.columns.iter().all(|c| !c.primary_key));
    // System schemas must not leak into the sidebar.
    assert!(
        schema
            .tables
            .iter()
            .all(|t| t.schema.as_deref() != Some("pg_catalog"))
    );
    assert!(
        schema
            .describe_for_ai(20_000)
            .contains("TABLE public.users")
    );

    // Rich type rendering through the text protocol.
    let outcome = session
        .execute("SELECT id, name, active, balance, tags, meta, avatar, created_at FROM users ORDER BY id;")
        .await;
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let res = &outcome.results[0];
    assert_eq!(
        res.columns,
        vec![
            "id",
            "name",
            "active",
            "balance",
            "tags",
            "meta",
            "avatar",
            "created_at"
        ]
    );
    assert_eq!(res.rows.len(), 3);
    assert_eq!(res.rows[0][1].raw(), "Ada Lovelace");
    assert_eq!(res.rows[0][2].raw(), "t");
    assert_eq!(res.rows[0][3].raw(), "1234.50");
    assert!(res.rows[0][4].raw().contains("math"));
    assert!(res.rows[0][5].raw().contains("\"tier\": \"gold\""));
    assert!(res.rows[0][6].raw().contains("deadbeef"));
    assert!(res.rows[2][6].is_null(), "NULL avatar should be SQL NULL");
    assert!(res.rows[2][1].raw().contains("张三"));

    // Empty row set still exposes columns via RowDescription.
    let outcome = session
        .execute("SELECT id, name FROM users WHERE false;")
        .await;
    assert!(outcome.error.is_none());
    let res = &outcome.results[0];
    assert_eq!(res.columns, vec!["id", "name"]);
    assert!(res.rows.is_empty());
    assert!(res.rows_affected.is_none());

    // Multi-statement script + server error with DETAIL preserved.
    let outcome = session
        .execute(
            "SELECT 1 AS a; UPDATE users SET active = active WHERE id = 1; SELECT * FROM missing_table; SELECT 2;",
        )
        .await;
    assert_eq!(outcome.results.len(), 2, "{:?}", outcome.error);
    assert_eq!(outcome.results[0].rows.len(), 1);
    assert_eq!(outcome.results[1].rows_affected, Some(1));
    let err = outcome.error.expect("error");
    assert_eq!(err.statement_index, Some(2));
    assert!(err.message.contains("missing_table"), "{:?}", err.message);
    assert!(err.message.contains("does not exist"), "{:?}", err.message);

    let outcome = session
        .execute("SELECT * FROM orders WHERE id = 'abc';")
        .await;
    let err = outcome.error.expect("type error");
    assert!(
        err.message.contains("invalid input syntax"),
        "{:?}",
        err.message
    );

    // Truncation: 10,050 rows must be capped at 10,000, and the connection must
    // remain usable for the next query after the mid-stream drop.
    let outcome = session
        .execute("SELECT g FROM generate_series(1, 10050) AS g;")
        .await;
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let res = &outcome.results[0];
    assert_eq!(res.rows.len(), pgrs::db::MAX_RESULT_ROWS);
    assert!(res.truncated);
    let outcome = session.execute("SELECT 42 AS after;").await;
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(outcome.results[0].rows[0][0].raw(), "42");

    // Table browser pagination, filter and sort.
    let orders = schema.find(Some("public"), "orders").expect("orders");
    let (count_sql, data_sql) =
        db::build_table_queries(orders, None, Some(("id", false)), 100, 100);
    let data = session
        .load_table_data(orders, None, Some(("id", false)), 100, 100)
        .await
        .expect("orders page 2");
    assert_eq!(data.total_rows, Some(120));
    assert_eq!(data.rows.len(), 20);
    assert_eq!(data.rows[0][0].raw(), "101");
    assert_eq!(data.rows[19][0].raw(), "120");
    let _ = (count_sql, data_sql);

    let data = session
        .load_table_data(
            users,
            Some("active AND balance > 1000"),
            Some(("name", false)),
            100,
            0,
        )
        .await
        .expect("filtered users");
    assert_eq!(data.total_rows, Some(2));
    assert_eq!(data.columns[1], "name");
    assert_eq!(data.rows[0][1].raw(), "Ada Lovelace");
    assert_eq!(data.rows[1][1].raw(), "Grace Hopper");

    let err = session
        .load_table_data(users, Some("nope = 1"), None, 100, 0)
        .await
        .unwrap_err();
    assert!(err.contains("nope"), "{err}");

    // ------------------------------------------------------------------
    // Inline cell updates (UPDATE ... WHERE every primary-key column)
    // ------------------------------------------------------------------
    let udata = session
        .load_table_data(users, None, Some(("id", false)), 100, 0)
        .await
        .expect("users page");
    let ucols = udata.columns.clone();
    let ada = udata.rows[0].clone();
    let grace = udata.rows[1].clone();
    assert_eq!(ada[1].raw(), "Ada Lovelace");

    // Escaped literal with both quote and backslash (E'...' must round-trip).
    let tricky = "Ada O'Reilly \\ Lovelace";
    session
        .update_cell(users, &ucols, &ada, "name", Some(tricky))
        .await
        .expect("update name");
    let after = session
        .execute("SELECT name, active, balance, meta FROM users WHERE id = 1;")
        .await;
    assert!(after.error.is_none(), "{:?}", after.error);
    assert_eq!(after.results[0].rows[0][0].raw(), tricky);

    // Type coercion via unknown literals: boolean, numeric, NULL.
    session
        .update_cell(users, &ucols, &ada, "active", Some("false"))
        .await
        .unwrap();
    session
        .update_cell(users, &ucols, &ada, "balance", Some("42.50"))
        .await
        .unwrap();
    session
        .update_cell(users, &ucols, &ada, "meta", None)
        .await
        .unwrap();
    let after = session
        .execute("SELECT active::text, balance::text, meta IS NULL FROM users WHERE id = 1;")
        .await;
    assert!(after.error.is_none(), "{:?}", after.error);
    assert_eq!(after.results[0].rows[0][0].raw(), "false");
    assert_eq!(after.results[0].rows[0][1].raw(), "42.50");
    assert_eq!(after.results[0].rows[0][2].raw(), "t");

    // Invalid input is rejected by PostgreSQL and leaves the row untouched.
    let err = session
        .update_cell(users, &ucols, &ada, "active", Some("maybe"))
        .await
        .unwrap_err();
    assert!(err.contains("invalid input syntax"), "{err}");
    let err = session
        .update_cell(users, &ucols, &ada, "id", Some("not-a-number"))
        .await
        .unwrap_err();
    assert!(err.contains("invalid input syntax"), "{err}");

    // UNIQUE violation is surfaced cleanly; Grace's email is unchanged.
    let err = session
        .update_cell(users, &ucols, &ada, "email", Some("grace@example.com"))
        .await
        .unwrap_err();
    assert!(
        err.contains("duplicate key") || err.contains("unique") || err.contains("already exists"),
        "{err}"
    );
    let email: String = {
        let out = session
            .execute("SELECT email FROM users WHERE id = 1;")
            .await;
        out.results[0].rows[0][0].raw().to_string()
    };
    assert_eq!(email, "ada@example.com");

    // Editing a primary key that is referenced by a foreign key is rejected by
    // PostgreSQL and leaves the row untouched (no partial side effects).
    let row3 = udata.rows[2].clone(); // 张三, id=3
    let err = session
        .update_cell(users, &ucols, &row3, "id", Some("33"))
        .await
        .unwrap_err();
    assert!(err.contains("foreign key"), "{err}");

    // Primary-key values can themselves be edited; WHERE uses the original key.
    let inserted = session
        .execute("INSERT INTO users (name, email, active, balance) VALUES ('Temp Row', 'temp-row@example.com', true, 0) RETURNING id;")
        .await;
    assert!(inserted.error.is_none(), "{:?}", inserted.error);
    let temp_id: i64 = inserted.results[0].rows[0][0].raw().parse().unwrap();
    let temp_data = session
        .load_table_data(users, Some("email = 'temp-row@example.com'"), None, 10, 0)
        .await
        .unwrap();
    let temp_row = temp_data.rows[0].clone();
    session
        .update_cell(
            users,
            &ucols,
            &temp_row,
            "id",
            Some(&(temp_id + 1000).to_string()),
        )
        .await
        .unwrap();
    let moved = session
        .execute(&format!(
            "SELECT name FROM users WHERE id = {};",
            temp_id + 1000
        ))
        .await;
    assert_eq!(moved.results[0].rows[0][0].raw(), "Temp Row");
    // Editing the integer primary key back to its original value also works.
    let mut moved_back = temp_row.clone();
    moved_back[0] = pgrs::db::Cell::number((temp_id + 1000).to_string());
    session
        .update_cell(users, &ucols, &moved_back, "id", Some(&temp_id.to_string()))
        .await
        .unwrap();
    let back = session
        .execute(&format!("SELECT COUNT(*) FROM users WHERE id = {temp_id};"))
        .await;
    assert_eq!(back.results[0].rows[0][0].raw(), "1");
    session
        .execute(&format!("DELETE FROM users WHERE id = {temp_id};"))
        .await;

    // A stale primary key updates zero rows and reports an error.
    let mut stale = grace.clone();
    stale[0] = pgrs::db::Cell::number("9999");
    let err = session
        .update_cell(users, &ucols, &stale, "name", Some("Ghost"))
        .await
        .unwrap_err();
    assert!(err.contains("No row was updated"), "{err}");

    // Views and unsafe targets are refused before any SQL is sent.
    let vdata = session
        .load_table_data(active, None, None, 100, 0)
        .await
        .unwrap();
    let err = session
        .update_cell(active, &vdata.columns, &vdata.rows[0], "name", Some("X"))
        .await
        .unwrap_err();
    assert!(err.contains("Views are read-only"), "{err}");
    let err = session
        .update_cell(users, &ucols, &grace, "no_such_column", Some("X"))
        .await
        .unwrap_err();
    assert!(err.contains("not part of the table schema"), "{err}");
    let err = session
        .update_cell(users, &ucols, &grace, "name", Some("bad\0value"))
        .await
        .unwrap_err();
    assert!(err.contains("NUL"), "{err}");

    // Restore updated rows via the same API (also exercises numeric/bool/JSON text).
    session
        .update_cell(users, &ucols, &ada, "name", Some("Ada Lovelace"))
        .await
        .unwrap();
    session
        .update_cell(users, &ucols, &ada, "active", Some("true"))
        .await
        .unwrap();
    session
        .update_cell(users, &ucols, &ada, "balance", Some("1234.50"))
        .await
        .unwrap();
    session
        .update_cell(
            users,
            &ucols,
            &ada,
            "meta",
            Some("{\"tier\":\"gold\",\"age\":36,\"restored\":true}"),
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn postgres_backup_with_pg_dump_and_retention() {
    if !enabled() {
        eprintln!("skipping live PostgreSQL backup test (set PGRS_TEST_PG=1)");
        return;
    }
    assert!(
        backup::find_pg_dump().is_some(),
        "PGRS_PG_DUMP must point to pg_dump for this test"
    );
    let cfg = test_config();
    let dir = std::env::var("PGRS_TEST_PG_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir().join(format!("pgrs-pg-backup-{}", new_id())));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let snapshot_req = BackupRequest {
        job_id: "pgjob001".into(),
        job_name: "PG Nightly".into(),
        connection: cfg.clone(),
        directory: dir.to_string_lossy().into_owned(),
        format: BackupFormat::Snapshot,
        keep: 1,
    };
    let snap = backup::run_backup(snapshot_req.clone()).await;
    assert!(snap.ok, "{}", snap.message);
    let snap_file = snap.file.clone().unwrap();
    assert_eq!(snap_file.extension().unwrap(), "dump");
    let bytes = std::fs::read(&snap_file).unwrap();
    assert!(
        bytes.starts_with(b"PGDMP"),
        "custom dump should start with PGDMP"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&snap_file).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    // A second snapshot with keep=1 must replace the first via retention.
    let snap2 = backup::run_backup(snapshot_req.clone()).await;
    assert!(snap2.ok, "{}", snap2.message);
    let snap2_file = snap2.file.clone().unwrap();
    assert!(
        !snap_file.exists(),
        "old snapshot should be pruned by keep=1"
    );
    assert!(snap2_file.exists());

    // Plain SQL dump uses a different extension and format.
    let mut sql_req = snapshot_req;
    sql_req.format = BackupFormat::SqlDump;
    sql_req.job_id = "pgjob002".into();
    sql_req.job_name = "PG SQL".into();
    let sql_out = backup::run_backup(sql_req).await;
    assert!(sql_out.ok, "{}", sql_out.message);
    let sql_file = sql_out.file.clone().unwrap();
    assert_eq!(sql_file.extension().unwrap(), "sql");
    let text = std::fs::read_to_string(&sql_file).unwrap();
    assert!(
        text.contains("CREATE TABLE public.users"),
        "{}",
        &text[..text.len().min(500)]
    );
    assert!(
        text.contains("COPY public.orders"),
        "plain dump should contain table data"
    );

    // A failing connection must return a clean error and leave no temp files.
    let mut bad = cfg.clone();
    bad.port = 1;
    let bad_req = BackupRequest {
        job_id: "pgjobbad".into(),
        job_name: "Bad PG".into(),
        connection: bad,
        directory: dir.to_string_lossy().into_owned(),
        format: BackupFormat::Snapshot,
        keep: 1,
    };
    let outcome = tokio::time::timeout(Duration::from_secs(25), backup::run_backup(bad_req))
        .await
        .expect("pg_dump failure should not hang");
    assert!(!outcome.ok);
    assert!(!outcome.message.is_empty());
    let leftovers: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
        .collect();
    assert!(
        leftovers.is_empty(),
        "temporary files leaked: {leftovers:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn postgres_app_data_browser_and_scheduled_backup_job() {
    if !enabled() {
        return;
    }
    if backup::find_pg_dump().is_none() {
        eprintln!("skipping App-level PostgreSQL backup test: pg_dump not available");
        return;
    }
    let cfg = test_config();
    let session = db::connect(&cfg).await.expect("connect PG");
    let schema = session.load_schema().await.expect("schema");
    let dir = tempfile::tempdir().unwrap();
    let now = chrono::Local::now().timestamp();
    let mut data = pgrs::vault::VaultData::default();
    let mut conn = cfg.clone();
    conn.id = "pg-conn".into();
    conn.name = "PG Live".into();
    data.connections.push(conn);
    let job = pgrs::vault::BackupJob {
        id: "pg-job-1".into(),
        name: "PG Hourly".into(),
        connection_id: "pg-conn".into(),
        directory: dir.path().join("archives").to_string_lossy().into_owned(),
        format: BackupFormat::Snapshot,
        schedule: pgrs::vault::Schedule::Manual,
        enabled: true,
        keep: 2,
        created_at: now,
        next_run_at: None,
        ..Default::default()
    };
    data.backup_jobs.push(job);
    let vault_path = dir.path().join("vault.pgv");
    let params = pgrs::vault::KdfParams {
        m_cost_kib: 8 * 1024,
        t_cost: 1,
        p_cost: 1,
    };
    let vsession =
        pgrs::vault::create_vault_with_params(&vault_path, "password123", &data, params).unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = pgrs::app::App::new(vault_path, tx, false);
    app.vault = Some(vsession);
    app.data = data;
    app.locked = None;
    app.session = Some(session);
    app.active_conn = Some("pg-conn".into());
    app.conn_status = pgrs::app::ConnStatus::Ready;
    let users = schema.find(Some("public"), "users").unwrap().clone();
    app.schema = Some(schema);
    app.now = now;

    // Data browser through the App.
    app.open_table(users);
    loop {
        let ev = tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .expect("table load timeout")
            .expect("channel closed");
        match ev {
            pgrs::app::AppEvent::TableDataDone { .. } => {
                app.handle_event(ev);
                break;
            }
            other => app.handle_event(other),
        }
    }
    assert!(
        app.data_tabs[0].error.is_none(),
        "{:?}",
        app.data_tabs[0].error
    );
    assert_eq!(app.data_tabs[0].total_rows, Some(3));
    assert_eq!(app.data_tabs[0].rows.len(), 3);

    // Backup job run through the App event pipeline.
    app.start_backup_job("pg-job-1");
    assert!(app.running_jobs.contains("pg-job-1"));
    let ev = tokio::time::timeout(Duration::from_secs(30), rx.recv())
        .await
        .expect("backup timeout")
        .expect("channel closed");
    app.handle_event(ev);
    let job = app.data.job("pg-job-1").unwrap();
    assert_eq!(
        job.last_status,
        Some(pgrs::vault::RunStatus::Success),
        "{:?}",
        job.last_message
    );
    assert!(app.running_jobs.is_empty());
    let file = job.last_file.clone().unwrap();
    assert!(file.ends_with(".dump"), "{file}");
    let bytes = std::fs::read(&file).unwrap();
    assert!(bytes.starts_with(b"PGDMP"));
}

#[tokio::test]
async fn postgres_tls_verified_handshake_with_trusted_ca() {
    if !enabled() || std::env::var("PGRS_TEST_PG_TLS").as_deref() != Ok("1") {
        eprintln!("skipping live PostgreSQL TLS test (set PGRS_TEST_PG_TLS=1 and SSL_CERT_FILE)");
        return;
    }
    for mode in [SslMode::Require, SslMode::Prefer] {
        let mut cfg = test_config();
        cfg.host = std::env::var("PGRS_TEST_PG_TLS_HOST").unwrap_or_else(|_| "localhost".into());
        cfg.ssl_mode = mode;
        let session = db::connect(&cfg)
            .await
            .unwrap_or_else(|e| panic!("TLS connect with {mode:?} failed: {e}"));
        let outcome = session
            .execute("SELECT ssl, version FROM pg_stat_ssl WHERE pid = pg_backend_pid();")
            .await;
        assert!(outcome.error.is_none(), "{:?}", outcome.error);
        let row = &outcome.results[0].rows[0];
        assert_eq!(
            row[0].raw(),
            "t",
            "connection should be using TLS ({mode:?})"
        );
        assert!(
            row[1].raw().starts_with("TLS"),
            "unexpected version {:?} ({mode:?})",
            row[1].raw()
        );
    }
}

#[tokio::test]
async fn postgres_sslmode_require_rejects_untrusted_cert() {
    // Meaningful only when the test process does NOT have the test CA in its
    // trust store: run with PGRS_TEST_PG=1 PGRS_TEST_PG_NO_CA=1.
    if !enabled() || std::env::var("PGRS_TEST_PG_NO_CA").as_deref() != Ok("1") {
        eprintln!("skipping untrusted-cert test (set PGRS_TEST_PG_NO_CA=1 without the test CA)");
        return;
    }
    let mut cfg = test_config();
    cfg.ssl_mode = SslMode::Require;
    let err = tokio::time::timeout(Duration::from_secs(15), db::connect(&cfg))
        .await
        .expect("TLS rejection should not hang")
        .err()
        .expect("a self-signed server certificate must be rejected");
    assert!(
        err.contains("TLS")
            || err.to_lowercase().contains("certificate")
            || err.contains("PostgreSQL"),
        "{err}"
    );
}

#[tokio::test]
async fn postgres_sslmode_require_failure_is_clean() {
    if !enabled() {
        return;
    }
    // With a trusted CA this can succeed; otherwise the failure must be a
    // clean, prompt error string rather than a panic or hang.
    let mut cfg = test_config();
    cfg.ssl_mode = SslMode::Require;
    let result = tokio::time::timeout(Duration::from_secs(15), db::connect(&cfg)).await;
    if let Ok(Err(err)) = result {
        assert!(
            err.contains("PostgreSQL") || err.to_lowercase().contains("ssl") || err.contains("TLS"),
            "{err}"
        );
    }
}
