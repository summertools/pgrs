//! Headless UI/integration tests driving the real `App` and `ui::draw` with a
//! ratatui TestBackend. They exercise layout, hit-testing, mouse input, forms,
//! the lock screen, overlays, data browsing and clipboard-free state logic.

use std::collections::VecDeque;
use std::path::Path;
use std::time::Duration;

use chrono::Local;
use pgrs::ai::AiAction;
use pgrs::app::{
    App, AppEvent, ConnStatus, Focus, GridCursor, Hit, LockedUi, NavTab, Overlay,
};
use pgrs::backup::{self, BackupRequest};
use pgrs::db::{self, Cell, PAGE_SIZE, QueryOutcome, Schema, Session, TableInfo};
use pgrs::forms::{
    BackupForm, ConfirmAction, ConfirmDialog, ContextMenu, ContextItem, HelpState, HistoryModal,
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
    app.hits
        .iter()
        .rev()
        .find(|z| pred(&z.hit))
        .map(|z| z.rect)
}

#[track_caller]
fn click_hit(app: &mut App, pred: impl Fn(&Hit) -> bool) {
    let loc = std::panic::Location::caller();
    let r = find_rect(app, &pred)
        .unwrap_or_else(|| panic!("expected a visible hit target at {loc}"));
    click_at(app, r.x + r.width / 2, r.y + r.height / 2, MouseButton::Left);
}

fn make_conn(db_path: &Path) -> ConnectionConfig {
    let mut c = ConnectionConfig::new_sqlite("Demo SQLite", db_path.to_string_lossy());
    c.id = "conn-demo".into();
    c
}

fn create_demo_db(path: &Path) {
    let conn = rusqlite::Connection::open(path).unwrap();
    conn.execute_batch(
        "CREATE TABLE users (id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT NOT NULL, email TEXT, active INTEGER, balance REAL, bio TEXT);
         CREATE TABLE orders (id INTEGER PRIMARY KEY, user_id INTEGER, status TEXT, total REAL);
         INSERT INTO users (name, email, active, balance, bio) VALUES
            ('Ada Lovelace', 'ada@example.com', 1, 100.5, 'pioneer'),
            ('Grace Hopper', 'grace@example.com', 1, 250.0, NULL),
            ('张三', 'zhang@example.com', 0, NULL, '中文简介');
         INSERT INTO orders (user_id, status, total) VALUES (1,'paid',10.0),(1,'pending',5.5),(2,'paid',7.25);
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
    let vsession = vault::create_vault_with_params(&vault_path, "password123", &data, fast_params())
        .unwrap();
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
                vec![Cell::number("1"), Cell::text("Ada"), Cell::text("line1\nline2")],
                vec![Cell::number("2"), Cell::text("张三"), Cell::null()],
            ],
            rows_affected: None,
            truncated:false,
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
    assert!(screen_text(&term).contains("EVERY (MIN)"), "{}", screen_text(&term));
    let _ = render(&mut app, 80, 24);
    app.handle_key(key(KeyCode::Right, KeyModifiers::NONE)); // Daily
    let term = render(&mut app, 80, 24);
    let text = screen_text(&term);
    assert!(text.contains("HOUR (0-23)"), "{text}");
    assert!(text.contains("MINUTE (0-59)"), "{text}");
    app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE));

    // AI drawer (closed and open, wide and narrow).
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
    click_hit(&mut app, |h| matches!(h, Hit::Table(k) if k.ends_with(".users")));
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
    click_hit(&mut app, |h| matches!(h, Hit::DataSort(i) if *i == name_col));
    wait_table_event(&mut app, &mut rx).await;
    let _ = render(&mut app, 100, 30);
    assert_eq!(app.data_tabs[0].sort, Some(("name".into(), false)));
    // Names sorted ascending: Ada, Grace, 张三 (UTF-8 byte order).
    assert_eq!(app.data_tabs[0].rows[0][name_col], Cell::text("Ada Lovelace"));
    // Same header again: descending.
    click_hit(&mut app, |h| matches!(h, Hit::DataSort(i) if *i == name_col));
    wait_table_event(&mut app, &mut rx).await;
    let _ = render(&mut app, 100, 30);
    assert_eq!(app.data_tabs[0].sort, Some(("name".into(), true)));
    assert_eq!(app.data_tabs[0].rows[0][name_col], Cell::text("张三"));
    // Third click clears sorting.
    click_hit(&mut app, |h| matches!(h, Hit::DataSort(i) if *i == name_col));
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
    // Double-click opens the record modal.
    click_at(&mut app, cx, cy, MouseButton::Left);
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
    click_hit(&mut app, |h| matches!(h, Hit::Table(k) if k.ends_with(".orders")));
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
    click_hit(&mut app, |h| matches!(h, Hit::DataTab(id) if *id == users_id));
    let _ = render(&mut app, 100, 30);
    assert_eq!(app.active_data_tab, 0);
    click_hit(&mut app, |h| matches!(h, Hit::DataTabClose(id) if *id == users_id));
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
    app.editor.insert_str("SELECT id, name FROM users ORDER BY id;");
    let outcome = session.execute("SELECT id, name FROM users ORDER BY id;").await;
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
    assert_eq!(app.data.history[0].sql, "SELECT id, name FROM users ORDER BY id;");
    // Persisted: opening the vault from disk shows the new history entry.
    let (_s, loaded) = vault::unlock_vault(&app.vault_path, "password123").unwrap();
    assert_eq!(loaded.history[0].sql, "SELECT id, name FROM users ORDER BY id;");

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
    assert_eq!(app.data.history[0].sql, "SELECT id, name FROM users ORDER BY id;");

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
    assert!(app.toast.as_ref().unwrap().text.contains("not found"), "{:?}", app.toast.as_ref().map(|t| &t.text));

    // Ask with an empty prompt warns without spawning.
    app.ai.tools = vec![pgrs::ai::ToolInfo {
        kind: pgrs::ai::ToolKind::Opencode,
        path: Some("/bin/true".into()),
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
        assert_eq!(job.last_status, Some(vault::RunStatus::Success), "{:?}", job.last_message);
        assert!(job.last_file.as_ref().unwrap().ends_with(".sqlite"));
        (job.last_file.clone().unwrap(), job.next_run_at)
    };
    assert_eq!(next_after_manual, None, "manual job should have no next run");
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
