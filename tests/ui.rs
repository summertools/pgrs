//! Headless UI/integration tests driving the real `App` and `ui::draw` with a
//! ratatui TestBackend. They exercise layout, hit-testing, mouse input, forms,
//! the lock screen, overlays, data browsing and clipboard-free state logic.

use std::collections::VecDeque;
use std::path::Path;
use std::time::Duration;

use chrono::Local;
use pgrs::ai::AiAction;
use pgrs::app::{App, AppEvent, ConnStatus, Focus, GridCursor, Hit, LockedUi, NavTab, Overlay};
use pgrs::backup::{self, BackupRequest};
use pgrs::db::{self, Cell, PAGE_SIZE, QueryOutcome, Schema, Session, TableInfo};
use pgrs::forms::{
    BackupForm, ConfirmAction, ConfirmDialog, ContextItem, ContextMenu, HelpState, HistoryModal,
    PaletteItem, PaletteState, RecordModal, SnippetForm,
};
use pgrs::text::{format_count, wrap_text};
use pgrs::vault::{
    self, BackupFormat, BackupJob, ConnectionConfig, DbKind, HistoryEntry, KdfParams, Schedule,
    Snippet, VaultData,
};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers, MouseButton, MouseEvent,
    MouseEventKind,
};
use ratatui::layout::Rect;
use tokio::sync::mpsc;

fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
    KeyEvent {
        code,
        modifiers,
        kind: KeyEventKind::Press,
        state: KeyEventState::NONE,
    }
}

fn type_text(app: &mut App, text: &str) {
    for ch in text.chars() {
        if ch == '\n' {
            app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
        } else {
            app.handle_key(key(KeyCode::Char(ch), KeyModifiers::NONE));
        }
    }
}

fn render(app: &mut App, w: u16, h: u16) -> Terminal<TestBackend> {
    let backend = TestBackend::new(w, h);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal.draw(|f| pgrs::ui::draw(f, app)).unwrap();
    terminal
}

fn screen_text(terminal: &Terminal<TestBackend>) -> String {
    let buffer = terminal.backend().buffer();
    let mut out = String::new();
    for y in 0..buffer.area.height {
        for x in 0..buffer.area.width {
            if let Some(cell) = buffer.cell((x, y)) {
                out.push_str(cell.symbol());
            }
        }
        out.push('\n');
    }
    out
}

fn click_at(app: &mut App, x: u16, y: u16, button: MouseButton) {
    app.handle_mouse(MouseEvent {
        kind: MouseEventKind::Down(button),
        column: x,
        row: y,
        modifiers: KeyModifiers::NONE,
    });
    if button == MouseButton::Left {
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Up(button),
            column: x,
            row: y,
            modifiers: KeyModifiers::NONE,
        });
    }
}

fn find_rect(app: &App, pred: impl Fn(&Hit) -> bool) -> Option<Rect> {
    app.hits.iter().rev().find(|z| pred(&z.hit)).map(|z| z.rect)
}

#[track_caller]
fn click_hit(app: &mut App, pred: impl Fn(&Hit) -> bool) {
    let loc = std::panic::Location::caller();
    let r =
        find_rect(app, &pred).unwrap_or_else(|| panic!("expected a visible hit target at {loc}"));
    click_at(
        app,
        r.x + r.width / 2,
        r.y + r.height / 2,
        MouseButton::Left,
    );
}

fn make_conn(db_path: &Path) -> ConnectionConfig {
    let mut c = ConnectionConfig::new_sqlite("Demo SQLite", db_path.to_string_lossy());
    c.id = "conn-demo".into();
    c
}

fn create_demo_db(path: &Path) {
    let conn = rusqlite::Connection::open(path).unwrap();
    conn.execute_batch(
        "CREATE TABLE users (id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT NOT NULL, email TEXT UNIQUE, active INTEGER, balance REAL, bio TEXT);
         CREATE TABLE orders (id INTEGER PRIMARY KEY, user_id INTEGER, status TEXT, total REAL);
         INSERT INTO users (name, email, active, balance, bio) VALUES
            ('Ada Lovelace', 'ada@example.com', 1, 100.5, 'pioneer'),
            ('Grace Hopper', 'grace@example.com', 1, 250.0, NULL),
            ('张三', 'zhang@example.com', 0, NULL, '中文简介');
         INSERT INTO orders (user_id, status, total) VALUES (1,'paid',10.0),(1,'pending',5.5),(2,'paid',7.25);
         CREATE TABLE notes (body TEXT);
         INSERT INTO notes (body) VALUES ('n1');
         CREATE VIEW active_users AS SELECT id, name FROM users WHERE active = 1;",
    )
    .unwrap();
}

fn fast_params() -> KdfParams {
    KdfParams {
        m_cost_kib: 8 * 1024,
        t_cost: 1,
        p_cost: 1,
    }
}

/// Build an unlocked app with a real SQLite session and sample vault content,
/// without going through the slow Argon2 defaults.
async fn test_app(dir: &Path) -> (App, mpsc::UnboundedReceiver<AppEvent>, ConnectionConfig) {
    let db_path = dir.join("app.db");
    create_demo_db(&db_path);
    let conn = make_conn(&db_path);
    let session: Session = db::connect(&conn).await.unwrap();
    let schema: Schema = session.load_schema().await.unwrap();

    let now = Local::now().timestamp();
    let mut data = VaultData::default();
    data.connections.push(conn.clone());
    data.snippets.push(Snippet {
        id: "snip-1".into(),
        name: "Active users".into(),
        sql: "SELECT id, name FROM users WHERE active = 1;".into(),
        created_at: now,
        updated_at: now,
    });
    data.backup_jobs.push(BackupJob {
        id: "job-1".into(),
        name: "Nightly backup".into(),
        connection_id: conn.id.clone(),
        directory: dir.join("backups").to_string_lossy().into_owned(),
        format: BackupFormat::Snapshot,
        schedule: Schedule::EveryMinutes { minutes: 60 },
        enabled: true,
        keep: 3,
        created_at: now,
        next_run_at: Some(now + 3600),
        last_run_at: None,
        last_status: None,
        last_message: None,
        last_file: None,
        last_duration_ms: None,
    });
    data.history.push(HistoryEntry {
        ts: now,
        sql: "SELECT 1;".into(),
        connection: conn.name.clone(),
        kind: DbKind::Sqlite,
        ok: true,
        elapsed_ms: 1,
        rows: Some(1),
        summary: "1 rows".into(),
    });
    data.settings.last_connection_id = Some(conn.id.clone());
    let vault_path = dir.join("vault.pgv");
    let vsession =
        vault::create_vault_with_params(&vault_path, "password123", &data, fast_params()).unwrap();
    let (tx, rx) = mpsc::unbounded_channel();
    let mut app = App::new(vault_path, tx, false);
    app.vault = Some(vsession);
    app.data = data;
    app.locked = None;
    app.session = Some(session);
    app.schema = Some(schema);
    app.active_conn = Some(conn.id.clone());
    app.conn_status = ConnStatus::Ready;
    app.now = now;
    app.sidebar_conn_sel = 0;
    app.sidebar_obj_sel = 0;
    app.jobs_sel = 0;
    (app, rx, conn)
}

async fn wait_table_event(app: &mut App, rx: &mut mpsc::UnboundedReceiver<AppEvent>) {
    for _ in 0..10 {
        let ev = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("background table task timed out")
            .expect("event channel closed");
        match ev {
            AppEvent::TableDataDone { .. } => {
                app.handle_event(ev);
                return;
            }
            AppEvent::Tick => {}
            other => app.handle_event(other),
        }
    }
    panic!("no TableDataDone event arrived");
}

// ---------------------------------------------------------------------------
// Rendering and overlays
// ---------------------------------------------------------------------------

#[tokio::test]
async fn renders_every_workspace_and_overlay_without_panicking() {
    let dir = tempfile::tempdir().unwrap();
    let (mut app, mut rx, _conn) = test_app(dir.path()).await;

    // Empty query workspace.
    let term = render(&mut app, 100, 30);
    let text = screen_text(&term);
    assert!(text.contains("pgrs"), "{text}");
    assert!(text.contains("SQL Editor"), "{text}");
    assert!(text.contains("Ready to query"), "{text}");
    assert!(find_rect(&app, |h| matches!(h, Hit::Nav(NavTab::Data))).is_some());
    assert!(find_rect(&app, |h| matches!(h, Hit::Connection(_))).is_some());
    assert!(app.layout.editor_text.is_some());

    // Each workspace at several terminal sizes.
    for (w, h) in [(80, 24), (100, 30), (140, 42)] {
        for tab in [NavTab::Query, NavTab::Data, NavTab::Backups] {
            app.switch_nav(tab);
            let _ = render(&mut app, w, h);
            assert_eq!(app.nav, tab);
        }
    }

    // Data workspace with a real table load.
    app.switch_nav(NavTab::Data);
    let _ = render(&mut app, 100, 30);
    click_hit(&mut app, |h| matches!(h, Hit::Table(_)));
    assert_eq!(app.nav, NavTab::Data);
    assert_eq!(app.data_tabs.len(), 1);
    wait_table_event(&mut app, &mut rx).await;
    let term = render(&mut app, 100, 30);
    let text = screen_text(&term);
    assert!(text.contains("users"), "{text}");
    assert!(text.contains("Ada Lovelace"), "{text}");
    assert!(find_rect(&app, |h| matches!(h, Hit::DataCell { .. })).is_some());
    assert!(find_rect(&app, |h| matches!(h, Hit::DataSort(_))).is_some());
    let _ = render(&mut app, 80, 24);
    let _ = render(&mut app, 140, 42);

    // Query workspace with a result set.
    app.switch_nav(NavTab::Query);
    app.outcome = Some(QueryOutcome {
        results: vec![pgrs::db::QueryResult {
            columns: vec!["id".into(), "name".into(), "note".into()],
            rows: vec![
                vec![
                    Cell::number("1"),
                    Cell::text("Ada"),
                    Cell::text("line1\nline2"),
                ],
                vec![Cell::number("2"), Cell::text("张三"), Cell::null()],
            ],
            rows_affected: None,
            truncated: false,
            statement_preview: "SELECT id, name, note FROM users".into(),
        }],
        error: None,
        elapsed_ms: 12,
    });
    app.result_cursors = vec![GridCursor::default()];
    app.focus = Focus::Results;
    let term = render(&mut app, 100, 30);
    let text = screen_text(&term);
    assert!(text.contains("Ada"), "{text}");
    assert!(text.contains("2 rows × 3 cols"), "{text}");
    assert!(find_rect(&app, |h| matches!(h, Hit::ResultCell { .. })).is_some());
    let _ = render(&mut app, 80, 24);
    let _ = render(&mut app, 140, 42);

    // All the modal overlays.
    app.overlay = Some(Overlay::Confirm(ConfirmDialog::new(
        "Delete connection?",
        "Delete \"Demo SQLite\"? This cannot be undone.",
        "Delete",
        true,
        ConfirmAction::DeleteConnection("conn-demo".into()),
    )));
    let term = render(&mut app, 80, 24);
    assert!(screen_text(&term).contains("Delete connection?"));
    assert!(find_rect(&app, |h| matches!(h, Hit::ConfirmYes)).is_some());
    assert!(find_rect(&app, |h| matches!(h, Hit::ConfirmNo)).is_some());

    app.overlay = Some(Overlay::Message(pgrs::forms::MessageDialog::error(
        "Connection failed",
        "Could not connect to PostgreSQL at localhost:5432: connection refused",
    )));
    let term = render(&mut app, 80, 24);
    assert!(screen_text(&term).contains("Connection failed"));
    assert!(find_rect(&app, |h| matches!(h, Hit::MessageOk)).is_some());

    app.overlay = Some(Overlay::SnippetForm(SnippetForm::new(
        "SELECT id, name\nFROM users\nWHERE active = 1;".into(),
        None,
    )));
    let term = render(&mut app, 80, 24);
    let text = screen_text(&term);
    assert!(text.contains("SELECT id, name"), "{text}");
    assert!(find_rect(&app, |h| matches!(h, Hit::FormSave)).is_some());

    app.overlay = Some(Overlay::Help(HelpState::new()));
    let _ = render(&mut app, 80, 24);
    app.handle_key(key(KeyCode::PageDown, KeyModifiers::NONE));
    let _ = render(&mut app, 100, 30);
    assert!(matches!(app.overlay, Some(Overlay::Help(_))));
    app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE));
    assert!(app.overlay.is_none());

    app.open_palette();
    let term = render(&mut app, 100, 30);
    let text = screen_text(&term);
    assert!(text.contains("Commands"), "{text}");
    assert!(find_rect(&app, |h| matches!(h, Hit::PaletteItem(_))).is_some());
    app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE));
    assert!(app.overlay.is_none());

    app.open_history();
    let term = render(&mut app, 100, 30);
    assert!(screen_text(&term).contains("Query History"));
    assert!(find_rect(&app, |h| matches!(h, Hit::HistoryItem(0))).is_some());
    app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE));

    app.overlay = Some(Overlay::Record(RecordModal::new(
        "Row 1".into(),
        vec!["id".into(), "body".into()],
        vec![Cell::number("1"), Cell::text("hello\nworld")],
    )));
    let term = render(&mut app, 80, 24);
    let text = screen_text(&term);
    assert!(text.contains("Record"), "{text}");
    assert!(text.contains("hello"), "{text}");
    app.handle_key(key(KeyCode::Char('j'), KeyModifiers::NONE));
    let _ = render(&mut app, 80, 24);
    app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE));

    app.overlay = Some(Overlay::Context(ContextMenu::new(
        10,
        5,
        vec![ContextItem::new("Open", "↵", pgrs::forms::Command::GoQuery)],
    )));
    let term = render(&mut app, 80, 24);
    assert!(screen_text(&term).contains("Actions"));
    assert!(find_rect(&app, |h| matches!(h, Hit::ContextItem(0))).is_some());
    app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE));

    // Connection form (both SQLite and PostgreSQL variants).
    app.open_new_connection_form(DbKind::Sqlite);
    let term = render(&mut app, 80, 24);
    assert!(screen_text(&term).contains("New connection"));
    app.handle_key(key(KeyCode::Tab, KeyModifiers::NONE));
    app.handle_key(key(KeyCode::Right, KeyModifiers::NONE));
    let term = render(&mut app, 80, 24);
    let text = screen_text(&term);
    assert!(text.contains("HOST"), "{text}");
    assert!(text.contains("SSL MODE"), "{text}");
    assert!(find_rect(&app, |h| matches!(h, Hit::FormSave)).is_some());
    assert!(find_rect(&app, |h| matches!(h, Hit::FormTest)).is_some());
    let _ = render(&mut app, 100, 30);
    app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE));

    // Backup form: cycle the schedule kind from Manual → Interval → Daily.
    let form = BackupForm::new(&app.data.connections, Some("conn-demo"));
    app.overlay = Some(Overlay::BackupForm(form));
    let _ = render(&mut app, 80, 24);
    app.handle_key(key(KeyCode::Tab, KeyModifiers::NONE)); // Connection
    app.handle_key(key(KeyCode::Tab, KeyModifiers::NONE)); // Schedule
    app.handle_key(key(KeyCode::Right, KeyModifiers::NONE)); // Interval
    let term = render(&mut app, 80, 24);
    assert!(
        screen_text(&term).contains("EVERY (MIN)"),
        "{}",
        screen_text(&term)
    );
    let _ = render(&mut app, 80, 24);
    app.handle_key(key(KeyCode::Right, KeyModifiers::NONE)); // Daily
    let term = render(&mut app, 80, 24);
    let text = screen_text(&term);
    assert!(text.contains("HOUR (0-23)"), "{text}");
    assert!(text.contains("MINUTE (0-59)"), "{text}");
    app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE));

    // AI drawer (closed and open, wide and narrow). AI is opt-in.
    assert!(
        !app.ai_enabled(),
        "AI assistant must be disabled by default"
    );
    app.toggle_ai();
    assert!(
        matches!(app.overlay, Some(Overlay::Settings(_))),
        "F2 opens Settings while AI is off"
    );
    assert!(find_rect(&app, |h| matches!(h, Hit::FormSave)).is_some());
    let settings_text = screen_text(&render(&mut app, 80, 24));
    assert!(settings_text.contains("AI ASSISTANT"), "{settings_text}");
    assert!(settings_text.contains("Disabled"), "{settings_text}");
    assert!(settings_text.contains("BINARY OVERRIDE"), "{settings_text}");
    assert!(settings_text.contains("MODEL"), "{settings_text}");
    app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE));

    app.data.settings.ai.enabled = true;
    app.ai.open = false;
    let _ = render(&mut app, 80, 24);
    app.toggle_ai();
    let term = render(&mut app, 80, 24);
    let text = screen_text(&term);
    assert!(text.contains("AI Assistant"), "{text}");
    assert!(find_rect(&app, |h| matches!(h, Hit::AiBlank)).is_some());
    assert!(find_rect(&app, |h| matches!(h, Hit::AiTool(_))).is_some());
    let _ = render(&mut app, 140, 42);
    assert!(app.layout.ai.is_some());
    app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE));
    assert!(!app.ai.open);

    // Very small terminals show a friendly notice instead of panicking.
    let term = render(&mut app, 30, 8);
    assert!(screen_text(&term).contains("Terminal too small"));
    assert!(app.hits.is_empty());
}

// ---------------------------------------------------------------------------
// Mouse interactions
// ---------------------------------------------------------------------------

#[tokio::test]
async fn mouse_clicks_drive_tabs_tables_sorting_and_detail_view() {
    let dir = tempfile::tempdir().unwrap();
    let (mut app, mut rx, _conn) = test_app(dir.path()).await;
    let _ = render(&mut app, 100, 30);

    // Click the Data tab in the header.
    click_hit(&mut app, |h| matches!(h, Hit::Nav(NavTab::Data)));
    assert_eq!(app.nav, NavTab::Data);
    assert_eq!(app.focus, Focus::DataGrid);
    let _ = render(&mut app, 100, 30);

    // Click the "users" row in the sidebar.
    click_hit(
        &mut app,
        |h| matches!(h, Hit::Table(k) if k.ends_with(".users")),
    );
    assert_eq!(app.data_tabs.len(), 1);
    wait_table_event(&mut app, &mut rx).await;
    let _ = render(&mut app, 100, 30);
    assert_eq!(app.data_tabs[0].rows.len(), 3);
    assert_eq!(app.data_tabs[0].cursor.row, 0);
    assert_eq!(app.data_tabs[0].cursor.col, 0);

    // Click the "name" column header: sort ascending.
    let name_col = app.data_tabs[0]
        .columns
        .iter()
        .position(|c| c == "name")
        .unwrap();
    click_hit(
        &mut app,
        |h| matches!(h, Hit::DataSort(i) if *i == name_col),
    );
    wait_table_event(&mut app, &mut rx).await;
    let _ = render(&mut app, 100, 30);
    assert_eq!(app.data_tabs[0].sort, Some(("name".into(), false)));
    // Names sorted ascending: Ada, Grace, 张三 (UTF-8 byte order).
    assert_eq!(
        app.data_tabs[0].rows[0][name_col],
        Cell::text("Ada Lovelace")
    );
    // Same header again: descending.
    click_hit(
        &mut app,
        |h| matches!(h, Hit::DataSort(i) if *i == name_col),
    );
    wait_table_event(&mut app, &mut rx).await;
    let _ = render(&mut app, 100, 30);
    assert_eq!(app.data_tabs[0].sort, Some(("name".into(), true)));
    assert_eq!(app.data_tabs[0].rows[0][name_col], Cell::text("张三"));
    // Third click clears sorting.
    click_hit(
        &mut app,
        |h| matches!(h, Hit::DataSort(i) if *i == name_col),
    );
    wait_table_event(&mut app, &mut rx).await;
    let _ = render(&mut app, 100, 30);
    assert_eq!(app.data_tabs[0].sort, None);

    // Click a data cell to select it.
    let cell_rect = find_rect(
        &app,
        |h| matches!(h, Hit::DataCell { row: 1, col } if *col == name_col),
    )
    .unwrap();
    let (cx, cy) = (cell_rect.x + 2, cell_rect.y);
    click_at(&mut app, cx, cy, MouseButton::Left);
    assert_eq!(app.focus, Focus::DataGrid);
    assert_eq!(app.data_tabs[0].cursor.row, 1);
    assert_eq!(app.data_tabs[0].cursor.col, name_col);
    // Double-click enters inline editing on the cell.
    click_at(&mut app, cx, cy, MouseButton::Left);
    assert_eq!(app.focus, Focus::DataEdit);
    assert!(app.cell_edit.is_some());
    let term = render(&mut app, 100, 30);
    let text = screen_text(&term);
    assert!(text.contains("Cancel"), "{text}");
    assert!(text.contains("NULL"), "{text}");
    assert!(find_rect(&app, |h| matches!(h, Hit::CellEditSave)).is_some());
    // Escape cancels without touching the database.
    app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE));
    assert!(app.cell_edit.is_none());
    assert_eq!(app.focus, Focus::DataGrid);

    // 'o' still opens the read-only row detail modal.
    let _ = render(&mut app, 100, 30);
    app.handle_key(key(KeyCode::Char('o'), KeyModifiers::NONE));
    assert!(matches!(app.overlay, Some(Overlay::Record(_))));
    let term = render(&mut app, 100, 30);
    let text = screen_text(&term);
    assert!(text.contains("Grace Hopper"), "{text}");
    // Click outside the modal closes it.
    click_at(&mut app, 0, 0, MouseButton::Left);
    assert!(app.overlay.is_none());

    // Click the filter field, type a WHERE filter, apply with Enter.
    let _ = render(&mut app, 100, 30);
    click_hit(&mut app, |h| matches!(h, Hit::DataFilterField));
    assert_eq!(app.focus, Focus::DataFilter);
    type_text(&mut app, "active = 1");
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    wait_table_event(&mut app, &mut rx).await;
    let _ = render(&mut app, 100, 30);
    assert_eq!(app.data_tabs[0].total_rows, Some(2));
    assert_eq!(app.data_tabs[0].rows.len(), 2);

    // Clear filter via the × hit target.
    click_hit(&mut app, |h| matches!(h, Hit::DataClearFilter));
    wait_table_event(&mut app, &mut rx).await;
    let _ = render(&mut app, 100, 30);
    assert_eq!(app.data_tabs[0].total_rows, Some(3));

    // Open orders as a second tab and verify pagination controls + tab hits.
    click_hit(
        &mut app,
        |h| matches!(h, Hit::Table(k) if k.ends_with(".orders")),
    );
    wait_table_event(&mut app, &mut rx).await;
    let _ = render(&mut app, 100, 30);
    assert_eq!(app.data_tabs.len(), 2);
    assert_eq!(app.active_data_tab, 1);
    // Paste 150 orders so we can page.
    let conn = rusqlite::Connection::open(dir.path().join("app.db")).unwrap();
    for i in 0..150 {
        conn.execute(
            "INSERT INTO orders (user_id, status, total) VALUES (?, 'paid', ?)",
            rusqlite::params![(i % 3) + 1, i as f64],
        )
        .unwrap();
    }
    // Refresh (F5 in Data workspace).
    app.handle_key(key(KeyCode::F(5), KeyModifiers::NONE));
    wait_table_event(&mut app, &mut rx).await;
    let _ = render(&mut app, 100, 30);
    assert_eq!(app.data_tabs[1].total_rows, Some(153));
    assert_eq!(app.data_tabs[1].total_pages(), 2);
    click_hit(&mut app, |h| matches!(h, Hit::DataNextPage));
    wait_table_event(&mut app, &mut rx).await;
    let _ = render(&mut app, 100, 30);
    assert_eq!(app.data_tabs[1].page, 1);
    assert_eq!(app.data_tabs[1].rows.len(), 53);
    // Click the users data tab, then close it with its × hit.
    let users_id = app.data_tabs[0].id;
    click_hit(
        &mut app,
        |h| matches!(h, Hit::DataTab(id) if *id == users_id),
    );
    let _ = render(&mut app, 100, 30);
    assert_eq!(app.active_data_tab, 0);
    click_hit(
        &mut app,
        |h| matches!(h, Hit::DataTabClose(id) if *id == users_id),
    );
    assert_eq!(app.data_tabs.len(), 1);
}

#[tokio::test]
async fn right_click_opens_context_menus_and_palette_executes_commands() {
    let dir = tempfile::tempdir().unwrap();
    let (mut app, _rx, _conn) = test_app(dir.path()).await;
    let _ = render(&mut app, 100, 30);

    // Right-click the connection row -> context menu.
    let row = find_rect(&app, |h| matches!(h, Hit::Connection(_))).unwrap();
    click_at(&mut app, row.x + 3, row.y, MouseButton::Right);
    assert!(matches!(app.overlay, Some(Overlay::Context(_))));
    let _ = render(&mut app, 100, 30);
    assert!(find_rect(&app, |h| matches!(h, Hit::ContextItem(0))).is_some());
    // Move to "Edit connection…" and activate it.
    app.handle_key(key(KeyCode::Down, KeyModifiers::NONE));
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let term = render(&mut app, 100, 30);
    let text = screen_text(&term);
    assert!(text.contains("Edit connection"), "{text}");
    assert!(find_rect(&app, |h| matches!(h, Hit::FormSave)).is_some());
    app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE));

    // Right-click the saved snippet (switch sidebar to Saved first via click).
    app.sidebar_tab = pgrs::app::SidebarTab::Saved;
    app.sidebar_section = pgrs::app::SidebarSection::Lower;
    let _ = render(&mut app, 100, 30);
    let snip = find_rect(&app, |h| matches!(h, Hit::Snippet(_))).unwrap();
    click_at(&mut app, snip.x + 4, snip.y, MouseButton::Right);
    assert!(matches!(app.overlay, Some(Overlay::Context(_))));
    app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE));

    // Command palette: open with Ctrl+P, filter, execute "Go to Backups".
    app.handle_key(key(KeyCode::Char('p'), KeyModifiers::CONTROL));
    assert!(matches!(app.overlay, Some(Overlay::Palette(_))));
    let _ = render(&mut app, 100, 30);
    type_text(&mut app, "go to backups");
    let _ = render(&mut app, 100, 30);
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(app.overlay.is_none());
    assert_eq!(app.nav, NavTab::Backups);
    assert_eq!(app.focus, Focus::Backups);

    // Backups workspace: select job, inspect it, open edit form with 'e'.
    let term = render(&mut app, 100, 30);
    let text = screen_text(&term);
    assert!(text.contains("Nightly backup"), "{text}");
    assert!(text.contains("Job Details"), "{text}");
    assert!(find_rect(&app, |h| matches!(h, Hit::JobRow(0))).is_some());
    app.handle_key(key(KeyCode::Char('e'), KeyModifiers::NONE));
    assert!(matches!(app.overlay, Some(Overlay::BackupForm(_))));
    let _ = render(&mut app, 80, 24);
    app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE));
}

// ---------------------------------------------------------------------------
// Event flow: query results, history, persistence
// ---------------------------------------------------------------------------

#[tokio::test]
async fn query_events_update_results_history_and_vault() {
    let dir = tempfile::tempdir().unwrap();
    let (mut app, _rx, _conn) = test_app(dir.path()).await;
    let session = app.session.clone().unwrap();
    app.editor
        .insert_str("SELECT id, name FROM users ORDER BY id;");
    let outcome = session
        .execute("SELECT id, name FROM users ORDER BY id;")
        .await;
    assert!(outcome.error.is_none());
    let token = 777u64;
    app.query_token = token;
    app.query_running = true;
    app.handle_event(AppEvent::QueryDone {
        token,
        outcome,
        sql: "SELECT id, name FROM users ORDER BY id;".into(),
        conn_name: "Demo SQLite".into(),
        conn_kind: DbKind::Sqlite,
    });
    assert!(!app.query_running);
    assert_eq!(app.focus, Focus::Results);
    assert_eq!(app.outcome.as_ref().unwrap().results[0].rows.len(), 3);
    assert!(app.last_query_error.is_none());
    assert_eq!(app.data.history.len(), 2);
    assert_eq!(
        app.data.history[0].sql,
        "SELECT id, name FROM users ORDER BY id;"
    );
    // Persisted: opening the vault from disk shows the new history entry.
    let (_s, loaded) = vault::unlock_vault(&app.vault_path, "password123").unwrap();
    assert_eq!(
        loaded.history[0].sql,
        "SELECT id, name FROM users ORDER BY id;"
    );

    // Stale token results are ignored.
    let stale_outcome = QueryOutcome::default();
    app.query_token += 7;
    app.handle_event(AppEvent::QueryDone {
        token,
        outcome: stale_outcome,
        sql: "SELECT 0;".into(),
        conn_name: "x".into(),
        conn_kind: DbKind::Sqlite,
    });
    assert_eq!(
        app.data.history[0].sql,
        "SELECT id, name FROM users ORDER BY id;"
    );

    // A failing query populates last_query_error and keeps prior results if any.
    let bad = session.execute("SELECT * FROM missing_table;").await;
    let tok = 778u64;
    app.query_token = tok;
    app.handle_event(AppEvent::QueryDone {
        token: tok,
        outcome: bad,
        sql: "SELECT * FROM missing_table;".into(),
        conn_name: "Demo SQLite".into(),
        conn_kind: DbKind::Sqlite,
    });
    let err = app.last_query_error.clone().unwrap();
    assert!(err.contains("no such table"), "{err}");
    let hist = &app.data.history[0];
    assert!(!hist.ok);
    assert!(hist.summary.contains("no such table"), "{}", hist.summary);

    // Result focus keys: navigation, tab switching, copy requests, typing back
    // into the editor.
    app.outcome = Some(QueryOutcome {
        results: vec![
            pgrs::db::QueryResult {
                columns: vec!["id".into(), "name".into()],
                rows: vec![
                    vec![Cell::number("1"), Cell::text("Ada")],
                    vec![Cell::number("2"), Cell::text("Grace")],
                ],
                rows_affected: None,
                truncated: false,
                statement_preview: "SELECT id, name FROM users".into(),
            },
            pgrs::db::QueryResult {
                columns: vec![],
                rows: vec![],
                rows_affected: Some(2),
                truncated: false,
                statement_preview: "UPDATE users SET active = 0".into(),
            },
        ],
        error: Some(pgrs::db::QueryError {
            message: "boom".into(),
            statement_index: Some(2),
            statement: Some("SELECT bad;".into()),
        }),
        elapsed_ms: 4,
    });
    app.active_result = 0;
    app.result_cursors = vec![GridCursor::default(), GridCursor::default()];
    app.focus = Focus::Results;
    app.handle_key(key(KeyCode::Down, KeyModifiers::NONE));
    app.handle_key(key(KeyCode::Right, KeyModifiers::NONE));
    assert_eq!(app.result_cursors[0].row, 1);
    assert_eq!(app.result_cursors[0].col, 1);
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(matches!(app.overlay, Some(Overlay::Record(_))));
    app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE));
    app.handle_key(key(KeyCode::Char('y'), KeyModifiers::NONE));
    assert_eq!(app.pending_clipboard.take().as_deref(), Some("Grace"));
    app.handle_key(key(KeyCode::Char('Y'), KeyModifiers::NONE));
    assert_eq!(app.pending_clipboard.take().as_deref(), Some("2\tGrace"));
    // second result tab via ']'
    app.handle_key(key(KeyCode::Char(']'), KeyModifiers::NONE));
    assert_eq!(app.active_result, 1);
    // Typing starts editing SQL seamlessly.
    app.handle_key(key(KeyCode::Char('X'), KeyModifiers::NONE));
    assert_eq!(app.focus, Focus::Editor);
    assert!(app.editor.text().ends_with('X'));

    // Editor shortcuts: Ctrl+L clears undoably, Ctrl+U/K edit lines.
    app.editor.replace_all("SELECT 1;\nSELECT 2;");
    let before_clear = app.editor.text();
    app.handle_key(key(KeyCode::Char('l'), KeyModifiers::CONTROL));
    assert!(app.editor.is_empty());
    app.handle_key(key(KeyCode::Char('z'), KeyModifiers::CONTROL));
    assert_eq!(app.editor.text(), before_clear);

    // Save snippet dialog through Ctrl+S.
    app.handle_key(key(KeyCode::Char('s'), KeyModifiers::CONTROL));
    assert!(matches!(app.overlay, Some(Overlay::SnippetForm(_))));
    type_text(&mut app, "My snippet");
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(app.overlay.is_none());
    assert!(app.data.snippets.iter().any(|s| s.name == "My snippet"));

    // History overlay: Enter loads the selected SQL into the editor.
    app.open_history();
    let _ = render(&mut app, 100, 30);
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(app.focus, Focus::Editor);
    assert_eq!(app.editor.text(), "SELECT * FROM missing_table;");
}

// ---------------------------------------------------------------------------
// Lock screen, vault setup/unlock through real key + mouse events
// ---------------------------------------------------------------------------

#[tokio::test]
async fn lock_screen_setup_lock_and_wrong_password_paths() {
    let dir = tempfile::tempdir().unwrap();
    let vault_path = dir.path().join("vault.pgv");
    let (tx, _rx) = mpsc::unbounded_channel();
    let mut app = App::new(vault_path.clone(), tx, false);
    assert!(matches!(app.locked, Some(LockedUi::Setup { .. })));

    let _ = render(&mut app, 80, 24);
    assert!(find_rect(&app, |h| matches!(h, Hit::LockField(0))).is_some());

    // Short password is rejected.
    type_text(&mut app, "short");
    app.handle_key(key(KeyCode::Tab, KeyModifiers::NONE));
    type_text(&mut app, "short");
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(matches!(app.locked, Some(LockedUi::Setup { .. })));
    assert!(!vault_path.exists());

    // Use the mouse to focus the first field, type a strong password.
    let _ = render(&mut app, 80, 24);
    click_hit(&mut app, |h| matches!(h, Hit::LockField(0)));
    // Clear the existing "short" with Ctrl+U and type a valid pair.
    app.handle_key(key(KeyCode::Char('u'), KeyModifiers::CONTROL));
    type_text(&mut app, "Strong-Vault-2026");
    app.handle_key(key(KeyCode::Tab, KeyModifiers::NONE));
    app.handle_key(key(KeyCode::Char('u'), KeyModifiers::CONTROL));
    type_text(&mut app, "Strong-Vault-2026");
    let _ = render(&mut app, 80, 24);
    click_hit(&mut app, |h| matches!(h, Hit::LockSubmit));
    assert!(app.locked.is_none(), "setup should unlock the new vault");
    assert!(vault_path.exists());
    assert!(app.vault.is_some());

    // Locking clears decrypted vault data and requires the password again.
    app.lock_vault();
    assert!(matches!(app.locked, Some(LockedUi::Unlock { .. })));
    assert!(app.vault.is_none());
    assert!(app.data.connections.is_empty());

    let _ = render(&mut app, 80, 24);
    type_text(&mut app, "wrong-password");
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(matches!(app.locked, Some(LockedUi::Unlock { .. })));
    let term = render(&mut app, 80, 20);
    let text = screen_text(&term);
    assert!(text.contains("Incorrect master password"), "{text}");

    type_text(&mut app, "Strong-Vault-2026");
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(app.locked.is_none());
    assert!(app.vault.is_some());
}

// ---------------------------------------------------------------------------
// AI drawer state logic (no external CLI needed)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn ai_use_sql_inserts_undoably_and_missing_tool_is_safe() {
    let dir = tempfile::tempdir().unwrap();
    let (mut app, _rx, _conn) = test_app(dir.path()).await;
    app.editor.replace_all("SELECT old;");
    // With AI disabled (the default), F3 refuses and leaves the editor alone.
    app.ai.extracted_sql = Some("SELECT should_not_insert;".into());
    app.handle_key(key(KeyCode::F(3), KeyModifiers::NONE));
    assert_eq!(app.editor.text(), "SELECT old;");
    assert!(app.toast.as_ref().unwrap().text.contains("disabled"));

    app.data.settings.ai.enabled = true;
    app.ai.open = true;
    app.ai.running = false;
    app.ai.extracted_sql = Some("SELECT id, name\nFROM users;".into());
    app.focus = Focus::AiPrompt;
    app.handle_key(key(KeyCode::F(3), KeyModifiers::NONE));
    assert_eq!(app.editor.text(), "SELECT id, name\nFROM users;");
    assert_eq!(app.focus, Focus::Editor);
    app.handle_key(key(KeyCode::Char('z'), KeyModifiers::CONTROL));
    assert_eq!(app.editor.text(), "SELECT old;");

    // Run an AI action with a tool that is definitely unavailable.
    app.ai.tools = vec![pgrs::ai::ToolInfo {
        kind: pgrs::ai::ToolKind::Codex,
        path: None,
    }];
    app.ai.selected = 0;
    app.ai.open = true;
    app.overlay = None;
    app.focus = Focus::AiPrompt;
    app.run_ai(AiAction::Ask);
    assert!(!app.ai.running);
    assert!(
        app.toast.as_ref().unwrap().text.contains("not found"),
        "{:?}",
        app.toast.as_ref().map(|t| &t.text)
    );

    // Ask with an empty prompt warns without spawning.
    app.ai.tools = vec![pgrs::ai::ToolInfo {
        kind: pgrs::ai::ToolKind::Opencode,
        // The test binary itself is a portable executable placeholder.
        path: Some(std::env::current_exe().unwrap()),
    }];
    app.ai.prompt.clear();
    app.run_ai(AiAction::Ask);
    assert!(!app.ai.running);
    assert!(app.toast.as_ref().unwrap().text.contains("question"));

    // Explain with empty SQL warns and focuses the editor.
    app.editor.clear();
    app.run_ai(AiAction::Explain);
    assert!(!app.ai.running);
    assert_eq!(app.focus, Focus::Editor);
}

// ---------------------------------------------------------------------------
// Backups state + real SQLite backup through App
// ---------------------------------------------------------------------------

#[tokio::test]
async fn backup_job_creation_run_and_persistence() {
    let dir = tempfile::tempdir().unwrap();
    let (mut app, mut rx, _conn) = test_app(dir.path()).await;

    // Deschedule to Manual so the scheduler never auto-runs during this test,
    // and use a temp folder.
    let out_dir = dir.path().join("out");
    {
        let job = app.data.job_mut("job-1").unwrap();
        job.schedule = Schedule::Manual;
        job.next_run_at = None;
        job.directory = out_dir.to_string_lossy().into_owned();
        job.keep = 2;
    }
    app.switch_nav(NavTab::Backups);
    let _ = render(&mut app, 100, 30);
    click_hit(&mut app, |h| matches!(h, Hit::JobRun));
    assert!(app.running_jobs.contains("job-1"));
    let ev = tokio::time::timeout(Duration::from_secs(10), rx.recv())
        .await
        .unwrap()
        .unwrap();
    app.handle_event(ev);
    assert!(app.running_jobs.is_empty());
    let (last_file_after_run, next_after_manual) = {
        let job = app.data.job("job-1").unwrap();
        assert_eq!(
            job.last_status,
            Some(vault::RunStatus::Success),
            "{:?}",
            job.last_message
        );
        assert!(job.last_file.as_ref().unwrap().ends_with(".sqlite"));
        (job.last_file.clone().unwrap(), job.next_run_at)
    };
    assert_eq!(
        next_after_manual, None,
        "manual job should have no next run"
    );
    assert!(app.backup_logs.iter().any(|l| l.job_id == "job-1" && l.ok));
    let _ = render(&mut app, 100, 30);
    let term = render(&mut app, 80, 24);
    let text = screen_text(&term);
    assert!(text.contains("Enabled · healthy"), "{text}");

    // File exists, non-empty, and is a valid SQLite database with our rows.
    let file = std::path::PathBuf::from(last_file_after_run);
    assert!(file.exists());
    let conn = rusqlite::Connection::open(&file).unwrap();
    let count: i64 = conn
        .query_row("SELECT COUNT(*) FROM users", [], |r| r.get(0))
        .unwrap();
    assert_eq!(count, 3);

    // Running again produces a second archive and retention (keep=2) kicks in.
    app.handle_key(key(KeyCode::Char('r'), KeyModifiers::NONE));
    let ev = tokio::time::timeout(Duration::from_secs(10), rx.recv())
        .await
        .unwrap()
        .unwrap();
    app.handle_event(ev);
    let archives = std::fs::read_dir(&out_dir).unwrap().count();
    assert_eq!(archives, 2, "keep=2 should retain exactly two archives");

    // Paused jobs are skipped by the scheduler; due enabled jobs start.
    {
        let job = app.data.job_mut("job-1").unwrap();
        job.schedule = Schedule::EveryMinutes { minutes: 60 };
        job.enabled = false;
        job.next_run_at = Some(app.now - 10);
    }
    app.scheduler_tick();
    assert!(app.running_jobs.is_empty());
    {
        let job = app.data.job_mut("job-1").unwrap();
        job.enabled = true;
    }
    app.scheduler_tick();
    assert!(app.running_jobs.contains("job-1"));
    let ev = tokio::time::timeout(Duration::from_secs(10), rx.recv())
        .await
        .unwrap()
        .unwrap();
    app.handle_event(ev);
    let next_after_reschedule = app.data.job("job-1").unwrap().next_run_at;
    assert!(
        next_after_reschedule.unwrap() > app.now,
        "next run should be rescheduled in the future"
    );

    // Deleting the job asks for confirmation; existing archives remain.
    app.switch_nav(NavTab::Backups);
    let _ = render(&mut app, 100, 30);
    click_hit(&mut app, |h| matches!(h, Hit::JobDelete));
    assert!(matches!(app.overlay, Some(Overlay::Confirm(_))));
    app.handle_key(key(KeyCode::Char('y'), KeyModifiers::NONE));
    assert!(app.overlay.is_none());
    assert!(app.data.backup_jobs.is_empty());
    assert!(out_dir.exists());
    assert!(std::fs::read_dir(&out_dir).unwrap().count() >= 2);
}

#[tokio::test]
async fn backup_request_paths_and_schedule_helpers_hold() {
    // A request for a missing connection source reports failure, not panic.
    let conn = ConnectionConfig::new_sqlite("x", "/definitely/missing/file.db");
    let req = BackupRequest {
        job_id: "job".into(),
        job_name: "Test".into(),
        connection: conn,
        directory: "/tmp/pgrs-nope-out".into(),
        format: BackupFormat::Snapshot,
        keep: 1,
    };
    let outcome = backup::run_backup(req).await;
    assert!(!outcome.ok);
    assert!(outcome.file.is_none());

    // Wrap helper sanity checks used across the UI.
    assert_eq!(wrap_text("one two three", 7), vec!["one two", "three"]);
    assert_eq!(wrap_text("  indented line that wraps", 12).len(), 3);
    assert_eq!(format_count(1234), "1,234");
    assert_eq!(format_count(1234), "1,234");
}

#[tokio::test]
async fn sqlite_data_browser_pagination_with_many_rows() {
    let dir = tempfile::tempdir().unwrap();
    let (mut app, mut rx, _conn) = test_app(dir.path()).await;
    let conn = rusqlite::Connection::open(dir.path().join("app.db")).unwrap();
    for i in 0..(PAGE_SIZE + 5) {
        conn.execute(
            "INSERT INTO orders (user_id, status, total) VALUES (1, 'paid', ?)",
            rusqlite::params![i as f64],
        )
        .unwrap();
    }
    let table: TableInfo = app
        .schema
        .as_ref()
        .unwrap()
        .tables
        .iter()
        .find(|t| t.name == "orders")
        .cloned()
        .unwrap();
    app.open_table(table);
    wait_table_event(&mut app, &mut rx).await;
    let _ = render(&mut app, 100, 30);
    assert_eq!(app.data_tabs[0].total_rows, Some((PAGE_SIZE + 8) as u64));
    assert_eq!(app.data_tabs[0].rows.len(), PAGE_SIZE as usize);
    app.handle_key(key(KeyCode::Char(']'), KeyModifiers::NONE));
    wait_table_event(&mut app, &mut rx).await;
    let _ = render(&mut app, 100, 30);
    assert_eq!(app.data_tabs[0].page, 1);
    assert_eq!(app.data_tabs[0].rows.len(), 8);
    // Advance page through mouse hit.
    click_hit(&mut app, |h| matches!(h, Hit::DataPrevPage));
    wait_table_event(&mut app, &mut rx).await;
    assert_eq!(app.data_tabs[0].page, 0);
    // Programmatic unused helpers referenced to keep imports intentional.
    let _ = VecDeque::<u8>::new();
    let _pal = PaletteState::new(vec![PaletteItem {
        label: "x".into(),
        hint: "".into(),
        category: "Test",
        command: pgrs::forms::Command::Help,
    }]);
    let _ = HistoryModal::new(Vec::new());
}

// ---------------------------------------------------------------------------
// Settings: opt-in AI assistant, Cmd+, / Ctrl+, / F9, encrypted persistence
// ---------------------------------------------------------------------------

async fn wait_connected_and_schema(app: &mut App, rx: &mut mpsc::UnboundedReceiver<AppEvent>) {
    for _ in 0..20 {
        let ev = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("connect/schema timeout")
            .expect("channel closed");
        let is_schema = matches!(ev, AppEvent::SchemaLoaded { .. });
        app.handle_event(ev);
        if is_schema || (app.session.is_some() && app.schema.is_some() && !app.schema_loading) {
            // If only Connected arrived, wait for SchemaLoaded next unless the
            // schema has already been loaded.
            if app.schema.is_some() && !app.schema_loading {
                return;
            }
        }
    }
    panic!("connection/schema did not complete");
}

#[tokio::test]
async fn settings_shortcuts_default_off_and_persistence() {
    let dir = tempfile::tempdir().unwrap();
    let (mut app, mut rx, _conn) = test_app(dir.path()).await;
    assert!(!app.ai_enabled(), "AI must be off by default");
    let term = render(&mut app, 80, 24);
    let text = screen_text(&term);
    assert!(text.contains("AI off"), "header should show AI off: {text}");
    assert!(
        find_rect(&app, |h| matches!(h, Hit::ToggleAi)).is_none(),
        "toolbar must not offer AI while disabled"
    );

    // F9, Ctrl+, and Cmd+, (Super) all open Settings.
    for modifiers in [
        KeyModifiers::NONE,
        KeyModifiers::CONTROL,
        KeyModifiers::SUPER,
    ] {
        let code = if modifiers == KeyModifiers::NONE {
            KeyCode::F(9)
        } else {
            KeyCode::Char(',')
        };
        app.handle_key(key(code, modifiers));
        assert!(
            matches!(app.overlay, Some(Overlay::Settings(_))),
            "settings should open for {modifiers:?}"
        );
        let _ = render(&mut app, 80, 24);
        app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.overlay.is_none());
    }

    // F2 while AI is disabled redirects to Settings instead of launching anything.
    app.handle_key(key(KeyCode::F(2), KeyModifiers::NONE));
    assert!(matches!(app.overlay, Some(Overlay::Settings(_))));
    let term = render(&mut app, 80, 24);
    let text = screen_text(&term);
    assert!(text.contains("AI ASSISTANT"), "{text}");
    assert!(text.contains("Disabled"), "{text}");
    assert!(text.contains("CONTEXT: LAST ERROR"), "{text}");

    // Enabled is active (field 0). Enable, pick Claude, omit schema + last error,
    // set limits/extra instructions, cycle page size to 200, then save.
    app.handle_key(key(KeyCode::Char(' '), KeyModifiers::NONE));
    app.handle_key(key(KeyCode::Tab, KeyModifiers::NONE)); // Tool
    app.handle_key(key(KeyCode::Right, KeyModifiers::NONE)); // Claude
    app.handle_key(key(KeyCode::Tab, KeyModifiers::NONE)); // Model
    type_text(&mut app, "sonnet");
    app.handle_key(key(KeyCode::Tab, KeyModifiers::NONE)); // Binary override
    app.handle_key(key(KeyCode::Tab, KeyModifiers::NONE)); // Include schema
    app.handle_key(key(KeyCode::Char(' '), KeyModifiers::NONE));
    app.handle_key(key(KeyCode::Tab, KeyModifiers::NONE)); // Include SQL
    app.handle_key(key(KeyCode::Tab, KeyModifiers::NONE)); // Include error
    app.handle_key(key(KeyCode::Char(' '), KeyModifiers::NONE));
    app.handle_key(key(KeyCode::Tab, KeyModifiers::NONE)); // Schema max
    app.handle_key(key(KeyCode::Char('u'), KeyModifiers::CONTROL));
    type_text(&mut app, "5000");
    app.handle_key(key(KeyCode::Tab, KeyModifiers::NONE)); // Timeout
    app.handle_key(key(KeyCode::Char('u'), KeyModifiers::CONTROL));
    type_text(&mut app, "60");
    app.handle_key(key(KeyCode::Tab, KeyModifiers::NONE)); // Extra
    type_text(&mut app, "Prefer CTEs");
    app.handle_key(key(KeyCode::Tab, KeyModifiers::NONE)); // Page size
    app.handle_key(key(KeyCode::Right, KeyModifiers::NONE)); // 200
    app.handle_key(key(KeyCode::Char('s'), KeyModifiers::CONTROL));

    assert!(app.overlay.is_none());
    assert!(app.data.settings.ai.enabled);
    assert!(!app.data.settings.ai.include_schema);
    assert!(app.data.settings.ai.include_sql);
    assert!(!app.data.settings.ai.include_last_error);
    assert_eq!(app.data.settings.ai.schema_max_chars, 5000);
    assert_eq!(app.data.settings.ai.timeout_seconds, 60);
    assert_eq!(app.data.settings.ai.extra_instructions, "Prefer CTEs");
    assert_eq!(
        app.data
            .settings
            .ai
            .tool_models
            .get("claude")
            .map(String::as_str),
        Some("sonnet")
    );
    assert_eq!(
        app.data.settings.preferred_ai_tool.as_deref(),
        Some("claude")
    );
    assert_eq!(app.data.settings.data_page_size, 200);
    // Persisted encrypted in the vault.
    let (_s, loaded) = vault::unlock_vault(&app.vault_path, "password123").unwrap();
    assert!(loaded.settings.ai.enabled);
    assert_eq!(loaded.settings.ai.schema_max_chars, 5000);
    assert_eq!(loaded.settings.ai.timeout_seconds, 60);
    assert_eq!(loaded.settings.preferred_ai_tool.as_deref(), Some("claude"));
    assert_eq!(
        loaded
            .settings
            .ai
            .tool_models
            .get("claude")
            .map(String::as_str),
        Some("sonnet")
    );
    assert_eq!(loaded.settings.data_page_size, 200);

    // Header reflects enabled state, toolbar offers AI again, and new data
    // tabs use the configured page size.
    let term = render(&mut app, 80, 24);
    let text = screen_text(&term);
    assert!(!text.contains("AI off"), "{text}");
    assert!(find_rect(&app, |h| matches!(h, Hit::ToggleAi)).is_some());
    let users = app
        .schema
        .as_ref()
        .unwrap()
        .tables
        .iter()
        .find(|t| t.name == "users")
        .cloned()
        .unwrap();
    app.open_table(users);
    wait_table_event(&mut app, &mut rx).await;
    assert_eq!(app.data_tabs[0].page_size, 200);

    // AI is enabled: F2 opens the drawer.
    app.handle_key(key(KeyCode::F(2), KeyModifiers::NONE));
    assert!(app.ai.open);
    assert_eq!(app.focus, Focus::AiPrompt);
    app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE));
    assert!(!app.ai.open);

    // Open the drawer again, then disable AI from Settings using the mouse.
    // Saving must close the drawer and move focus out of the AI prompt.
    app.handle_key(key(KeyCode::F(2), KeyModifiers::NONE));
    assert!(app.ai.open);
    app.handle_key(key(KeyCode::F(9), KeyModifiers::NONE));
    assert!(matches!(app.overlay, Some(Overlay::Settings(_))));
    let _ = render(&mut app, 100, 30);
    click_hit(&mut app, |h| matches!(h, Hit::SettingsToggle(0)));
    let _ = render(&mut app, 100, 30);
    click_hit(&mut app, |h| matches!(h, Hit::FormSave));
    assert!(app.overlay.is_none());
    assert!(!app.data.settings.ai.enabled);
    assert!(!app.ai.open);
    assert_ne!(app.focus, Focus::AiPrompt);

    // Commands that require AI refuse while disabled and explain why.
    app.editor.replace_all("SELECT 1;");
    app.handle_key(key(KeyCode::F(3), KeyModifiers::NONE));
    assert!(app.toast.as_ref().unwrap().text.contains("disabled"));
}

#[tokio::test]
async fn settings_prompt_privacy_switches_are_enforced_in_the_ui() {
    let dir = tempfile::tempdir().unwrap();
    let (mut app, _rx, _conn) = test_app(dir.path()).await;
    // Enable AI but omit SQL and last-error context.
    app.data.settings.ai.enabled = true;
    app.data.settings.ai.include_sql = false;
    app.data.settings.ai.include_last_error = false;
    app.data.settings.ai.include_schema = false;
    app.editor.replace_all("SELECT * FROM users;");
    app.data.settings.ai.tool_paths.insert(
        "opencode".into(),
        // Portable executable placeholder; no request should be spawned below.
        std::env::current_exe()
            .unwrap()
            .to_string_lossy()
            .into_owned(),
    );
    app.ai.tools = app.detect_ai_tools();
    app.ai.selected = 0;

    // Explain/Optimize/Fix need SQL context; refusal happens before spawning.
    for action in [AiAction::Explain, AiAction::Optimize] {
        app.run_ai(action);
        assert!(!app.ai.running);
        let toast = app.toast.as_ref().unwrap().text.clone();
        assert!(toast.contains("needs the current SQL"), "{toast}");
    }
    // Fix checks that a last error exists first, then the SQL context switch.
    app.last_query_error = Some("near \"nope\": syntax error".into());
    app.run_ai(AiAction::Fix);
    assert!(!app.ai.running);
    let toast = app.toast.as_ref().unwrap().text.clone();
    assert!(toast.contains("needs the current SQL"), "{toast}");
    // Even with SQL enabled, Fix needs the last-error context switch.
    app.data.settings.ai.include_sql = true;
    app.run_ai(AiAction::Fix);
    assert!(!app.ai.running);
    let toast = app.toast.as_ref().unwrap().text.clone();
    assert!(toast.contains("needs the last error"), "{toast}");
    // Ask with an empty prompt is still validated normally.
    app.ai.prompt.clear();
    app.data.settings.ai.enabled = true;
    app.run_ai(AiAction::Ask);
    assert!(!app.ai.running);
    assert!(app.toast.as_ref().unwrap().text.contains("question"));
}

// ---------------------------------------------------------------------------
// Two-step confirmation for creating a missing SQLite database
// ---------------------------------------------------------------------------

#[tokio::test]
async fn sqlite_creation_requires_confirmation_and_existing_files_open_directly() {
    let dir = tempfile::tempdir().unwrap();
    let (mut app, mut rx, _conn) = test_app(dir.path()).await;
    let ghost = dir.path().join("fresh.sqlite");
    let ghost_str = ghost.to_string_lossy().into_owned();
    assert!(!ghost.exists());

    // Fill the form through real key events.
    app.open_new_connection_form(DbKind::Sqlite);
    assert!(matches!(app.overlay, Some(Overlay::ConnectionForm(_))));
    type_text(&mut app, "Fresh DB");
    app.handle_key(key(KeyCode::Tab, KeyModifiers::NONE)); // Kind
    app.handle_key(key(KeyCode::Tab, KeyModifiers::NONE)); // Path
    type_text(&mut app, &ghost_str);
    let _ = render(&mut app, 100, 30);
    // First Save: step 1 — a confirmation appears; nothing is created yet.
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(app.pending_connection_form.is_some());
    let is_confirm = matches!(
        app.overlay,
        Some(Overlay::Confirm(ref d)) if d.action == pgrs::forms::ConfirmAction::CreateSqliteDatabase && !d.confirm_selected
    );
    assert!(is_confirm, "expected a default-Cancel confirmation dialog");
    assert!(
        !ghost.exists(),
        "no file may be created before confirmation"
    );
    assert!(!app.data.connections.iter().any(|c| c.name == "Fresh DB"));
    let term = render(&mut app, 100, 30);
    let text = screen_text(&term);
    assert!(text.contains("Create new SQLite database?"), "{text}");
    assert!(
        text.contains("Existing files are never overwritten"),
        "{text}"
    );
    assert!(find_rect(&app, |h| matches!(h, Hit::ConfirmYes)).is_some());
    assert!(find_rect(&app, |h| matches!(h, Hit::ConfirmNo)).is_some());

    // Cancel: the filled form comes back untouched and no file exists.
    click_hit(&mut app, |h| matches!(h, Hit::ConfirmNo));
    assert!(app.pending_connection_form.is_none());
    match app.overlay.as_ref() {
        Some(Overlay::ConnectionForm(f)) => {
            assert_eq!(f.name.value, "Fresh DB");
            assert_eq!(f.path.value, ghost_str);
        }
        _ => panic!("connection form should be restored after cancelling"),
    }
    assert!(!ghost.exists());

    // Second Save + explicit 'y' confirmation creates and connects.
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(matches!(app.overlay, Some(Overlay::Confirm(_))));
    app.handle_key(key(KeyCode::Char('y'), KeyModifiers::NONE));
    assert!(app.overlay.is_none());
    assert!(app.pending_connection_form.is_none());
    assert!(
        ghost.exists(),
        "confirmed creation should create the database file"
    );
    let bytes = std::fs::read(&ghost).unwrap();
    assert!(
        bytes.starts_with(b"SQLite format 3\0"),
        "file must be a valid SQLite DB"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&ghost).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    let new_conn = app
        .data
        .connections
        .iter()
        .find(|c| c.name == "Fresh DB")
        .cloned()
        .expect("new connection saved");
    assert_eq!(app.active_conn.as_deref(), Some(new_conn.id.as_str()));
    wait_connected_and_schema(&mut app, &mut rx).await;
    assert_eq!(app.conn_status, ConnStatus::Ready);
    assert!(app.schema.as_ref().unwrap().tables.is_empty());
    let _ = render(&mut app, 100, 30);

    // Existing files need no confirmation: Save opens them directly.
    let existing = dir.path().join("existing.sqlite");
    std::fs::write(&existing, b"").unwrap();
    // Make it a valid empty database via our own creation helper path? It is
    // zero bytes, which SQLite accepts as an empty DB, but connect validates.
    app.open_new_connection_form(DbKind::Sqlite);
    type_text(&mut app, "Existing DB");
    app.handle_key(key(KeyCode::Tab, KeyModifiers::NONE));
    app.handle_key(key(KeyCode::Tab, KeyModifiers::NONE));
    type_text(&mut app, existing.to_string_lossy().as_ref());
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(
        !matches!(app.overlay, Some(Overlay::Confirm(_))),
        "existing files open directly"
    );
    assert!(app.overlay.is_none());
    assert!(app.data.connections.iter().any(|c| c.name == "Existing DB"));

    // A missing parent folder is a validation error, never a confirmation.
    app.open_new_connection_form(DbKind::Sqlite);
    type_text(&mut app, "Bad Path");
    app.handle_key(key(KeyCode::Tab, KeyModifiers::NONE));
    app.handle_key(key(KeyCode::Tab, KeyModifiers::NONE));
    type_text(
        &mut app,
        dir.path()
            .join("nope")
            .join("x.db")
            .to_string_lossy()
            .as_ref(),
    );
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(app.pending_connection_form.is_none());
    match app.overlay.as_ref() {
        Some(Overlay::ConnectionForm(f)) => {
            assert!(
                f.error
                    .as_deref()
                    .unwrap_or("")
                    .contains("Parent folder does not exist")
            );
        }
        _ => panic!("form should remain open with error"),
    }
}

// ---------------------------------------------------------------------------
// Inline cell editing: keyboard, mouse, NULLs, errors, read-only safety
// ---------------------------------------------------------------------------

async fn wait_cell_update(
    app: &mut App,
    rx: &mut mpsc::UnboundedReceiver<AppEvent>,
) -> Result<(), String> {
    for _ in 0..20 {
        let ev = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("cell update timeout")
            .expect("channel closed");
        if let AppEvent::CellUpdateDone { result, .. } = &ev {
            let out = result.clone();
            app.handle_event(ev);
            return out;
        }
        app.handle_event(ev);
    }
    panic!("no CellUpdateDone event");
}

fn db_scalar_i64(path: &Path, sql: &str) -> i64 {
    let conn = rusqlite::Connection::open(path).unwrap();
    conn.query_row(sql, [], |r| r.get(0)).unwrap()
}

fn db_text(path: &Path, sql: &str) -> Option<String> {
    let conn = rusqlite::Connection::open(path).unwrap();
    conn.query_row(sql, [], |r| r.get(0)).unwrap()
}

async fn open_users(app: &mut App, rx: &mut mpsc::UnboundedReceiver<AppEvent>) -> usize {
    let users = app
        .schema
        .as_ref()
        .unwrap()
        .tables
        .iter()
        .find(|t| t.name == "users")
        .cloned()
        .unwrap();
    app.open_table(users);
    wait_table_event(app, rx).await;
    app.data_tabs.len() - 1
}

#[tokio::test]
async fn inline_cell_editing_by_keyboard_saves_nulls_and_preserves_errors() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("app.db");
    let (mut app, mut rx, _conn) = test_app(dir.path()).await;
    let tab_idx = open_users(&mut app, &mut rx).await;
    let _ = render(&mut app, 100, 30);
    let cols = app.data_tabs[tab_idx].columns.clone();
    let col = |name: &str| cols.iter().position(|c| c == name).unwrap();
    let tab_id = app.data_tabs[tab_idx].id;
    assert_eq!(
        app.data_tabs[tab_idx].rows[1][col("name")],
        Cell::text("Grace Hopper")
    );

    // --- Keyboard edit + save on the name cell of row 2 (Grace). ---
    {
        let tab = &mut app.data_tabs[tab_idx];
        tab.cursor.row = 1;
        tab.cursor.col = col("name");
    }
    app.focus = Focus::DataGrid;
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(app.focus, Focus::DataEdit);
    let edit = app.cell_edit.as_ref().expect("cell edit active");
    assert_eq!(edit.tab_id, tab_id);
    assert_eq!(edit.input.value, "Grace Hopper");
    assert!(!edit.set_null);
    // Typing/backspace edits the draft, not the database.
    app.handle_key(key(KeyCode::Char('!'), KeyModifiers::NONE));
    let term = render(&mut app, 100, 30);
    let text = screen_text(&term);
    assert!(text.contains("Grace Hopper!"), "{text}");
    assert_eq!(
        db_text(&db_path, "SELECT name FROM users WHERE id = 2").as_deref(),
        Some("Grace Hopper")
    );
    // Esc cancels without writing.
    app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE));
    assert!(app.cell_edit.is_none());
    assert_eq!(app.focus, Focus::DataGrid);

    // Enter again, clear with Ctrl+U, type a new value, save with Enter.
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    app.handle_key(key(KeyCode::Char('u'), KeyModifiers::CONTROL));
    type_text(&mut app, "Grace B. Hopper");
    assert_eq!(
        app.cell_edit.as_ref().unwrap().input.value,
        "Grace B. Hopper"
    );
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(app.cell_edit.is_none());
    assert_eq!(app.pending_cell_updates, 1);
    assert_eq!(app.focus, Focus::DataGrid);
    // While the update is in flight, another edit is refused.
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(app.cell_edit.is_none());
    assert!(app.pending_cell_updates == 1);

    // A successful update triggers a background reload so filters/sorting and
    // totals reflect the change.
    let res = wait_cell_update(&mut app, &mut rx).await;
    assert!(res.is_ok(), "{res:?}");
    assert_eq!(app.pending_cell_updates, 0);
    assert!(
        app.data_tabs[tab_idx].loading,
        "successful update should reload the page"
    );
    wait_table_event(&mut app, &mut rx).await;
    let _ = render(&mut app, 100, 30);
    assert_eq!(
        app.data_tabs[tab_idx].rows[1][col("name")],
        Cell::text("Grace B. Hopper")
    );
    assert_eq!(
        db_text(&db_path, "SELECT name FROM users WHERE id = 2").as_deref(),
        Some("Grace B. Hopper")
    );

    // --- Set a nullable cell to NULL with F8, then commit. (Ada's bio) ---
    {
        let tab = &mut app.data_tabs[tab_idx];
        tab.cursor.row = 0;
        tab.cursor.col = col("bio");
    }
    app.handle_key(key(KeyCode::Char('e'), KeyModifiers::NONE));
    assert_eq!(app.focus, Focus::DataEdit);
    assert!(!app.cell_edit.as_ref().unwrap().set_null);
    app.handle_key(key(KeyCode::F(8), KeyModifiers::NONE));
    assert!(app.cell_edit.as_ref().unwrap().set_null);
    let term = render(&mut app, 100, 30);
    let text = screen_text(&term);
    assert!(text.contains("NULL"), "{text}");
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let res = wait_cell_update(&mut app, &mut rx).await;
    assert!(res.is_ok(), "{res:?}");
    wait_table_event(&mut app, &mut rx).await;
    let _ = render(&mut app, 100, 30);
    assert_eq!(app.data_tabs[tab_idx].rows[0][col("bio")], Cell::null());
    assert_eq!(
        db_scalar_i64(&db_path, "SELECT bio IS NULL FROM users WHERE id = 1"),
        1
    );

    // --- Editing a cell that was NULL: typing switches it back to a value. ---
    app.handle_key(key(KeyCode::Char('e'), KeyModifiers::NONE));
    assert!(app.cell_edit.as_ref().unwrap().set_null);
    type_text(&mut app, "restored bio");
    assert!(!app.cell_edit.as_ref().unwrap().set_null);
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let res = wait_cell_update(&mut app, &mut rx).await;
    assert!(res.is_ok(), "{res:?}");
    wait_table_event(&mut app, &mut rx).await;
    let _ = render(&mut app, 100, 30);
    assert_eq!(
        db_text(&db_path, "SELECT bio FROM users WHERE id = 1").as_deref(),
        Some("restored bio")
    );

    // --- No-op save does not issue an UPDATE. ---
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let before = app.pending_cell_updates;
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(
        app.pending_cell_updates, before,
        "unchanged cell must not update"
    );
    assert!(app.toast.as_ref().unwrap().text.contains("No changes"));

    // --- UNIQUE violation: dialog shown, draft preserved and reopened. ---
    {
        let tab = &mut app.data_tabs[tab_idx];
        tab.cursor.row = 1;
        tab.cursor.col = col("email");
    }
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    app.handle_key(key(KeyCode::Char('u'), KeyModifiers::CONTROL));
    type_text(&mut app, "ada@example.com");
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let res = wait_cell_update(&mut app, &mut rx).await;
    let err = res.unwrap_err();
    assert!(err.contains("UNIQUE"), "{err}");
    assert_eq!(app.pending_cell_updates, 0);
    assert!(matches!(app.overlay, Some(Overlay::Message(_))));
    assert_eq!(app.focus, Focus::DataEdit);
    let preserved = app.cell_edit.as_ref().expect("draft reopened");
    assert_eq!(preserved.input.value, "ada@example.com");
    assert_eq!((preserved.row, preserved.col), (1, col("email")));
    let term = render(&mut app, 100, 30);
    let text = screen_text(&term);
    assert!(text.contains("Could not update cell"), "{text}");
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE)); // dismiss dialog
    assert!(app.overlay.is_none());
    assert_eq!(
        app.focus,
        Focus::DataEdit,
        "focus returns to the preserved draft"
    );
    // Fix the draft, save successfully.
    app.handle_key(key(KeyCode::Char('u'), KeyModifiers::CONTROL));
    type_text(&mut app, "grace@example.org");
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let res = wait_cell_update(&mut app, &mut rx).await;
    assert!(res.is_ok(), "{res:?}");
    wait_table_event(&mut app, &mut rx).await;
    let _ = render(&mut app, 100, 30);
    assert_eq!(
        db_text(&db_path, "SELECT email FROM users WHERE id = 2").as_deref(),
        Some("grace@example.org")
    );
}

#[tokio::test]
async fn inline_cell_editing_mouse_context_menu_and_readonly_guards() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("app.db");
    let (mut app, mut rx, _conn) = test_app(dir.path()).await;
    let tab_idx = open_users(&mut app, &mut rx).await;
    let _ = render(&mut app, 100, 30);
    let cols = app.data_tabs[tab_idx].columns.clone();
    let name_col = cols.iter().position(|c| c == "name").unwrap();
    let bio_col = cols.iter().position(|c| c == "bio").unwrap();

    // Single click selects; second click (double-click) opens the inline editor.
    let cell_rect = find_rect(
        &app,
        |h| matches!(h, Hit::DataCell { row: 0, col } if *col == name_col),
    )
    .unwrap();
    let (cx, cy) = (cell_rect.x + 2, cell_rect.y);
    click_at(&mut app, cx, cy, MouseButton::Left);
    assert_eq!(app.focus, Focus::DataGrid);
    click_at(&mut app, cx, cy, MouseButton::Left);
    assert_eq!(app.focus, Focus::DataEdit);
    let _ = render(&mut app, 100, 30);
    assert!(find_rect(&app, |h| matches!(h, Hit::CellEditNull)).is_some());
    assert!(find_rect(&app, |h| matches!(h, Hit::CellEditSave)).is_some());
    assert!(find_rect(&app, |h| matches!(h, Hit::CellEditCancel)).is_some());
    // Type a suffix, then Save with the mouse.
    app.handle_key(key(KeyCode::Char(' '), KeyModifiers::NONE));
    app.handle_key(key(KeyCode::Char('X'), KeyModifiers::NONE));
    assert_eq!(
        app.cell_edit.as_ref().unwrap().input.value,
        "Ada Lovelace X"
    );
    let _ = render(&mut app, 100, 30);
    click_hit(&mut app, |h| matches!(h, Hit::CellEditSave));
    let res = wait_cell_update(&mut app, &mut rx).await;
    assert!(res.is_ok(), "{res:?}");
    wait_table_event(&mut app, &mut rx).await;
    let _ = render(&mut app, 100, 30);
    assert_eq!(
        db_text(&db_path, "SELECT name FROM users WHERE id = 1").as_deref(),
        Some("Ada Lovelace X")
    );

    // Mouse NULL pill toggles without saving; Cancel discards.
    {
        let tab = &mut app.data_tabs[tab_idx];
        tab.cursor.row = 0;
        tab.cursor.col = bio_col;
    }
    app.focus = Focus::DataGrid;
    let _ = render(&mut app, 100, 30);
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let _ = render(&mut app, 100, 30);
    click_hit(&mut app, |h| matches!(h, Hit::CellEditNull));
    assert!(app.cell_edit.as_ref().unwrap().set_null);
    let _ = render(&mut app, 100, 30);
    click_hit(&mut app, |h| matches!(h, Hit::CellEditNull));
    assert!(!app.cell_edit.as_ref().unwrap().set_null);
    let _ = render(&mut app, 100, 30);
    click_hit(&mut app, |h| matches!(h, Hit::CellEditCancel));
    assert!(app.cell_edit.is_none());
    assert_eq!(app.focus, Focus::DataGrid);
    assert_eq!(
        db_text(&db_path, "SELECT bio FROM users WHERE id = 1").as_deref(),
        Some("pioneer")
    );

    // Clicking another cell while editing cancels the draft (never saves implicitly).
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    app.handle_key(key(KeyCode::Char('Z'), KeyModifiers::NONE));
    let other = find_rect(
        &app,
        |h| matches!(h, Hit::DataCell { row: 1, col } if *col == name_col),
    );
    if let Some(r) = other {
        click_at(&mut app, r.x + 2, r.y, MouseButton::Left);
        assert!(app.cell_edit.is_none());
        assert_eq!(app.focus, Focus::DataGrid);
        assert_eq!(app.data_tabs[tab_idx].cursor.row, 1);
    }
    let _ = render(&mut app, 100, 30);
    assert_eq!(
        db_text(&db_path, "SELECT bio FROM users WHERE id = 1").as_deref(),
        Some("pioneer")
    );

    // Right-click a data cell: context menu -> Edit cell, Row details, copies.
    click_at(&mut app, cx, cy, MouseButton::Right);
    assert!(matches!(app.overlay, Some(Overlay::Context(_))));
    let term = render(&mut app, 100, 30);
    let text = screen_text(&term);
    assert!(text.contains("Edit cell"), "{text}");
    assert!(text.contains("Row details"), "{text}");
    // Select "Row details" and activate.
    app.handle_key(key(KeyCode::Down, KeyModifiers::NONE));
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(matches!(app.overlay, Some(Overlay::Record(_))));
    app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE));

    // Read-only: a table without a primary key refuses inline editing.
    let notes = app
        .schema
        .as_ref()
        .unwrap()
        .tables
        .iter()
        .find(|t| t.name == "notes")
        .cloned()
        .unwrap();
    app.open_table(notes);
    wait_table_event(&mut app, &mut rx).await;
    let _ = render(&mut app, 100, 30);
    let text = screen_text(&render(&mut app, 100, 30));
    assert!(text.contains("read-only"), "{text}");
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(app.cell_edit.is_none());
    assert!(app.toast.as_ref().unwrap().text.contains("no primary key"));

    // Read-only: views refuse inline editing with a clear reason and title marker.
    let view = app
        .schema
        .as_ref()
        .unwrap()
        .tables
        .iter()
        .find(|t| t.name == "active_users")
        .cloned()
        .unwrap();
    app.open_table(view);
    wait_table_event(&mut app, &mut rx).await;
    let term = render(&mut app, 100, 30);
    let text = screen_text(&term);
    assert!(text.contains("view · read-only"), "{text}");
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(app.cell_edit.is_none());
    assert!(
        app.toast
            .as_ref()
            .unwrap()
            .text
            .contains("Views are read-only")
    );
    // Double clicking a view cell is equally refused.
    let vrect = find_rect(&app, |h| matches!(h, Hit::DataCell { .. })).unwrap();
    click_at(&mut app, vrect.x + 2, vrect.y, MouseButton::Left);
    click_at(&mut app, vrect.x + 2, vrect.y, MouseButton::Left);
    assert!(app.cell_edit.is_none());
    assert_eq!(app.pending_cell_updates, 0);
}

// ---------------------------------------------------------------------------
// Interface polish: status context, grid indicators, backdrop dim, history
// search, AI markdown rendering and data-browser affordances
// ---------------------------------------------------------------------------

fn last_status_line(terminal: &Terminal<TestBackend>) -> String {
    screen_text(terminal)
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("")
        .to_string()
}

#[tokio::test]
async fn polish_sidebar_counts_status_hints_palette_and_backdrop_dim() {
    let dir = tempfile::tempdir().unwrap();
    let (mut app, _rx, _conn) = test_app(dir.path()).await;

    // Sidebar tabs show counts and table rows show their column count.
    let term = render(&mut app, 100, 30);
    let text = screen_text(&term);
    assert!(text.contains("Objects 4"), "{text}");
    assert!(text.contains("Saved 1"), "{text}");
    let users_row = text
        .lines()
        .find(|line| line.contains("▦ users"))
        .expect("users row visible");
    assert!(users_row.contains("6"), "{users_row}");

    // Status hints only draw complete key/label pairs (no clipped ellipsis).
    let status = last_status_line(&term);
    assert!(
        status.contains("F5") && status.contains("Ctrl+P"),
        "{status}"
    );
    assert!(!status.contains('…'), "{status}");
    assert!(status.contains("Ln 1, Col 1"), "{status}");

    // Multi-line count and selection size appear in the right-hand context.
    app.editor.replace_all("SELECT 1;\nSELECT 2;");
    let term = render(&mut app, 100, 30);
    assert!(last_status_line(&term).contains("Ln 1, Col 1 · 2 lines"));
    app.focus = Focus::Editor;
    app.handle_key(key(KeyCode::Right, KeyModifiers::SHIFT));
    app.handle_key(key(KeyCode::Right, KeyModifiers::SHIFT));
    let term = render(&mut app, 100, 30);
    let status = last_status_line(&term);
    assert!(status.contains("Sel 2"), "{status}");
    app.editor.replace_all("");

    // Command palette: full category names, selected-row accent bar, match
    // count in footer and status context, plus a dimmed workspace backdrop.
    app.open_palette();
    let term = render(&mut app, 100, 30);
    let text = screen_text(&term);
    assert!(text.contains("CONNECTIONS"), "{text}");
    assert!(!text.contains("CONNECTION…"), "{text}");
    assert!(text.contains('▌'), "{text}");
    let (matched, total) = match app.overlay.as_ref() {
        Some(Overlay::Palette(p)) => (p.filtered.len(), p.items.len()),
        _ => panic!("palette should be open"),
    };
    assert!(
        text.contains(&format!("{matched} of {total} ·")),
        "footer should show the match count: {text}"
    );
    let status = last_status_line(&term);
    assert!(
        status.contains(&format!("{matched} of {total} matches")),
        "{status}"
    );
    let modal = app.layout.modal.expect("palette modal rect");
    {
        let buf = term.backend().buffer();
        // Outside the modal the header chip is dimmed (no longer its vivid accent).
        let outside = buf.cell((0, 0)).unwrap();
        assert_ne!(
            outside.bg,
            pgrs::ui::C_ACCENT_STRONG,
            "backdrop must be dimmed"
        );
        // Inside the modal and along the status bar colours stay untouched.
        let inside = buf.cell((modal.x + 2, modal.bottom() - 2)).unwrap();
        assert_eq!(inside.bg, pgrs::ui::C_SURFACE);
        let status_cell = buf.cell((0, 29)).unwrap();
        assert_eq!(status_cell.bg, pgrs::ui::C_SURFACE);
    }
    app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE));
    assert!(app.overlay.is_none());
}

#[tokio::test]
async fn grid_overflow_indicators_scrollbar_and_row_highlight_render() {
    let dir = tempfile::tempdir().unwrap();
    let (mut app, _rx, _conn) = test_app(dir.path()).await;
    let columns: Vec<String> = (0..8).map(|i| format!("column_name_{i}")).collect();
    let rows: Vec<Vec<Cell>> = (0..40)
        .map(|r| {
            columns
                .iter()
                .map(|_| Cell::text(format!("value {r}")))
                .collect()
        })
        .collect();
    app.outcome = Some(QueryOutcome {
        results: vec![pgrs::db::QueryResult {
            columns,
            rows,
            rows_affected: None,
            truncated: false,
            statement_preview: "SELECT * FROM big_table".into(),
        }],
        error: None,
        elapsed_ms: 3,
    });
    app.result_cursors = vec![GridCursor::default()];
    app.focus = Focus::Results;
    let term = render(&mut app, 80, 24);
    let text = screen_text(&term);
    assert!(
        text.contains('›'),
        "hidden columns to the right need a chevron: {text}"
    );
    assert!(
        text.contains('█'),
        "overflowing rows need a scrollbar thumb: {text}"
    );

    // The cursor row gets a faint full-row band that neighbouring rows lack.
    let selected = find_rect(&app, |h| {
        matches!(
            h,
            Hit::ResultCell {
                tab: 0,
                row: 0,
                col: 1
            }
        )
    })
    .unwrap();
    let below = find_rect(&app, |h| {
        matches!(
            h,
            Hit::ResultCell {
                tab: 0,
                row: 1,
                col: 1
            }
        )
    })
    .unwrap();
    let buf = term.backend().buffer();
    assert_eq!(
        buf.cell((selected.x, selected.y)).unwrap().bg,
        pgrs::ui::C_ROW_SELECT
    );
    assert_ne!(
        buf.cell((below.x, below.y)).unwrap().bg,
        pgrs::ui::C_ROW_SELECT
    );

    // Moving to the last column reveals the left overflow chevron.
    app.handle_key(key(KeyCode::End, KeyModifiers::NONE));
    let term = render(&mut app, 80, 24);
    let text = screen_text(&term);
    assert!(
        text.contains('‹'),
        "hidden columns to the left need a chevron: {text}"
    );
}

#[tokio::test]
async fn data_browser_surfaces_editability_and_discards_unapplied_filter_drafts() {
    let dir = tempfile::tempdir().unwrap();
    let (mut app, mut rx, _conn) = test_app(dir.path()).await;

    // Empty Data workspace explains browsing AND inline editing.
    app.switch_nav(NavTab::Data);
    let term = render(&mut app, 100, 30);
    let text = screen_text(&term);
    assert!(text.contains("Browse & edit table data"), "{text}");
    assert!(text.contains("inline edit with a primary key"), "{text}");
    assert!(!text.contains("read-only row browser"), "{text}");

    let users = app
        .schema
        .as_ref()
        .unwrap()
        .tables
        .iter()
        .find(|t| t.name == "users")
        .cloned()
        .unwrap();
    app.open_table(users);
    wait_table_event(&mut app, &mut rx).await;
    let term = render(&mut app, 100, 30);
    let text = screen_text(&term);
    assert!(text.contains("table · editable"), "{text}");

    // Leaving the filter field discards an unapplied draft.
    click_hit(&mut app, |h| matches!(h, Hit::DataFilterField));
    assert_eq!(app.focus, Focus::DataFilter);
    type_text(&mut app, "active = 1");
    let term = render(&mut app, 100, 30);
    assert!(screen_text(&term).contains("active = 1"));
    let cell = find_rect(&app, |h| matches!(h, Hit::DataCell { row: 0, col: 0 })).unwrap();
    click_at(&mut app, cell.x + 1, cell.y, MouseButton::Left);
    assert_eq!(app.focus, Focus::DataGrid);
    assert_eq!(app.data_tabs[0].filter_input.value, "");
    let term = render(&mut app, 100, 30);
    assert!(!screen_text(&term).contains("active = 1"));

    // Applying a filter marks both the panel title and the status context.
    click_hit(&mut app, |h| matches!(h, Hit::DataFilterField));
    type_text(&mut app, "active = 1");
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    wait_table_event(&mut app, &mut rx).await;
    let term = render(&mut app, 100, 30);
    let text = screen_text(&term);
    assert!(text.contains("filtered · 2 rows"), "{text}");
    let status = last_status_line(&term);
    assert!(status.contains("filtered"), "{status}");

    // Sorting shows the active column/direction in the status context.
    app.handle_key(key(KeyCode::Char('s'), KeyModifiers::NONE));
    wait_table_event(&mut app, &mut rx).await;
    let term = render(&mut app, 100, 30);
    let status = last_status_line(&term);
    assert!(status.contains("sort id ▲"), "{status}");

    // Esc in the filter field restores the applied expression.
    click_hit(&mut app, |h| matches!(h, Hit::DataFilterField));
    type_text(&mut app, " AND 1=0");
    app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE));
    assert_eq!(app.focus, Focus::DataGrid);
    assert_eq!(app.data_tabs[0].filter_input.value, "active = 1");
}

#[tokio::test]
async fn history_modal_filters_queries_and_loads_the_matching_entry() {
    let dir = tempfile::tempdir().unwrap();
    let (mut app, _rx, _conn) = test_app(dir.path()).await;
    let now = app.now;
    app.data.history.insert(
        0,
        HistoryEntry {
            ts: now + 5,
            sql: "SELECT * FROM orders WHERE total > 100;".into(),
            connection: "Prod PostgreSQL".into(),
            kind: DbKind::Postgres,
            ok: true,
            elapsed_ms: 8,
            rows: Some(4),
            summary: "4 rows".into(),
        },
    );
    app.data.history.push(HistoryEntry {
        ts: now - 5,
        sql: "SELECT * FROM missing_table;".into(),
        connection: "Prod PostgreSQL".into(),
        kind: DbKind::Postgres,
        ok: false,
        elapsed_ms: 2,
        rows: None,
        summary: "relation \"missing_table\" does not exist".into(),
    });
    app.open_history();
    let term = render(&mut app, 100, 30);
    let text = screen_text(&term);
    assert!(text.contains("Query History"), "{text}");
    assert!(text.contains("3 of 3"), "{text}");
    assert!(text.contains("Filter history"), "{text}");

    // Typing filters entries live by SQL, connection and summary/status.
    type_text(&mut app, "orders");
    let term = render(&mut app, 100, 30);
    let text = screen_text(&term);
    assert!(text.contains("1 of 3"), "{text}");
    assert!(text.contains("SELECT * FROM orders"), "{text}");
    assert!(!text.contains("SELECT 1;"), "{text}");
    let status = last_status_line(&term);
    assert!(status.contains("1 of 3 queries"), "{status}");

    // Enter loads the filtered entry into the editor.
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(app.overlay.is_none());
    assert_eq!(app.focus, Focus::Editor);
    assert_eq!(app.editor.text(), "SELECT * FROM orders WHERE total > 100;");
    assert!(
        app.toast
            .as_ref()
            .unwrap()
            .text
            .contains("History query loaded")
    );

    // Filtering by status labels ("failed") then double-clicking loads the row.
    app.open_history();
    let _ = render(&mut app, 100, 30);
    type_text(&mut app, "failed");
    let term = render(&mut app, 100, 30);
    let text = screen_text(&term);
    assert!(text.contains("1 of 3"), "{text}");
    assert!(text.contains("SELECT * FROM missing_table;"), "{text}");
    let row = find_rect(&app, |h| matches!(h, Hit::HistoryItem(0))).unwrap();
    click_at(&mut app, row.x + 5, row.y, MouseButton::Left);
    click_at(&mut app, row.x + 5, row.y, MouseButton::Left);
    assert!(app.overlay.is_none());
    assert_eq!(app.editor.text(), "SELECT * FROM missing_table;");

    // Clearing the filter brings every entry back, and an unmatched filter
    // shows an explanatory empty state instead of an empty list.
    app.open_history();
    let _ = render(&mut app, 100, 30);
    type_text(&mut app, "zzz-no-such-query");
    let term = render(&mut app, 100, 30);
    let text = screen_text(&term);
    assert!(text.contains("0 of 3"), "{text}");
    assert!(
        text.contains("No history entries match this filter."),
        "{text}"
    );
}

#[tokio::test]
async fn ai_drawer_styles_markdown_headings_bullets_and_code_blocks() {
    let dir = tempfile::tempdir().unwrap();
    let (mut app, _rx, _conn) = test_app(dir.path()).await;
    app.data.settings.ai.enabled = true;
    app.ai.open = true;
    app.focus = Focus::AiPrompt;
    app.ai.output = "## Summary\n\nUse `idx_orders` and **index** scans.\n\n- first item\n- second item\n\n```sql\nSELECT id\nFROM orders;\n```\n\n> quoted note".to_string();
    app.ai.auto_scroll = false;
    app.ai.scroll = 0;
    let term = render(&mut app, 140, 36);
    let text = screen_text(&term);
    assert!(text.contains("▎ Summary"), "{text}");
    assert!(text.contains("Use idx_orders and index scans."), "{text}");
    assert!(text.contains("• first item"), "{text}");
    assert!(text.contains("SELECT id"), "{text}");
    assert!(text.contains("▏ quoted note"), "{text}");
    assert!(!text.contains("```"), "{text}");
    assert!(!text.contains("**"), "{text}");

    // Fenced SQL is drawn on the elevated code background.
    let out = app.layout.ai_output.expect("ai output visible");
    let buf = term.backend().buffer();
    let mut has_code_bg = false;
    for y in out.y..out.bottom() {
        for x in out.x..out.right() {
            if buf.cell((x, y)).unwrap().bg == pgrs::ui::C_EDITOR_LINE {
                has_code_bg = true;
            }
        }
    }
    assert!(has_code_bg, "fenced code should use the code background");
    assert!(last_status_line(&term).contains("Enter send"));
}

#[tokio::test]
async fn overlay_status_context_editor_selection_and_error_guidance_adapt() {
    let dir = tempfile::tempdir().unwrap();
    let (mut app, _rx, _conn) = test_app(dir.path()).await;

    // Settings reports the active field position instead of repeating hints.
    app.handle_key(key(KeyCode::F(9), KeyModifiers::NONE));
    let term = render(&mut app, 100, 30);
    let status = last_status_line(&term);
    assert!(
        status.contains(&format!(
            "Field 1/{} · AI ASSISTANT",
            pgrs::forms::SETTINGS_FIELDS.len()
        )),
        "{status}"
    );
    app.handle_key(key(KeyCode::Tab, KeyModifiers::NONE));
    let term = render(&mut app, 100, 30);
    let status = last_status_line(&term);
    assert!(status.contains("Field 2/11 · TOOL"), "{status}");
    app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE));

    // Connection form: visible field count follows the selected database kind.
    app.open_new_connection_form(DbKind::Sqlite);
    let term = render(&mut app, 100, 30);
    assert!(last_status_line(&term).contains("Field 1/3 · NAME"));
    app.handle_key(key(KeyCode::Tab, KeyModifiers::NONE));
    app.handle_key(key(KeyCode::Tab, KeyModifiers::NONE));
    let term = render(&mut app, 100, 30);
    assert!(last_status_line(&term).contains("Field 3/3 · SQLITE FILE"));
    app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE));

    // Record overlay reports the selected field kind.
    app.overlay = Some(Overlay::Record(pgrs::forms::RecordModal::new(
        "Row 1".into(),
        vec!["id".into(), "note".into()],
        vec![Cell::number("1"), Cell::null()],
    )));
    let term = render(&mut app, 100, 30);
    assert!(last_status_line(&term).contains("Field 1/2 · number"));
    app.handle_key(key(KeyCode::Down, KeyModifiers::NONE));
    let term = render(&mut app, 100, 30);
    assert!(last_status_line(&term).contains("Field 2/2 · NULL"));
    app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE));

    // Help overlay reports scroll progress.
    app.open_help();
    let _ = render(&mut app, 100, 24);
    app.handle_key(key(KeyCode::PageDown, KeyModifiers::NONE));
    let term = render(&mut app, 100, 24);
    let status = last_status_line(&term);
    assert!(status.contains("% scrolled"), "{status}");
    assert!(!status.contains("0% scrolled"), "{status}");
    app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE));

    // Query errors only suggest the AI Fix action while AI is enabled.
    app.outcome = Some(QueryOutcome {
        results: Vec::new(),
        error: Some(pgrs::db::QueryError {
            message: "syntax error at or near \"FROM\"".into(),
            statement_index: Some(0),
            statement: Some("SELECT FROM;".into()),
        }),
        elapsed_ms: 1,
    });
    app.focus = Focus::Results;
    let term = render(&mut app, 100, 30);
    let text = screen_text(&term);
    assert!(
        text.contains("Edit the SQL in the editor above and press F5"),
        "{text}"
    );
    assert!(!text.contains("choose Fix"), "{text}");
    let status = last_status_line(&term);
    assert!(status.contains("· error"), "{status}");
    app.data.settings.ai.enabled = true;
    let term = render(&mut app, 100, 30);
    let text = screen_text(&term);
    assert!(text.contains("Press F2 and choose Fix"), "{text}");
    app.data.settings.ai.enabled = false;
}

// ---------------------------------------------------------------------------
// Mouse focus transitions, editor multi-click, free wheel scrolling and draft
// cancellation across regions
// ---------------------------------------------------------------------------

fn mouse_event(kind: MouseEventKind, x: u16, y: u16) -> MouseEvent {
    MouseEvent {
        kind,
        column: x,
        row: y,
        modifiers: KeyModifiers::NONE,
    }
}

fn scroll_at(app: &mut App, x: u16, y: u16, down: bool) {
    app.handle_mouse(mouse_event(
        if down {
            MouseEventKind::ScrollDown
        } else {
            MouseEventKind::ScrollUp
        },
        x,
        y,
    ));
}

#[tokio::test]
async fn mouse_background_clicks_focus_regions_and_sidebar_tabs() {
    let dir = tempfile::tempdir().unwrap();
    let (mut app, mut rx, _conn) = test_app(dir.path()).await;

    // Gutter click places the cursor at the start of that line and focuses the editor.
    app.editor
        .replace_all("SELECT 1;\nSELECT 2;\nSELECT 3;\nSELECT 4;");
    app.focus = Focus::Sidebar;
    let _ = render(&mut app, 100, 30);
    let gutter = app.layout.editor_gutter.expect("editor gutter rect");
    click_at(&mut app, gutter.x + 1, gutter.y + 2, MouseButton::Left);
    assert_eq!(app.focus, Focus::Editor);
    assert_eq!((app.editor.row, app.editor.col), (2, 0));

    // Clicking the editor panel border/title focuses the editor but keeps the cursor.
    let panel = app.layout.editor_panel.expect("editor panel rect");
    app.focus = Focus::Sidebar;
    let _ = render(&mut app, 100, 30);
    click_at(&mut app, panel.x + 3, panel.y, MouseButton::Left);
    assert_eq!(app.focus, Focus::Editor);
    assert_eq!((app.editor.row, app.editor.col), (2, 0));

    // Clicking empty space in the results panel focuses the result grid.
    app.outcome = Some(QueryOutcome {
        results: vec![pgrs::db::QueryResult {
            columns: vec!["id".into()],
            rows: vec![vec![Cell::number("1")]],
            rows_affected: None,
            truncated: false,
            statement_preview: "SELECT 1".into(),
        }],
        error: None,
        elapsed_ms: 1,
    });
    app.result_cursors = vec![GridCursor::default()];
    app.focus = Focus::Editor;
    let _ = render(&mut app, 100, 30);
    let results = app.layout.results.expect("results rect");
    click_at(
        &mut app,
        results.x + results.width / 2,
        results.bottom() - 2,
        MouseButton::Left,
    );
    assert_eq!(app.focus, Focus::Results);

    // Data workspace: blank grid area focuses DataGrid; Objects tab focuses
    // the sidebar so arrow keys navigate immediately.
    let users = app
        .schema
        .as_ref()
        .unwrap()
        .tables
        .iter()
        .find(|t| t.name == "users")
        .cloned()
        .unwrap();
    app.open_table(users);
    wait_table_event(&mut app, &mut rx).await;
    app.focus = Focus::Editor;
    let _ = render(&mut app, 100, 30);
    let grid = app.layout.data_grid.expect("data grid rect");
    click_at(&mut app, grid.x + 5, grid.bottom() - 1, MouseButton::Left);
    assert_eq!(app.focus, Focus::DataGrid);

    let _ = render(&mut app, 100, 30);
    click_hit(&mut app, |h| {
        matches!(h, Hit::SidebarTab(pgrs::app::SidebarTab::Objects))
    });
    assert_eq!(app.focus, Focus::Sidebar);
    assert_eq!(app.sidebar_section, pgrs::app::SidebarSection::Lower);
    let before = app.sidebar_obj_sel;
    app.handle_key(key(KeyCode::Down, KeyModifiers::NONE));
    assert!(
        app.sidebar_obj_sel > before,
        "sidebar selection follows keys right after the click"
    );

    // Sidebar header/blank area focuses the Connections section.
    let _ = render(&mut app, 100, 30);
    let sidebar = app.layout.sidebar;
    click_at(&mut app, sidebar.x + 2, sidebar.y, MouseButton::Left);
    assert_eq!(app.focus, Focus::Sidebar);
    assert_eq!(app.sidebar_section, pgrs::app::SidebarSection::Connections);

    // Clicking a connection row keeps the sidebar focused so 'e' opens its form.
    let _ = render(&mut app, 100, 30);
    click_hit(&mut app, |h| matches!(h, Hit::Connection(_)));
    assert_eq!(app.focus, Focus::Sidebar);
    assert_eq!(app.sidebar_section, pgrs::app::SidebarSection::Connections);
    app.handle_key(key(KeyCode::Char('e'), KeyModifiers::NONE));
    assert!(matches!(app.overlay, Some(Overlay::ConnectionForm(_))));
    app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE));

    // Backups: blank details area focuses the workspace; the wheel scrolls
    // the job list (the jobs_list rect is actually populated now).
    let mut job2 = app.data.backup_jobs[0].clone();
    job2.id = "job-2".into();
    job2.name = "Second job".into();
    app.data.backup_jobs.push(job2);
    app.switch_nav(NavTab::Backups);
    app.focus = Focus::Editor;
    let _ = render(&mut app, 100, 30);
    let panel = app.layout.jobs_panel.expect("backups panel rect");
    click_at(&mut app, panel.x + 5, panel.bottom() - 3, MouseButton::Left);
    assert_eq!(app.focus, Focus::Backups);
    let jobs = app.layout.jobs_list.expect("jobs list rect");
    assert_eq!(app.jobs_sel, 0);
    scroll_at(&mut app, jobs.x + 3, jobs.y + 1, true);
    assert_eq!(app.jobs_sel, 1);
    let _ = render(&mut app, 100, 30);
    scroll_at(&mut app, jobs.x + 3, jobs.y, false);
    assert_eq!(app.jobs_sel, 0);
}

#[tokio::test]
async fn mouse_editor_double_triple_click_drag_and_shift_click() {
    let dir = tempfile::tempdir().unwrap();
    let (mut app, _rx, _conn) = test_app(dir.path()).await;
    app.editor.replace_all("SELECT name FROM users;");
    app.focus = Focus::Editor;
    let _ = render(&mut app, 100, 30);
    let rect = app.layout.editor_text.expect("editor text rect");
    let word_x = rect.x + 8; // inside "name"
    let y = rect.y;

    // Single click places a caret; double-click selects the word; triple-click selects the line.
    click_at(&mut app, word_x, y, MouseButton::Left);
    assert!(app.editor.selection_text().is_none());
    click_at(&mut app, word_x, y, MouseButton::Left);
    assert_eq!(app.editor.selection_text().as_deref(), Some("name"));
    click_at(&mut app, word_x, y, MouseButton::Left);
    assert_eq!(
        app.editor.selection_text().as_deref(),
        Some("SELECT name FROM users;")
    );
    // Typing replaces the triple-clicked line; the key press also ends the click streak.
    type_text(&mut app, "x");
    assert_eq!(app.editor.text(), "x");

    // Drag selection from the start of "name" to its end.
    app.editor.replace_all("SELECT name FROM users;");
    let _ = render(&mut app, 100, 30);
    let rect = app.layout.editor_text.unwrap();
    app.handle_mouse(mouse_event(
        MouseEventKind::Down(MouseButton::Left),
        rect.x + 7,
        rect.y,
    ));
    app.handle_mouse(mouse_event(
        MouseEventKind::Drag(MouseButton::Left),
        rect.x + 11,
        rect.y,
    ));
    assert_eq!(app.editor.selection_text().as_deref(), Some("name"));
    app.handle_mouse(mouse_event(
        MouseEventKind::Up(MouseButton::Left),
        rect.x + 11,
        rect.y,
    ));

    // Shift+click extends from the caret back to the clicked position.
    app.handle_key(key(KeyCode::Right, KeyModifiers::NONE));
    app.handle_key(key(KeyCode::Left, KeyModifiers::NONE));
    app.handle_mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: rect.x + 7,
        row: rect.y,
        modifiers: KeyModifiers::SHIFT,
    });
    app.handle_mouse(mouse_event(
        MouseEventKind::Up(MouseButton::Left),
        rect.x + 7,
        rect.y,
    ));
    assert_eq!(app.editor.selection_text().as_deref(), Some("name"));

    // Double-click on a whitespace/punctuation position still keeps a valid caret selection.
    click_at(&mut app, rect.x, rect.y, MouseButton::Left);
    assert_eq!(app.focus, Focus::Editor);
}

#[tokio::test]
async fn mouse_edit_draft_cancels_on_any_outside_click_and_bar_left_focuses() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("app.db");
    let (mut app, mut rx, _conn) = test_app(dir.path()).await;
    let tab_idx = open_users(&mut app, &mut rx).await;
    let _ = render(&mut app, 100, 30);
    let name_col = app.data_tabs[tab_idx]
        .columns
        .iter()
        .position(|c| c == "name")
        .unwrap();

    // Double-click a cell to start an inline edit.
    let cell = find_rect(
        &app,
        |h| matches!(h, Hit::DataCell { row: 0, col } if *col == name_col),
    )
    .unwrap();
    click_at(&mut app, cell.x + 2, cell.y, MouseButton::Left);
    click_at(&mut app, cell.x + 2, cell.y, MouseButton::Left);
    assert_eq!(app.focus, Focus::DataEdit);
    assert!(app.cell_edit.is_some());

    // The label / gap on the left side of the edit bar keeps focus on the draft.
    let _ = render(&mut app, 100, 30);
    let focus_zone = find_rect(&app, |h| matches!(h, Hit::CellEditFocus)).unwrap();
    click_at(&mut app, focus_zone.x + 1, focus_zone.y, MouseButton::Left);
    assert_eq!(app.focus, Focus::DataEdit);
    assert!(app.cell_edit.is_some());
    app.handle_key(key(KeyCode::Char('!'), KeyModifiers::NONE));
    assert_eq!(app.cell_edit.as_ref().unwrap().input.value, "Ada Lovelace!");

    // Clicking the blank grid area below the rows cancels the draft without writing.
    let grid = app.layout.data_grid.unwrap();
    click_at(&mut app, grid.x + 5, grid.bottom() - 1, MouseButton::Left);
    assert_eq!(app.focus, Focus::DataGrid);
    assert!(app.cell_edit.is_none());
    assert_eq!(app.pending_cell_updates, 0);
    assert_eq!(
        db_text(&db_path, "SELECT name FROM users WHERE id = 1").as_deref(),
        Some("Ada Lovelace")
    );

    // Starting another edit and clicking the sidebar header cancels it and
    // focuses the sidebar in a single click.
    {
        let tab = &mut app.data_tabs[tab_idx];
        tab.cursor.row = 0;
        tab.cursor.col = name_col;
    }
    app.focus = Focus::DataGrid;
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(app.focus, Focus::DataEdit);
    let _ = render(&mut app, 100, 30);
    let sidebar = app.layout.sidebar;
    click_at(&mut app, sidebar.x + 2, sidebar.y, MouseButton::Left);
    assert!(app.cell_edit.is_none());
    assert_eq!(app.focus, Focus::Sidebar);
    assert_eq!(app.sidebar_section, pgrs::app::SidebarSection::Connections);
    assert_eq!(app.pending_cell_updates, 0);
    assert_eq!(
        db_text(&db_path, "SELECT name FROM users WHERE id = 1").as_deref(),
        Some("Ada Lovelace")
    );
}

#[tokio::test]
async fn mouse_wheel_scrolls_editor_freely_and_keys_snap_back_to_cursor() {
    let dir = tempfile::tempdir().unwrap();
    let (mut app, _rx, _conn) = test_app(dir.path()).await;
    let sql = (1..=40)
        .map(|i| format!("SELECT {i};"))
        .collect::<Vec<_>>()
        .join("\n");
    app.editor.replace_all(&sql);
    app.focus = Focus::Editor;
    let _ = render(&mut app, 100, 30);
    let rect = app.layout.editor_text.expect("editor text rect");
    let (x, y) = (rect.x + 2, rect.y + 1);
    assert_eq!(app.editor.scroll_row, 0);

    scroll_at(&mut app, x, y, true);
    let _ = render(&mut app, 100, 30);
    let scrolled = app.editor.scroll_row;
    assert!(scrolled > 0, "wheel over the editor should scroll its view");
    assert_eq!(app.editor.row, 0, "wheel must not move the cursor");
    let _ = render(&mut app, 100, 30);
    assert_eq!(
        app.editor.scroll_row, scrolled,
        "free scroll survives redraws"
    );

    // Any key snaps the viewport back so the cursor is visible again.
    app.handle_key(key(KeyCode::Down, KeyModifiers::NONE));
    let _ = render(&mut app, 100, 30);
    assert_eq!(app.editor.row, 1);
    assert!(
        app.editor.scroll_row <= 1,
        "cursor snaps into view: {}",
        app.editor.scroll_row
    );

    // Wheel scrolling up clamps at the top without moving the cursor.
    scroll_at(&mut app, x, y, false);
    assert_eq!(app.editor.scroll_row, 0);
    assert_eq!(app.editor.row, 1);
}

#[tokio::test]
async fn right_click_sidebar_rows_focus_them_for_keyboard_follow_up() {
    let dir = tempfile::tempdir().unwrap();
    let (mut app, _rx, _conn) = test_app(dir.path()).await;
    let _ = render(&mut app, 100, 30);
    click_hit(&mut app, |h| {
        matches!(h, Hit::SidebarTab(pgrs::app::SidebarTab::Saved))
    });
    assert_eq!(app.focus, Focus::Sidebar);
    let _ = render(&mut app, 100, 30);
    let snip = find_rect(&app, |h| matches!(h, Hit::Snippet(_))).unwrap();
    click_at(&mut app, snip.x + 4, snip.y, MouseButton::Right);
    assert!(matches!(app.overlay, Some(Overlay::Context(_))));
    assert_eq!(app.focus, Focus::Sidebar);
    assert_eq!(app.sidebar_section, pgrs::app::SidebarSection::Lower);
    assert_eq!(app.sidebar_tab, pgrs::app::SidebarTab::Saved);
    // Closing the menu leaves the sidebar focused; Enter loads the snippet immediately.
    app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE));
    assert!(app.overlay.is_none());
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(app.focus, Focus::Editor);
    assert_eq!(
        app.editor.text(),
        "SELECT id, name FROM users WHERE active = 1;"
    );
}

#[tokio::test]
async fn ai_overlay_drawer_shields_underlying_clicks_and_border_focuses_prompt() {
    let dir = tempfile::tempdir().unwrap();
    let (mut app, _rx, _conn) = test_app(dir.path()).await;
    app.data.settings.ai.enabled = true;
    app.ai.tools = app.detect_ai_tools();
    app.ai.open = true;
    let rows: Vec<Vec<Cell>> = (0..12)
        .map(|r| {
            vec![
                Cell::number(r.to_string()),
                Cell::text(format!("row-{r}-name")),
                Cell::text(format!("row-{r}@example.com")),
                Cell::text("more text here"),
                Cell::text("and more"),
                Cell::text("tail"),
            ]
        })
        .collect();
    app.outcome = Some(QueryOutcome {
        results: vec![pgrs::db::QueryResult {
            columns: vec![
                "id".into(),
                "name".into(),
                "email".into(),
                "note".into(),
                "extra".into(),
                "tail".into(),
            ],
            rows,
            rows_affected: None,
            truncated: false,
            statement_preview: "SELECT * FROM people".into(),
        }],
        error: None,
        elapsed_ms: 2,
    });
    app.result_cursors = vec![GridCursor::default()];
    app.focus = Focus::Results;
    let _ = render(&mut app, 100, 30);
    let ai = app.layout.ai.expect("drawer is an overlay at 100 columns");
    // Find a result cell that is covered by the drawer and would move the
    // cursor if it were clickable through the drawer.
    let covered = app
        .hits
        .iter()
        .find(|z| {
            matches!(z.hit, Hit::ResultCell { row, .. } if row >= 4)
                && z.rect.x >= ai.x
                && z.rect.x < ai.right()
        })
        .expect("a result cell lies under the AI drawer");
    let (cx, cy) = (covered.rect.x, covered.rect.y);
    click_at(&mut app, cx, cy, MouseButton::Left);
    assert_eq!(app.focus, Focus::AiPrompt);
    assert_eq!(
        app.result_cursors[0].row, 0,
        "underlying cell must not be selected"
    );

    // The drawer border is part of the drawer and focuses the prompt too.
    app.focus = Focus::Results;
    let _ = render(&mut app, 100, 30);
    let ai = app.layout.ai.unwrap();
    click_at(&mut app, ai.x, ai.y + 3, MouseButton::Left);
    assert_eq!(app.focus, Focus::AiPrompt);
    assert_eq!(app.result_cursors[0].row, 0);
}
