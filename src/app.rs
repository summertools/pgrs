//! Application state and event handling. Drawing lives in `crate::ui`.

use std::collections::{HashSet, VecDeque};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use chrono::Local;
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::Rect;
use tokio::sync::{mpsc, oneshot};

use crate::ai::{self, AiAction, AiResult, AiUpdate, PromptContext, ToolInfo, ToolKind};
use crate::backup::{self, BackupOutcome, BackupRequest};
use crate::db::{self, Cell, QueryOutcome, Schema, Session, TableInfo};
use crate::editor::{Input, TextEditor};
use crate::forms::{
    BackupField, BackupForm, Command, ConfirmAction, ConfirmDialog, ConnField, ConnectionForm,
    ContextItem, ContextMenu, HelpState, HistoryModal, MessageDialog, PaletteItem, PaletteState,
    RecordModal, ScheduleKind, SettingsField, SettingsForm, SnippetForm,
};
use crate::text::format_duration_ms;
use crate::vault::{
    self, BackupFormat, BackupJob, ConnectionConfig, DbKind, HistoryEntry, RunStatus, SslMode,
    VaultData, VaultSession,
};

// ---------------------------------------------------------------------------
// Small view/state types
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NavTab {
    Query,
    Data,
    Backups,
}

/// Maximum size of an inline-edited cell value (bytes).
pub const MAX_CELL_EDIT_BYTES: usize = 100_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Focus {
    Sidebar,
    Editor,
    Results,
    DataGrid,
    DataFilter,
    /// Inline cell editor is active in the Data browser (`cell_edit` holds state).
    DataEdit,
    Backups,
    AiPrompt,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SidebarTab {
    Objects,
    Saved,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SidebarSection {
    Connections,
    Lower,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ConnStatus {
    Disconnected,
    Connecting,
    Ready,
    Failed(String),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GridCursor {
    pub row: usize,
    pub col: usize,
    pub top_row: usize,
    pub col_offset: usize,
}

pub struct DataTab {
    pub id: u64,
    pub table: TableInfo,
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Cell>>,
    pub total_rows: Option<u64>,
    pub page: u64,
    pub page_size: u32,
    pub filter_input: Input,
    pub filter_applied: String,
    /// (column name, descending)
    pub sort: Option<(String, bool)>,
    pub cursor: GridCursor,
    pub loading: bool,
    pub error: Option<String>,
    pub loaded_once: bool,
    pub token: u64,
    /// Visible data rows, updated while drawing; used for PgUp/PgDn.
    pub viewport_rows: usize,
}

impl DataTab {
    pub fn total_pages(&self) -> u64 {
        match self.total_rows {
            Some(total) if total > 0 => total.div_ceil(self.page_size as u64),
            _ => 1,
        }
    }
}

pub struct AiState {
    pub open: bool,
    pub tools: Vec<ToolInfo>,
    pub selected: usize,
    pub prompt: Input,
    pub output: String,
    pub scroll: usize,
    pub auto_scroll: bool,
    pub max_scroll: usize,
    pub output_width: u16,
    pub running: bool,
    pub run_id: u64,
    pub cancel: Option<oneshot::Sender<()>>,
    pub extracted_sql: Option<String>,
    pub last_action: Option<AiAction>,
    pub return_focus: Focus,
    pub context_note: String,
}

impl AiState {
    fn new(preferred: Option<&str>) -> Self {
        let tools = ai::detect_tools();
        let selected = pick_tool_index(&tools, None, preferred);
        Self {
            open: false,
            tools,
            selected,
            prompt: Input::new(false),
            output: String::new(),
            scroll: 0,
            auto_scroll: true,
            max_scroll: 0,
            output_width: 0,
            running: false,
            run_id: 0,
            cancel: None,
            extracted_sql: None,
            last_action: None,
            return_focus: Focus::Editor,
            context_note: String::new(),
        }
    }

    pub fn selected_tool(&self) -> Option<&ToolInfo> {
        self.tools.get(self.selected)
    }

    pub fn selected_kind(&self) -> Option<ToolKind> {
        self.selected_tool().map(|t| t.kind)
    }
}

fn pick_tool_index(
    tools: &[ToolInfo],
    current: Option<ToolKind>,
    preferred: Option<&str>,
) -> usize {
    let candidates = [current, preferred.and_then(ToolKind::from_key)];
    for kind in candidates.into_iter().flatten() {
        if let Some(pos) = tools.iter().position(|t| t.kind == kind && t.available()) {
            return pos;
        }
    }
    tools.iter().position(|t| t.available()).unwrap_or(0)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToastKind {
    Info,
    Success,
    Warn,
    Error,
}

pub struct Toast {
    pub kind: ToastKind,
    pub text: String,
    pub until: Instant,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Hit {
    Nav(NavTab),
    HeaderConnection,
    HeaderVault,
    HeaderAi,
    Connection(String),
    NewConnection,
    SidebarTab(SidebarTab),
    Table(String),
    Snippet(String),
    RunQuery,
    SaveSnippet,
    ToggleAi,
    ClearEditor,
    RefreshSchema,
    ResultTab(usize),
    ResultCell { tab: usize, row: usize, col: usize },
    DataTab(u64),
    DataTabClose(u64),
    DataPrevPage,
    DataNextPage,
    DataRefresh,
    DataFilterField,
    DataClearFilter,
    DataSort(usize),
    DataCell { row: usize, col: usize },
    JobRow(usize),
    JobNew,
    JobRun,
    JobEdit,
    JobToggle,
    JobDelete,
    AiBlank,
    AiTool(ToolKind),
    AiQuick(AiAction),
    AiUseSql,
    AiCancel,
    AiClear,
    AiSend,
    AiPromptField,
    FormField(usize),
    FormConnKind(DbKind),
    FormConnSsl(SslMode),
    FormTest,
    FormSave,
    FormCancel,
    FormScheduleKind(ScheduleKind),
    FormFormat(BackupFormat),
    FormEnabled(bool),
    FormConnPrev,
    FormConnNext,
    SettingsToggle(usize),
    SettingsTool(ToolKind),
    SettingsPage(usize),
    CellEditSave,
    CellEditCancel,
    CellEditNull,
    CellEditFocus,
    PaletteItem(usize),
    ContextItem(usize),
    ConfirmYes,
    ConfirmNo,
    MessageOk,
    LockField(usize),
    LockSubmit,
    RecordField(usize),
    HistoryItem(usize),
}

#[derive(Clone, Debug)]
pub struct HitZone {
    pub rect: Rect,
    pub hit: Hit,
}

#[derive(Clone, Debug, Default)]
pub struct LayoutInfo {
    pub header: Rect,
    pub sidebar: Rect,
    pub main: Rect,
    pub status: Rect,
    pub sidebar_conn: Option<Rect>,
    pub sidebar_lower: Option<Rect>,
    pub query_toolbar: Option<Rect>,
    pub editor_panel: Option<Rect>,
    pub editor_gutter: Option<Rect>,
    pub editor_text: Option<Rect>,
    pub results: Option<Rect>,
    pub data_panel: Option<Rect>,
    pub data_grid: Option<Rect>,
    pub jobs_list: Option<Rect>,
    pub jobs_panel: Option<Rect>,
    pub ai: Option<Rect>,
    pub ai_output: Option<Rect>,
    pub modal: Option<Rect>,
}

pub enum Overlay {
    ConnectionForm(ConnectionForm),
    SnippetForm(SnippetForm),
    BackupForm(BackupForm),
    Settings(SettingsForm),
    Confirm(ConfirmDialog),
    Message(MessageDialog),
    Palette(PaletteState),
    Help(HelpState),
    Record(RecordModal),
    History(HistoryModal),
    Context(ContextMenu),
}

/// State for editing one cell inline in the Data browser. Nothing is written
/// to the database until the user presses Enter or clicks Save.
pub struct CellEditState {
    pub tab_id: u64,
    pub row: usize,
    pub col: usize,
    pub input: Input,
    /// When true the new value is SQL NULL (the typed draft is kept so toggling
    /// back restores it).
    pub set_null: bool,
    /// Cell contents when editing started; used for change detection and to
    /// refuse committing if the grid was reloaded underneath us.
    pub original: Cell,
}

impl Clone for CellEditState {
    fn clone(&self) -> Self {
        Self {
            tab_id: self.tab_id,
            row: self.row,
            col: self.col,
            input: self.input.clone(),
            set_null: self.set_null,
            original: self.original.clone(),
        }
    }
}

pub enum LockedUi {
    Setup {
        pw: Input,
        confirm: Input,
        active: usize,
        error: Option<String>,
    },
    Unlock {
        pw: Input,
        error: Option<String>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DragKind {
    None,
    Editor,
}

pub struct BackupLogEntry {
    pub ts: i64,
    pub job_id: String,
    pub job_name: String,
    pub ok: bool,
    pub message: String,
    pub duration_ms: u64,
}

pub enum AppEvent {
    Term(ratatui::crossterm::event::Event),
    Connected {
        token: u64,
        result: Result<Session, String>,
    },
    SchemaLoaded {
        token: u64,
        result: Result<Schema, String>,
    },
    QueryDone {
        token: u64,
        outcome: QueryOutcome,
        sql: String,
        conn_name: String,
        conn_kind: DbKind,
    },
    TableDataDone {
        token: u64,
        tab_id: u64,
        result: Result<db::TableData, String>,
    },
    ConnectionTested {
        token: u64,
        result: Result<String, String>,
    },
    BackupDone {
        job_id: String,
        outcome: BackupOutcome,
    },
    CellUpdateDone {
        token: u64,
        tab_id: u64,
        column: String,
        row_index: usize,
        col_index: usize,
        original: Cell,
        new_text: String,
        set_null: bool,
        result: Result<(), String>,
    },
    AiChunk {
        run_id: u64,
        text: String,
    },
    AiDone {
        run_id: u64,
        result: AiResult,
    },
    Tick,
}

const TOAST_MS: u64 = 4_500;
const CLIPBOARD_LIMIT: usize = 60_000;
const AI_OUTPUT_LIMIT: usize = 200_000;

// ---------------------------------------------------------------------------
// App
// ---------------------------------------------------------------------------

pub struct App {
    pub tx: mpsc::UnboundedSender<AppEvent>,
    pub vault_path: PathBuf,
    pub vault: Option<VaultSession>,
    pub data: VaultData,
    pub locked: Option<LockedUi>,
    /// Kept while the "create new SQLite database" confirmation is open so
    /// cancelling restores the filled form untouched.
    pub pending_connection_form: Option<ConnectionForm>,

    pub now: i64,
    pub nav: NavTab,
    pub focus: Focus,
    pub overlay: Option<Overlay>,
    pub toast: Option<Toast>,

    // session/connection
    pub active_conn: Option<String>,
    pub conn_status: ConnStatus,
    pub session: Option<Session>,
    pub schema: Option<Schema>,
    pub schema_loading: bool,
    pub schema_token: u64,
    pub generation: u64,
    pub token_seq: u64,
    pub next_tab_id: u64,

    // sidebar
    pub sidebar_tab: SidebarTab,
    pub sidebar_section: SidebarSection,
    pub sidebar_conn_sel: usize,
    pub sidebar_conn_scroll: usize,
    pub sidebar_obj_sel: usize,
    pub sidebar_obj_scroll: usize,
    pub sidebar_saved_sel: usize,
    pub sidebar_saved_scroll: usize,

    // query workspace
    pub editor: TextEditor,
    pub query_running: bool,
    pub query_token: u64,
    pub outcome: Option<QueryOutcome>,
    pub active_result: usize,
    pub result_cursors: Vec<GridCursor>,
    pub results_page_rows: usize,
    pub last_query_error: Option<String>,

    // data workspace
    pub data_tabs: Vec<DataTab>,
    pub active_data_tab: usize,
    /// Active inline cell edit in the Data browser, if any.
    pub cell_edit: Option<CellEditState>,
    /// Number of cell UPDATEs currently being saved in the background.
    pub pending_cell_updates: usize,

    // backups
    pub jobs_sel: usize,
    pub jobs_scroll: usize,
    pub running_jobs: HashSet<String>,
    pub backup_logs: VecDeque<BackupLogEntry>,

    // AI
    pub ai: AiState,

    // rendering / input
    pub hits: Vec<HitZone>,
    pub layout: LayoutInfo,
    pub pending_clipboard: Option<String>,
    pub quit: bool,
    pub tick_count: u64,
    pub no_mouse: bool,
    pub mouse_pos: Option<(u16, u16)>,
    pub last_click: Option<(Instant, Hit)>,
    /// Multi-click tracking for the SQL editor: (time, row, visual column, streak 1–3).
    pub last_editor_click: Option<(Instant, usize, usize, u8)>,
    pub dragging: DragKind,
}

impl App {
    pub fn new(vault_path: PathBuf, tx: mpsc::UnboundedSender<AppEvent>, no_mouse: bool) -> Self {
        let locked = if vault_path.exists() {
            LockedUi::Unlock {
                pw: Input::new(true),
                error: None,
            }
        } else {
            LockedUi::Setup {
                pw: Input::new(true),
                confirm: Input::new(true),
                active: 0,
                error: None,
            }
        };
        Self {
            tx,
            vault_path,
            vault: None,
            data: VaultData::default(),
            locked: Some(locked),
            pending_connection_form: None,
            now: now_ts(),
            nav: NavTab::Query,
            focus: Focus::Editor,
            overlay: None,
            toast: None,
            active_conn: None,
            conn_status: ConnStatus::Disconnected,
            session: None,
            schema: None,
            schema_loading: false,
            schema_token: 0,
            generation: 0,
            token_seq: 0,
            next_tab_id: 1,
            sidebar_tab: SidebarTab::Objects,
            sidebar_section: SidebarSection::Connections,
            sidebar_conn_sel: 0,
            sidebar_conn_scroll: 0,
            sidebar_obj_sel: 0,
            sidebar_obj_scroll: 0,
            sidebar_saved_sel: 0,
            sidebar_saved_scroll: 0,
            editor: TextEditor::new(),
            query_running: false,
            query_token: 0,
            outcome: None,
            active_result: 0,
            result_cursors: Vec::new(),
            results_page_rows: 10,
            last_query_error: None,
            data_tabs: Vec::new(),
            active_data_tab: 0,
            cell_edit: None,
            pending_cell_updates: 0,
            jobs_sel: 0,
            jobs_scroll: 0,
            running_jobs: HashSet::new(),
            backup_logs: VecDeque::new(),
            ai: AiState::new(None),
            hits: Vec::new(),
            layout: LayoutInfo::default(),
            pending_clipboard: None,
            quit: false,
            tick_count: 0,
            no_mouse,
            mouse_pos: None,
            last_click: None,
            last_editor_click: None,
            dragging: DragKind::None,
        }
    }

    fn next_token(&mut self) -> u64 {
        self.token_seq = self.token_seq.wrapping_add(1).max(1);
        self.token_seq
    }

    pub fn is_unlocked(&self) -> bool {
        self.locked.is_none() && self.vault.is_some()
    }

    // -----------------------------------------------------------------------
    // Toasts + persistence
    // -----------------------------------------------------------------------

    pub fn set_toast(&mut self, kind: ToastKind, text: impl Into<String>) {
        let ms = match kind {
            ToastKind::Error => 6500,
            ToastKind::Warn => 5000,
            _ => TOAST_MS,
        };
        self.toast = Some(Toast {
            kind,
            text: text.into(),
            until: Instant::now() + Duration::from_millis(ms),
        });
    }

    pub fn toast_info(&mut self, text: impl Into<String>) {
        self.set_toast(ToastKind::Info, text);
    }

    pub fn toast_success(&mut self, text: impl Into<String>) {
        self.set_toast(ToastKind::Success, text);
    }

    pub fn toast_warn(&mut self, text: impl Into<String>) {
        self.set_toast(ToastKind::Warn, text);
    }

    pub fn toast_error(&mut self, text: impl Into<String>) {
        self.set_toast(ToastKind::Error, text);
    }

    pub fn show_message(&mut self, title: impl Into<String>, message: impl Into<String>) {
        self.overlay = Some(Overlay::Message(MessageDialog::error(title, message)));
    }

    /// Encrypt and atomically save the vault. Returns false and shows a dialog on failure.
    pub fn persist(&mut self) -> bool {
        let Some(vault) = self.vault.as_ref() else {
            return false;
        };
        match vault::save_vault(&self.vault_path, vault, &self.data) {
            Ok(()) => true,
            Err(e) => {
                let msg = format!(
                    "{e}\n\nYour latest change may not be persisted. Check disk space and permissions for the vault file."
                );
                if self.overlay.is_none() {
                    self.overlay = Some(Overlay::Message(MessageDialog::error(
                        "Could not save vault",
                        msg,
                    )));
                } else {
                    // Never replace an open form with an error dialog.
                    self.toast_error(format!("Vault save failed: {}", first_line(&msg)));
                }
                false
            }
        }
    }

    // -----------------------------------------------------------------------
    // Vault lock / unlock
    // -----------------------------------------------------------------------

    fn submit_locked(&mut self) {
        let Some(locked) = self.locked.as_ref() else {
            return;
        };
        match locked {
            LockedUi::Setup { pw, confirm, .. } => {
                let password = pw.value.clone();
                let confirm_value = confirm.value.clone();
                let mut error: Option<String> = None;
                if let Some(problem) = vault::password_problem(&password) {
                    error = Some(problem);
                } else if password != confirm_value {
                    error = Some("The passwords do not match.".to_string());
                }
                if let Some(msg) = error {
                    if let Some(LockedUi::Setup { error, .. }) = self.locked.as_mut() {
                        *error = Some(msg);
                    }
                    return;
                }
                let data = VaultData::default();
                match vault::create_vault(&self.vault_path, &password, &data) {
                    Ok(session) => {
                        self.vault = Some(session);
                        self.data = data;
                        self.locked = None;
                        self.reset_runtime();
                        self.editor = TextEditor::new();
                        self.ai = AiState::new(None);
                        self.sync_sidebar_selections();
                        self.toast_success(
                            "Encrypted vault created. Add a connection to get started.",
                        );
                    }
                    Err(e) => {
                        if let Some(LockedUi::Setup { error, .. }) = self.locked.as_mut() {
                            *error = Some(match e {
                                vault::VaultError::AlreadyExists(p) => format!(
                                    "A vault already exists at {}. Restart pgrs to unlock it.",
                                    p.display()
                                ),
                                other => format!("Could not create vault: {other}"),
                            });
                        }
                    }
                }
            }
            LockedUi::Unlock { pw, .. } => {
                let password = pw.value.clone();
                if password.is_empty() {
                    if let Some(LockedUi::Unlock { error, .. }) = self.locked.as_mut() {
                        *error = Some("Enter your master password.".to_string());
                    }
                    return;
                }
                match vault::unlock_vault(&self.vault_path, &password) {
                    Ok((session, data)) => {
                        let last = data.settings.last_connection_id.clone();
                        let preferred_ai = data.settings.preferred_ai_tool.clone();
                        self.vault = Some(session);
                        self.data = data;
                        self.locked = None;
                        self.reset_runtime();
                        self.editor = TextEditor::new();
                        self.ai = AiState::new(preferred_ai.as_deref());
                        self.sync_sidebar_selections();
                        if let Some(id) = last {
                            if self.data.connection(&id).is_some() {
                                self.connect_to(&id, true);
                            }
                        } else {
                            self.toast_success("Vault unlocked");
                        }
                    }
                    Err(vault::VaultError::InvalidPasswordOrCorrupt) => {
                        if let Some(LockedUi::Unlock { pw, error }) = self.locked.as_mut() {
                            pw.clear();
                            *error = Some(
                                "Incorrect master password, or the vault was modified.".to_string(),
                            );
                        }
                    }
                    Err(e) => {
                        if let Some(LockedUi::Unlock { error, .. }) = self.locked.as_mut() {
                            *error = Some(format!("Could not open vault: {e}"));
                        }
                    }
                }
            }
        }
    }

    pub fn lock_vault(&mut self) {
        if !self.is_unlocked() {
            return;
        }
        if !self.running_jobs.is_empty() {
            self.toast_warn("Backups are running — wait for them to finish before locking.");
            return;
        }
        if self.pending_cell_updates > 0 {
            self.toast_warn("A cell update is still being saved — try locking again in a moment.");
            return;
        }
        self.persist();
        if let Some(cancel) = self.ai.cancel.take() {
            let _ = cancel.send(());
        }
        self.reset_runtime();
        self.active_conn = None;
        self.data = VaultData::default();
        self.vault = None; // drops and zeroizes the derived key
        self.editor = TextEditor::new();
        let preferred = None;
        self.ai = AiState::new(preferred);
        self.backup_logs.clear();
        self.running_jobs.clear();
        self.overlay = None;
        self.pending_connection_form = None;
        self.cell_edit = None;
        self.toast = None;
        self.pending_clipboard = None;
        self.last_click = None;
        self.last_editor_click = None;
        self.dragging = DragKind::None;
        self.nav = NavTab::Query;
        self.focus = Focus::Editor;
        self.sidebar_tab = SidebarTab::Objects;
        self.sidebar_section = SidebarSection::Connections;
        self.locked = Some(LockedUi::Unlock {
            pw: Input::new(true),
            error: None,
        });
    }

    // -----------------------------------------------------------------------
    // Session + schema
    // -----------------------------------------------------------------------

    fn reset_runtime(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.session = None;
        self.schema = None;
        self.schema_loading = false;
        self.schema_token = 0;
        self.conn_status = ConnStatus::Disconnected;
        self.data_tabs.clear();
        self.active_data_tab = 0;
        self.query_token = 0;
        self.query_running = false;
        self.outcome = None;
        self.result_cursors.clear();
        self.active_result = 0;
        self.last_query_error = None;
        self.sidebar_obj_sel = 0;
        self.sidebar_obj_scroll = 0;
        self.cell_edit = None;
        self.pending_connection_form = None;
        self.last_click = None;
        self.last_editor_click = None;
        self.dragging = DragKind::None;
    }

    fn sync_sidebar_selections(&mut self) {
        let conn_len = self.data.connections.len();
        if conn_len == 0 {
            self.sidebar_conn_sel = 0;
        } else {
            self.sidebar_conn_sel = self.sidebar_conn_sel.min(conn_len - 1);
        }
        if let Some(active) = self.active_conn.as_deref()
            && let Some(pos) = self.data.connections.iter().position(|c| c.id == active)
        {
            self.sidebar_conn_sel = pos;
        }
        let obj_len = self.schema.as_ref().map(|s| s.tables.len()).unwrap_or(0);
        self.sidebar_obj_sel = if obj_len == 0 {
            0
        } else {
            self.sidebar_obj_sel.min(obj_len - 1)
        };
        let saved_len = self.data.snippets.len();
        self.sidebar_saved_sel = if saved_len == 0 {
            0
        } else {
            self.sidebar_saved_sel.min(saved_len - 1)
        };
        let job_len = self.data.backup_jobs.len();
        self.jobs_sel = if job_len == 0 {
            0
        } else {
            self.jobs_sel.min(job_len - 1)
        };
    }

    pub fn connect_to(&mut self, id: &str, force: bool) {
        if !self.is_unlocked() {
            return;
        }
        let Some(cfg) = self.data.connection(id).cloned() else {
            self.toast_error("That connection no longer exists.");
            return;
        };
        if !force
            && self.active_conn.as_deref() == Some(id)
            && self.conn_status == ConnStatus::Ready
        {
            self.toast_info(format!("Already connected to {}", cfg.name));
            return;
        }
        self.reset_runtime();
        let token = self.generation; // reset_runtime bumped it
        self.active_conn = Some(id.to_string());
        self.conn_status = ConnStatus::Connecting;
        self.data.settings.last_connection_id = Some(id.to_string());
        if let Some(pos) = self.data.connections.iter().position(|c| c.id == id) {
            self.sidebar_conn_sel = pos;
        }
        if self.focus == Focus::Results
            || self.focus == Focus::DataGrid
            || self.focus == Focus::DataFilter
            || self.focus == Focus::DataEdit
        {
            self.focus = Focus::Editor;
        }
        if self.nav == NavTab::Data {
            self.nav = NavTab::Query;
        }
        self.persist();
        self.toast_info(format!("Connecting to {}…", cfg.name));
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let result = db::connect(&cfg).await;
            let _ = tx.send(AppEvent::Connected { token, result });
        });
    }

    pub fn disconnect(&mut self) {
        if self.active_conn.is_none() && self.session.is_none() {
            return;
        }
        self.reset_runtime();
        self.active_conn = None;
        self.data.settings.last_connection_id = None;
        if self.nav == NavTab::Data {
            self.nav = NavTab::Query;
        }
        if matches!(
            self.focus,
            Focus::Results | Focus::DataGrid | Focus::DataFilter | Focus::DataEdit
        ) {
            self.focus = Focus::Editor;
        }
        self.persist();
        self.toast_info("Disconnected");
    }

    fn start_schema_load(&mut self) {
        let Some(session) = self.session.clone() else {
            return;
        };
        self.schema_loading = true;
        let token = self.next_token();
        self.schema_token = token;
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let result = session.load_schema().await;
            let _ = tx.send(AppEvent::SchemaLoaded { token, result });
        });
    }

    pub fn refresh_schema(&mut self) {
        if self.session.is_none() {
            self.toast_warn("No database connected.");
            return;
        }
        self.start_schema_load();
        self.toast_info("Refreshing schema…");
    }

    fn handle_connected(&mut self, token: u64, result: Result<Session, String>) {
        if token != self.generation || self.locked.is_some() {
            return;
        }
        let name = self
            .active_conn
            .as_deref()
            .and_then(|id| self.data.connection(id))
            .map(|c| c.name.clone())
            .unwrap_or_else(|| "database".to_string());
        match result {
            Ok(session) => {
                let read_only = matches!(&session, Session::Sqlite(s) if s.read_only);
                self.session = Some(session);
                self.conn_status = ConnStatus::Ready;
                self.start_schema_load();
                if read_only {
                    self.toast_warn(format!(
                        "Connected to {name} (file is read-only — writes will be rejected)"
                    ));
                } else {
                    self.toast_success(format!("Connected to {name}"));
                }
            }
            Err(message) => {
                self.session = None;
                self.conn_status = ConnStatus::Failed(message.clone());
                if self.overlay.is_none() {
                    self.show_message(format!("Could not connect to {name}"), message);
                } else {
                    self.toast_error(format!(
                        "Could not connect to {name}: {}",
                        first_line(&message)
                    ));
                }
            }
        }
    }

    fn handle_schema_loaded(&mut self, token: u64, result: Result<Schema, String>) {
        if token != self.schema_token || self.locked.is_some() {
            return;
        }
        self.schema_loading = false;
        match result {
            Ok(schema) => {
                self.schema = Some(schema);
                let len = self.schema.as_ref().map(|s| s.tables.len()).unwrap_or(0);
                if len == 0 {
                    self.sidebar_obj_sel = 0;
                } else {
                    self.sidebar_obj_sel = self.sidebar_obj_sel.min(len - 1);
                }
                self.sidebar_obj_scroll = 0;
            }
            Err(e) => {
                self.toast_error(format!("Schema load failed: {}", first_line(&e)));
            }
        }
    }

    // -----------------------------------------------------------------------
    // Query execution + history
    // -----------------------------------------------------------------------

    pub fn run_query(&mut self) {
        if !self.is_unlocked() {
            return;
        }
        let sql = self.editor.text();
        if sql.trim().is_empty() {
            self.focus = Focus::Editor;
            self.nav = NavTab::Query;
            self.toast_warn("Nothing to run — the SQL editor is empty.");
            return;
        }
        let Some(session) = self.session.clone() else {
            self.focus = Focus::Editor;
            self.nav = NavTab::Query;
            let msg = match &self.conn_status {
                ConnStatus::Connecting => "Still connecting — try again in a moment.",
                ConnStatus::Failed(_) => "Connection failed. Reconnect from the sidebar first.",
                _ => "No database connected. Pick one in the sidebar or press Ctrl+P.",
            };
            self.toast_warn(msg);
            return;
        };
        if self.query_running {
            self.toast_info("A query is already running.");
            return;
        }
        let conn = self
            .active_conn
            .as_deref()
            .and_then(|id| self.data.connection(id));
        let conn_name = conn
            .map(|c| c.name.clone())
            .unwrap_or_else(|| "database".into());
        let conn_kind = conn.map(|c| c.kind).unwrap_or_else(|| session.kind());
        self.nav = NavTab::Query;
        let token = self.next_token();
        self.query_token = token;
        self.query_running = true;
        let tx = self.tx.clone();
        let sql_for_task = sql.clone();
        let sql_for_history = sql.clone();
        tokio::spawn(async move {
            let outcome = session.execute(&sql_for_task).await;
            let _ = tx.send(AppEvent::QueryDone {
                token,
                outcome,
                sql: sql_for_history,
                conn_name,
                conn_kind,
            });
        });
    }

    fn handle_query_done(
        &mut self,
        token: u64,
        outcome: QueryOutcome,
        sql: String,
        conn_name: String,
        conn_kind: DbKind,
    ) {
        if token != self.query_token || self.locked.is_some() {
            return;
        }
        self.query_running = false;
        let error_text = outcome.error.as_ref().map(|e| {
            let mut s = String::new();
            if let Some(i) = e.statement_index {
                s.push_str(&format!("Statement {}: ", i + 1));
            }
            s.push_str(&e.message);
            if let Some(stmt) = &e.statement {
                s.push_str(&format!("\nSQL: {stmt}"));
            }
            s
        });
        self.last_query_error = error_text.map(|s| clip_chars(&s, 4000));
        let ok = outcome.error.is_none();
        let sql_upper = sql.to_ascii_uppercase();
        let may_change_schema = ["CREATE", "ALTER", "DROP", "ATTACH", "DETACH", "REINDEX"]
            .iter()
            .any(|kw| sql_upper.contains(kw));
        let editor_unchanged = self.editor.text() == sql;
        let rows: u64 = if outcome.results.iter().any(|r| r.is_tabular()) {
            outcome
                .results
                .iter()
                .filter(|r| r.is_tabular())
                .map(|r| r.rows.len() as u64)
                .sum()
        } else {
            outcome.results.iter().filter_map(|r| r.rows_affected).sum()
        };
        let summary = clip_chars(&outcome.summary(), 160);
        let elapsed = outcome.elapsed_ms;
        let history = HistoryEntry {
            ts: now_ts(),
            sql,
            connection: conn_name,
            kind: conn_kind,
            ok,
            elapsed_ms: elapsed,
            rows: Some(rows),
            summary: summary.clone(),
        };
        self.push_history(history);
        self.outcome = Some(outcome);
        self.active_result = 0;
        let result_count = self.outcome.as_ref().map(|o| o.results.len()).unwrap_or(0);
        self.result_cursors = vec![GridCursor::default(); result_count];
        self.result_cursors_page_reset();
        if self.nav == NavTab::Query {
            if self.focus == Focus::Results {
                // Keep the user in the results.
            } else if self.focus == Focus::Editor && editor_unchanged {
                // Only pull focus to results when the editor was not edited
                // while the query was in flight.
                self.focus = Focus::Results;
            }
        }
        self.persist();
        if self.session.is_some() && may_change_schema {
            // Keep the sidebar and AI schema context fresh after DDL without
            // waiting for a manual F6.
            self.start_schema_load();
        }
        if ok && self.nav != NavTab::Query {
            let conn = self
                .active_conn
                .as_deref()
                .and_then(|id| self.data.connection(id))
                .map(|c| c.name.clone())
                .unwrap_or_default();
            self.toast_success(format!("Query finished · {summary} · {conn}"));
        } else if !ok && self.nav != NavTab::Query {
            let msg = self
                .last_query_error
                .as_deref()
                .map(first_line)
                .unwrap_or("Query failed");
            self.toast_error(format!("Query failed: {}", clip_chars(msg, 100)));
        }
    }

    fn result_cursors_page_reset(&mut self) {
        self.results_page_rows = self.results_page_rows.max(1);
    }

    fn push_history(&mut self, entry: HistoryEntry) {
        if let Some(first) = self.data.history.first_mut()
            && first.sql == entry.sql
            && first.connection == entry.connection
        {
            *first = entry;
            return;
        }
        self.data.history.insert(0, entry);
        if self.data.history.len() > 200 {
            self.data.history.truncate(200);
        }
    }

    // -----------------------------------------------------------------------
    // Snippets
    // -----------------------------------------------------------------------

    pub fn open_save_snippet(&mut self) {
        let sql = self.editor.text();
        if sql.trim().is_empty() {
            self.toast_warn("Nothing to save — write some SQL first.");
            return;
        }
        let existing = self
            .data
            .snippets
            .iter()
            .find(|s| s.sql.trim() == sql.trim())
            .cloned();
        self.overlay = Some(Overlay::SnippetForm(SnippetForm::new(
            sql,
            existing.as_ref(),
        )));
    }

    fn save_snippet_form(&mut self) {
        let now = now_ts();
        let result = match self.overlay.as_ref() {
            Some(Overlay::SnippetForm(f)) => f.validate(&self.data.snippets, now),
            _ => return,
        };
        match result {
            Ok(snippet) => {
                let mut existed = false;
                if let Some(pos) = self.data.snippets.iter().position(|s| s.id == snippet.id) {
                    self.data.snippets[pos] = snippet.clone();
                    self.sidebar_saved_sel = pos;
                    existed = true;
                } else {
                    self.data.snippets.push(snippet.clone());
                    self.sidebar_saved_sel = self.data.snippets.len() - 1;
                }
                self.overlay = None;
                self.persist();
                self.toast_success(if existed {
                    format!("Snippet \"{}\" updated", snippet.name)
                } else {
                    format!("Snippet \"{}\" saved", snippet.name)
                });
            }
            Err(msg) => {
                if let Some(Overlay::SnippetForm(f)) = self.overlay.as_mut() {
                    f.error = Some(msg);
                }
            }
        }
    }

    pub fn load_snippet(&mut self, id: &str) {
        let Some(snippet) = self.data.snippets.iter().find(|s| s.id == id).cloned() else {
            self.toast_warn("Snippet not found.");
            return;
        };
        self.editor.replace_all(&snippet.sql);
        self.nav = NavTab::Query;
        self.focus = Focus::Editor;
        self.overlay = None;
        self.toast_info(format!(
            "Loaded \"{}\" · Ctrl+Z restores the previous editor content",
            snippet.name
        ));
    }

    fn confirm_delete_snippet(&mut self, id: &str) {
        let Some(snippet) = self.data.snippets.iter().find(|s| s.id == id).cloned() else {
            return;
        };
        self.overlay = Some(Overlay::Confirm(ConfirmDialog::new(
            "Delete saved snippet?",
            format!("Delete \"{}\"? This cannot be undone.", snippet.name),
            "Delete",
            true,
            ConfirmAction::DeleteSnippet(id.to_string()),
        )));
    }

    fn delete_snippet_now(&mut self, id: &str) {
        if let Some(pos) = self.data.snippets.iter().position(|s| s.id == id) {
            let removed = self.data.snippets.remove(pos);
            if self.data.snippets.is_empty() {
                self.sidebar_saved_sel = 0;
            } else if pos < self.sidebar_saved_sel {
                self.sidebar_saved_sel -= 1;
            } else if self.sidebar_saved_sel >= self.data.snippets.len() {
                self.sidebar_saved_sel = self.data.snippets.len() - 1;
            }
            self.sidebar_saved_scroll = self.sidebar_saved_scroll.min(self.sidebar_saved_sel);
            self.persist();
            self.toast_info(format!("Deleted snippet \"{}\"", removed.name));
        }
    }

    // -----------------------------------------------------------------------
    // Connections: forms + deletion
    // -----------------------------------------------------------------------

    pub fn open_new_connection_form(&mut self, kind: DbKind) {
        self.overlay = Some(Overlay::ConnectionForm(ConnectionForm::new(kind)));
    }

    pub fn open_edit_connection_form(&mut self, id: &str) {
        let Some(cfg) = self.data.connection(id).cloned() else {
            self.toast_warn("Connection not found.");
            return;
        };
        self.overlay = Some(Overlay::ConnectionForm(ConnectionForm::from_config(&cfg)));
    }

    fn start_connection_test(&mut self) {
        let target = match self.overlay.as_ref() {
            Some(Overlay::ConnectionForm(f)) => f.test_target(),
            _ => return,
        };
        match target {
            Ok(cfg) => {
                let token = self.next_token();
                if let Some(Overlay::ConnectionForm(f)) = self.overlay.as_mut() {
                    f.testing = Some(token);
                    f.test_result = None;
                    f.error = None;
                }
                let tx = self.tx.clone();
                tokio::spawn(async move {
                    let result = db::test_connection(&cfg).await;
                    let _ = tx.send(AppEvent::ConnectionTested { token, result });
                });
            }
            Err(msg) => {
                if let Some(Overlay::ConnectionForm(f)) = self.overlay.as_mut() {
                    f.test_result = None;
                    f.error = Some(msg);
                }
            }
        }
    }

    fn handle_connection_tested(&mut self, token: u64, result: Result<String, String>) {
        if let Some(Overlay::ConnectionForm(f)) = self.overlay.as_mut()
            && f.testing == Some(token)
        {
            f.testing = None;
            f.test_result = Some(result);
        }
    }

    fn save_connection_form(&mut self) {
        let editing_id = match self.overlay.as_ref() {
            Some(Overlay::ConnectionForm(f)) => f.editing_id.clone(),
            _ => return,
        };
        let result = match self.overlay.as_ref() {
            Some(Overlay::ConnectionForm(f)) => f.validate(&self.data.connections),
            _ => return,
        };
        let plan = match result {
            Ok(plan) => plan,
            Err(msg) => {
                if let Some(Overlay::ConnectionForm(f)) = self.overlay.as_mut() {
                    f.error = Some(msg);
                }
                return;
            }
        };
        if let Some(path) = plan.create_sqlite.clone() {
            // First step of the two-step confirmation: keep the filled form,
            // ask for explicit confirmation (default = Cancel), and create
            // nothing until the user accepts.
            let Some(Overlay::ConnectionForm(form)) = self.overlay.take() else {
                return;
            };
            self.pending_connection_form = Some(form);
            self.overlay = Some(Overlay::Confirm(ConfirmDialog::new(
                "Create new SQLite database?",
                format!(
                    "This file does not exist yet:\n{}\n\nCreate a new, empty SQLite database there and connect to it? Existing files are never overwritten.",
                    path.display()
                ),
                "Create & connect",
                false,
                ConfirmAction::CreateSqliteDatabase,
            )));
            return;
        }
        self.overlay = None;
        self.apply_connection_plan(plan.config, editing_id);
    }

    fn apply_connection_plan(&mut self, cfg: ConnectionConfig, editing_id: Option<String>) {
        self.overlay = None;
        let id = cfg.id.clone();
        let name = cfg.name.clone();
        let was_active = self.active_conn.as_deref() == Some(id.as_str());
        if let Some(pos) = self.data.connections.iter().position(|c| c.id == id) {
            self.data.connections[pos] = cfg;
            self.sidebar_conn_sel = pos;
        } else {
            self.data.connections.push(cfg);
            self.sidebar_conn_sel = self.data.connections.len() - 1;
        }
        if editing_id.is_some() {
            if was_active {
                self.connect_to(&id, true);
            } else {
                self.persist();
                self.toast_success(format!("Connection \"{name}\" saved"));
            }
        } else {
            self.connect_to(&id, false);
        }
    }

    fn cancel_pending_connection(&mut self) {
        if let Some(form) = self.pending_connection_form.take() {
            self.overlay = Some(Overlay::ConnectionForm(form));
        }
    }

    fn confirm_create_sqlite(&mut self) {
        let Some(form) = self.pending_connection_form.take() else {
            self.toast_warn("The connection form is no longer available.");
            return;
        };
        let editing_id = form.editing_id.clone();
        let plan = match form.validate(&self.data.connections) {
            Ok(plan) => plan,
            Err(msg) => {
                let mut form = form;
                form.error = Some(msg);
                self.overlay = Some(Overlay::ConnectionForm(form));
                return;
            }
        };
        match plan.create_sqlite {
            Some(path) => match db::sqlite::create_database(&path) {
                Ok(canonical) => {
                    let mut cfg = plan.config;
                    cfg.path = canonical.to_string_lossy().into_owned();
                    self.apply_connection_plan(cfg, editing_id);
                }
                Err(msg) => {
                    // Creation failed (e.g. permission denied): return to the
                    // form with every field intact and the error visible.
                    let mut form = form;
                    form.error = Some(msg);
                    self.overlay = Some(Overlay::ConnectionForm(form));
                }
            },
            None => {
                // The file appeared between validation and confirmation (or
                // this is an edit of a connection whose file was just created
                // externally): simply open the existing file.
                self.apply_connection_plan(plan.config, editing_id);
            }
        }
    }

    fn confirm_delete_connection(&mut self, id: &str) {
        let Some(cfg) = self.data.connection(id).cloned() else {
            return;
        };
        let used_by: Vec<String> = self
            .data
            .backup_jobs
            .iter()
            .filter(|j| j.connection_id == id)
            .map(|j| format!("• {}", j.name))
            .collect();
        if !used_by.is_empty() {
            self.show_message(
                "Connection is in use",
                format!(
                    "\"{}\" is used by {} backup job(s):\n{}\n\nDelete or repoint those backup jobs first.",
                    cfg.name,
                    used_by.len(),
                    used_by.join("\n")
                ),
            );
            return;
        }
        self.overlay = Some(Overlay::Confirm(ConfirmDialog::new(
            "Delete connection?",
            format!(
                "Delete connection \"{}\" ({})? The saved password and settings will be removed from the encrypted vault.",
                cfg.name,
                cfg.kind.label()
            ),
            "Delete",
            true,
            ConfirmAction::DeleteConnection(id.to_string()),
        )));
    }

    fn delete_connection_now(&mut self, id: &str) {
        let Some(pos) = self.data.connections.iter().position(|c| c.id == id) else {
            return;
        };
        let removed = self.data.connections.remove(pos);
        if self.data.settings.last_connection_id.as_deref() == Some(id) {
            self.data.settings.last_connection_id = None;
        }
        if self.active_conn.as_deref() == Some(id) {
            self.reset_runtime();
            self.active_conn = None;
            if self.nav == NavTab::Data {
                self.nav = NavTab::Query;
            }
            if matches!(
                self.focus,
                Focus::Results | Focus::DataGrid | Focus::DataFilter | Focus::DataEdit
            ) {
                self.focus = Focus::Editor;
            }
        }
        self.sidebar_conn_sel = if self.data.connections.is_empty() {
            0
        } else {
            pos.min(self.data.connections.len() - 1)
        };
        self.sidebar_conn_scroll = self.sidebar_conn_scroll.min(self.sidebar_conn_sel);
        self.sync_sidebar_selections();
        self.persist();
        self.toast_info(format!("Deleted connection \"{}\"", removed.name));
    }

    // -----------------------------------------------------------------------
    // Mode switching / focus helpers
    // -----------------------------------------------------------------------

    pub fn switch_nav(&mut self, tab: NavTab) {
        if self.cell_edit.is_some() {
            self.cancel_cell_edit();
        }
        if self.focus == Focus::DataFilter {
            self.cancel_filter_edit();
        }
        self.nav = tab;
        if tab == NavTab::Query {
            self.editor.snap_to_cursor();
        }
        self.focus = match tab {
            NavTab::Query => Focus::Editor,
            NavTab::Data => Focus::DataGrid,
            NavTab::Backups => Focus::Backups,
        };
    }

    pub fn toggle_sidebar_focus(&mut self) {
        if self.cell_edit.is_some() {
            self.cancel_cell_edit();
        }
        if self.focus == Focus::DataFilter {
            self.cancel_filter_edit();
        }
        if self.focus == Focus::Sidebar {
            self.leave_sidebar();
            return;
        }
        self.focus = Focus::Sidebar;
        self.sync_sidebar_selections();
        if self.data.connections.is_empty() {
            self.sidebar_section = if self.schema.as_ref().is_some_and(|s| !s.tables.is_empty())
                || !self.data.snippets.is_empty()
            {
                SidebarSection::Lower
            } else {
                SidebarSection::Connections
            };
        } else {
            self.sidebar_section = SidebarSection::Connections;
        }
    }

    fn leave_sidebar(&mut self) {
        if self.nav == NavTab::Query {
            self.editor.snap_to_cursor();
        }
        self.focus = match self.nav {
            NavTab::Query => Focus::Editor,
            NavTab::Data => Focus::DataGrid,
            NavTab::Backups => Focus::Backups,
        };
    }

    pub fn clear_editor(&mut self) {
        if self.editor.is_empty() {
            return;
        }
        self.editor.clear();
        self.nav = NavTab::Query;
        self.focus = Focus::Editor;
        self.toast_info("Editor cleared · Ctrl+Z to undo");
    }
}

fn now_ts() -> i64 {
    Local::now().timestamp()
}

fn first_line(s: &str) -> &str {
    s.lines().next().unwrap_or(s)
}

fn clip_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

// ---------------------------------------------------------------------------
// Data workspace
// ---------------------------------------------------------------------------

impl App {
    pub fn open_table(&mut self, table: TableInfo) {
        if self.session.is_none() {
            self.toast_warn("Connect to a database first.");
            return;
        }
        if self.cell_edit.is_some() {
            self.cancel_cell_edit();
        }
        if !self.data_tabs.is_empty() {
            let key = table.key();
            if let Some(pos) = self.data_tabs.iter().position(|t| t.table.key() == key) {
                self.active_data_tab = pos;
                self.nav = NavTab::Data;
                self.focus = Focus::DataGrid;
                return;
            }
        }
        let id = self.next_tab_id;
        self.next_tab_id += 1;
        let columns = table.columns.iter().map(|c| c.name.clone()).collect();
        let page_size = self.data.settings.data_page_size.clamp(10, 1000);
        let tab = DataTab {
            id,
            table,
            columns,
            rows: Vec::new(),
            total_rows: None,
            page: 0,
            page_size,
            filter_input: Input::new(false),
            filter_applied: String::new(),
            sort: None,
            cursor: GridCursor::default(),
            loading: true,
            error: None,
            loaded_once: false,
            token: 0,
            viewport_rows: 10,
        };
        self.data_tabs.push(tab);
        self.active_data_tab = self.data_tabs.len() - 1;
        self.nav = NavTab::Data;
        self.focus = Focus::DataGrid;
        let idx = self.active_data_tab;
        self.load_data_tab(idx);
    }

    fn load_data_tab(&mut self, idx: usize) {
        let Some(session) = self.session.clone() else {
            if let Some(tab) = self.data_tabs.get_mut(idx) {
                tab.loading = false;
                tab.loaded_once = true;
                tab.error = Some("Not connected. Reconnect and try again.".to_string());
            }
            return;
        };
        if idx >= self.data_tabs.len() {
            return;
        }
        let token = self.next_token();
        let (tab_id, table, filter, sort, limit, offset) = {
            let tab = &mut self.data_tabs[idx];
            tab.token = token;
            tab.loading = true;
            tab.error = None;
            let filter = {
                let f = tab.filter_applied.trim();
                if f.is_empty() {
                    None
                } else {
                    Some(f.to_string())
                }
            };
            let sort = tab.sort.clone();
            (
                tab.id,
                tab.table.clone(),
                filter,
                sort,
                tab.page_size,
                tab.page.saturating_mul(tab.page_size as u64),
            )
        };
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let result = session
                .load_table_data(
                    &table,
                    filter.as_deref(),
                    sort.as_ref().map(|(c, d)| (c.as_str(), *d)),
                    limit,
                    offset,
                )
                .await;
            let _ = tx.send(AppEvent::TableDataDone {
                token,
                tab_id,
                result,
            });
        });
    }

    fn handle_table_data_done(
        &mut self,
        token: u64,
        tab_id: u64,
        result: Result<db::TableData, String>,
    ) {
        if self.locked.is_some() {
            return;
        }
        let Some(idx) = self.data_tabs.iter().position(|t| t.id == tab_id) else {
            return;
        };
        if self.data_tabs[idx].token != token {
            return;
        }
        if self
            .cell_edit
            .as_ref()
            .is_some_and(|edit| edit.tab_id == tab_id)
        {
            self.cancel_cell_edit();
            self.toast_info("The table was refreshed — the in-progress cell edit was cancelled.");
        }
        let mut reload_for_page = false;
        {
            let tab = &mut self.data_tabs[idx];
            tab.loading = false;
            tab.loaded_once = true;
            match result {
                Ok(data) => {
                    let total = data.total_rows;
                    if data.rows.is_empty() && total.unwrap_or(0) > 0 && tab.page > 0 {
                        let last = (total.unwrap_or(1) - 1) / tab.page_size.max(1) as u64;
                        tab.page = last;
                        tab.cursor = GridCursor::default();
                        reload_for_page = true;
                    } else {
                        tab.error = None;
                        if !data.columns.is_empty() {
                            tab.columns = data.columns;
                        }
                        tab.rows = data.rows;
                        tab.total_rows = total;
                        tab.cursor.row = tab.cursor.row.min(tab.rows.len().saturating_sub(1));
                        tab.cursor.col = tab.cursor.col.min(tab.columns.len().saturating_sub(1));
                        tab.cursor.top_row =
                            tab.cursor.top_row.min(tab.rows.len().saturating_sub(1));
                    }
                }
                Err(e) => {
                    tab.error = Some(e);
                    tab.rows.clear();
                    tab.total_rows = None;
                    tab.cursor = GridCursor::default();
                }
            }
        }
        if reload_for_page {
            self.load_data_tab(idx);
        }
    }

    pub fn reload_active_data(&mut self) {
        if self.data_tabs.is_empty() {
            return;
        }
        let idx = self.active_data_tab.min(self.data_tabs.len() - 1);
        self.load_data_tab(idx);
    }

    fn apply_data_filter(&mut self) {
        if self.data_tabs.is_empty() {
            return;
        }
        let idx = self.active_data_tab.min(self.data_tabs.len() - 1);
        {
            let tab = &mut self.data_tabs[idx];
            tab.filter_applied = tab.filter_input.value.trim().to_string();
            tab.page = 0;
            tab.cursor = GridCursor::default();
        }
        self.focus = Focus::DataGrid;
        self.load_data_tab(idx);
    }

    fn cancel_filter_edit(&mut self) {
        if let Some(tab) = self.data_tabs.get_mut(self.active_data_tab) {
            let applied = tab.filter_applied.clone();
            tab.filter_input.set(applied);
        }
        self.focus = Focus::DataGrid;
    }

    fn clear_data_filter(&mut self) {
        if self.data_tabs.is_empty() {
            return;
        }
        let idx = self.active_data_tab.min(self.data_tabs.len() - 1);
        {
            let tab = &mut self.data_tabs[idx];
            tab.filter_input.clear();
            tab.filter_applied.clear();
            tab.page = 0;
            tab.cursor = GridCursor::default();
        }
        self.load_data_tab(idx);
    }

    fn goto_data_page(&mut self, delta: i64) {
        if self.data_tabs.is_empty() {
            return;
        }
        let idx = self.active_data_tab.min(self.data_tabs.len() - 1);
        let changed = {
            let tab = &mut self.data_tabs[idx];
            let pages = tab.total_pages().max(1) as i64;
            let target = (tab.page as i64 + delta).clamp(0, pages - 1) as u64;
            if target != tab.page {
                tab.page = target;
                tab.cursor = GridCursor::default();
                true
            } else {
                false
            }
        };
        if changed {
            self.load_data_tab(idx);
        }
    }

    fn cycle_data_sort(&mut self, col_idx: usize) {
        if self.data_tabs.is_empty() {
            return;
        }
        let idx = self.active_data_tab.min(self.data_tabs.len() - 1);
        let name = {
            let tab = &self.data_tabs[idx];
            tab.columns
                .get(col_idx)
                .cloned()
                .or_else(|| tab.table.columns.get(col_idx).map(|c| c.name.clone()))
        };
        let Some(name) = name else {
            return;
        };
        {
            let tab = &mut self.data_tabs[idx];
            tab.sort = match tab.sort.take() {
                Some((c, desc)) if c == name => {
                    if desc {
                        None
                    } else {
                        Some((c, true))
                    }
                }
                _ => Some((name, false)),
            };
            tab.page = 0;
            tab.cursor = GridCursor::default();
        }
        self.load_data_tab(idx);
    }

    fn switch_data_tab(&mut self, delta: i64) {
        if self.data_tabs.is_empty() {
            return;
        }
        let len = self.data_tabs.len() as i64;
        let cur = self.active_data_tab.min(self.data_tabs.len() - 1) as i64;
        self.active_data_tab = (cur + delta).rem_euclid(len) as usize;
        self.nav = NavTab::Data;
        self.focus = Focus::DataGrid;
    }

    fn close_active_data_tab(&mut self) {
        if self.data_tabs.is_empty() {
            return;
        }
        let idx = self.active_data_tab.min(self.data_tabs.len() - 1);
        let id = self.data_tabs[idx].id;
        self.close_data_tab_by_id(id);
    }

    fn close_data_tab_by_id(&mut self, id: u64) {
        if self
            .cell_edit
            .as_ref()
            .is_some_and(|edit| edit.tab_id == id)
        {
            self.cancel_cell_edit();
        }
        let Some(pos) = self.data_tabs.iter().position(|t| t.id == id) else {
            return;
        };
        self.data_tabs.remove(pos);
        if self.data_tabs.is_empty() {
            self.active_data_tab = 0;
        } else if pos < self.active_data_tab {
            self.active_data_tab -= 1;
        } else if self.active_data_tab >= self.data_tabs.len() {
            self.active_data_tab = self.data_tabs.len() - 1;
        }
        if self.nav == NavTab::Data && self.focus == Focus::DataFilter {
            self.focus = Focus::DataGrid;
        }
    }

    fn open_record(
        &mut self,
        title: String,
        columns: Vec<String>,
        cells: Vec<Cell>,
        sel_col: usize,
    ) {
        if columns.is_empty() || cells.is_empty() {
            self.toast_info("No row to inspect.");
            return;
        }
        let mut modal = RecordModal::new(title, columns, cells);
        modal.selected = sel_col.min(modal.columns.len().saturating_sub(1));
        self.overlay = Some(Overlay::Record(modal));
    }

    fn open_record_from_results(&mut self) {
        let Some(outcome) = self.outcome.as_ref() else {
            return;
        };
        let Some(res) = outcome.results.get(self.active_result) else {
            return;
        };
        if !res.is_tabular() || res.rows.is_empty() {
            return;
        }
        let cursor = self
            .result_cursors
            .get(self.active_result)
            .copied()
            .unwrap_or_default();
        let row_idx = cursor.row.min(res.rows.len() - 1);
        let title = format!("Row {}", row_idx + 1);
        self.open_record(
            title,
            res.columns.clone(),
            res.rows[row_idx].clone(),
            cursor.col,
        );
    }

    fn open_record_from_data(&mut self) {
        if self.data_tabs.is_empty() {
            return;
        }
        let idx = self.active_data_tab.min(self.data_tabs.len() - 1);
        let tab = &self.data_tabs[idx];
        if tab.rows.is_empty() {
            return;
        }
        let row_idx = tab.cursor.row.min(tab.rows.len() - 1);
        let absolute = tab.page.saturating_mul(tab.page_size as u64) + row_idx as u64 + 1;
        let title = format!("{} · Row {}", tab.table.display_name(), absolute);
        let columns = tab.columns.clone();
        let cells = tab.rows[row_idx].clone();
        let sel = tab.cursor.col;
        self.open_record(title, columns, cells, sel);
    }
}

// ---------------------------------------------------------------------------
// Inline cell editing (Data browser)
// ---------------------------------------------------------------------------

impl App {
    /// Begin editing the selected cell in the active Data tab. Refuses views,
    /// tables without a primary key, BLOB values, and rows/pages still loading.
    pub fn start_cell_edit(&mut self) {
        if self.pending_cell_updates > 0 {
            self.toast_info("Saving the previous cell change — one moment.");
            return;
        }
        if self.data_tabs.is_empty() {
            return;
        }
        self.active_data_tab = self.active_data_tab.min(self.data_tabs.len() - 1);
        let idx = self.active_data_tab;
        let tab = &self.data_tabs[idx];
        if tab.table.kind != crate::db::TableKind::Table {
            self.toast_warn("Views are read-only — edit the underlying table with SQL.");
            return;
        }
        if !tab.table.columns.iter().any(|c| c.primary_key) {
            self.toast_warn(
                "This table has no primary key; inline editing is disabled for safety. Use SQL instead.",
            );
            return;
        }
        if tab.loading {
            self.toast_info("Wait for the current page to finish loading before editing.");
            return;
        }
        if tab.rows.is_empty() || tab.columns.is_empty() {
            self.toast_info("There is no row to edit on this page.");
            return;
        }
        let row = tab.cursor.row.min(tab.rows.len() - 1);
        let col = tab.cursor.col.min(tab.columns.len() - 1);
        let Some(original) = tab.rows.get(row).and_then(|r| r.get(col)).cloned() else {
            self.toast_info("There is no row to edit on this page.");
            return;
        };
        if original.kind == crate::db::CellKind::Blob {
            self.toast_warn("BLOB values can't be edited inline — use an SQL UPDATE instead.");
            return;
        }
        if !original.is_null() && original.raw().len() > MAX_CELL_EDIT_BYTES {
            self.toast_warn("This value is too large for inline editing — use SQL instead.");
            return;
        }
        let mut input = Input::new(false).with_limit(MAX_CELL_EDIT_BYTES);
        if !original.is_null() {
            input.set(original.raw().to_string());
        }
        let tab_id = tab.id;
        let set_null = original.is_null();
        self.cell_edit = Some(CellEditState {
            tab_id,
            row,
            col,
            input,
            set_null,
            original,
        });
        self.nav = NavTab::Data;
        self.focus = Focus::DataEdit;
    }

    pub fn cancel_cell_edit(&mut self) {
        self.cell_edit = None;
        if self.focus == Focus::DataEdit {
            self.focus = Focus::DataGrid;
        }
    }

    fn toggle_cell_edit_null(&mut self) {
        if let Some(edit) = self.cell_edit.as_mut() {
            edit.set_null = !edit.set_null;
        }
    }

    fn handle_data_edit_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        match key.code {
            KeyCode::Esc if !alt => {
                self.cancel_cell_edit();
                return;
            }
            KeyCode::Enter if !ctrl && !alt => {
                self.commit_cell_edit();
                return;
            }
            KeyCode::F(8) if !ctrl && !alt => {
                self.toggle_cell_edit_null();
                return;
            }
            KeyCode::Tab | KeyCode::BackTab => return,
            _ => {}
        }
        let Some(edit) = self.cell_edit.as_mut() else {
            self.focus = Focus::DataGrid;
            return;
        };
        if edit.set_null {
            match key.code {
                KeyCode::Char(c) if ctrl && !alt && c.eq_ignore_ascii_case(&'u') => {
                    edit.set_null = false;
                    edit.input.clear();
                }
                KeyCode::Char(c) if !(ctrl && !alt) && !c.is_control() => {
                    // Typing while the NULL pill is active switches back to a
                    // text value and appends the typed character.
                    edit.set_null = false;
                    edit.input.insert_str(&c.to_string());
                }
                KeyCode::Backspace | KeyCode::Delete if !ctrl && !alt => {
                    edit.set_null = false;
                }
                _ => {}
            }
            return;
        }
        edit.input.handle_edit_key(&key);
    }

    fn commit_cell_edit(&mut self) {
        let Some(edit) = self.cell_edit.take() else {
            if self.focus == Focus::DataEdit {
                self.focus = Focus::DataGrid;
            }
            return;
        };
        self.focus = Focus::DataGrid;
        if self.pending_cell_updates > 0 {
            self.cell_edit = Some(edit);
            self.focus = Focus::DataEdit;
            self.toast_info("Saving the previous cell change — one moment.");
            return;
        }
        let Some(session) = self.session.clone() else {
            self.toast_warn("Not connected any more — the cell edit was cancelled.");
            return;
        };
        let Some(idx) = self.data_tabs.iter().position(|t| t.id == edit.tab_id) else {
            self.toast_warn("That table tab was closed — the cell edit was cancelled.");
            return;
        };
        let (table, columns, row, col_name) = {
            let tab = &self.data_tabs[idx];
            let Some(col_name) = tab.columns.get(edit.col).cloned() else {
                self.toast_warn("The table changed — the cell edit was cancelled.");
                return;
            };
            let Some(current) = tab
                .rows
                .get(edit.row)
                .and_then(|r| r.get(edit.col))
                .cloned()
            else {
                self.toast_warn("The row changed — the cell edit was cancelled.");
                return;
            };
            if current != edit.original {
                self.toast_warn("The row changed since editing started — the edit was cancelled.");
                return;
            }
            (
                tab.table.clone(),
                tab.columns.clone(),
                tab.rows[edit.row].clone(),
                col_name,
            )
        };
        let new_text = edit.input.value.clone();
        let unchanged = (edit.set_null && edit.original.is_null())
            || (!edit.set_null
                && !edit.original.is_null()
                && edit.original.raw() == new_text.as_str());
        if unchanged {
            self.nav = NavTab::Data;
            self.focus = Focus::DataGrid;
            self.toast_info("No changes to save");
            return;
        }
        let token = self.next_token();
        self.pending_cell_updates += 1;
        self.nav = NavTab::Data;
        self.focus = Focus::DataGrid;
        self.toast_info(format!("Saving {col_name}…"));
        let tx = self.tx.clone();
        let tab_id = edit.tab_id;
        let row_index = edit.row;
        let col_index = edit.col;
        let original = edit.original.clone();
        let set_null = edit.set_null;
        let new_text_for_event = new_text.clone();
        tokio::spawn(async move {
            let result = session
                .update_cell(
                    &table,
                    &columns,
                    &row,
                    &col_name,
                    if set_null {
                        None
                    } else {
                        Some(new_text.as_str())
                    },
                )
                .await;
            let _ = tx.send(AppEvent::CellUpdateDone {
                token,
                tab_id,
                column: col_name,
                row_index,
                col_index,
                original,
                new_text: new_text_for_event,
                set_null,
                result,
            });
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_cell_update_done(
        &mut self,
        _token: u64,
        tab_id: u64,
        column: String,
        row_index: usize,
        col_index: usize,
        original: Cell,
        new_text: String,
        set_null: bool,
        result: Result<(), String>,
    ) {
        self.pending_cell_updates = self.pending_cell_updates.saturating_sub(1);
        if self.locked.is_some() {
            return;
        }
        match result {
            Ok(()) => {
                self.toast_success(format!("Updated {column}"));
                if let Some(idx) = self.data_tabs.iter().position(|t| t.id == tab_id) {
                    // Refresh the page so filters, sorting, totals and any
                    // triggers/constraints are reflected immediately.
                    self.load_data_tab(idx);
                }
            }
            Err(message) => {
                // Preserve the user's draft and reopen the editor on the same
                // cell so a typo or constraint violation can be corrected.
                let mut reopened = false;
                if let Some(idx) = self.data_tabs.iter().position(|t| t.id == tab_id) {
                    let unchanged = self.data_tabs[idx]
                        .rows
                        .get(row_index)
                        .and_then(|r| r.get(col_index))
                        .is_some_and(|cell| *cell == original);
                    if unchanged && !self.data_tabs[idx].loading && self.pending_cell_updates == 0 {
                        self.cell_edit = Some(CellEditState {
                            tab_id,
                            row: row_index,
                            col: col_index,
                            input: Input::with_value(new_text, false),
                            set_null,
                            original,
                        });
                        self.active_data_tab = idx;
                        self.nav = NavTab::Data;
                        self.focus = Focus::DataEdit;
                        reopened = true;
                    }
                }
                if !reopened && self.nav == NavTab::Data {
                    self.focus = Focus::DataGrid;
                }
                if self.overlay.is_none() {
                    self.show_message("Could not update cell", message);
                } else {
                    self.toast_error(format!("Update failed: {}", first_line(&message)));
                }
            }
        }
    }

    fn copy_active_data_cell(&mut self) {
        if self.data_tabs.is_empty() {
            return;
        }
        let idx = self.active_data_tab.min(self.data_tabs.len() - 1);
        let copy = {
            let tab = &self.data_tabs[idx];
            tab.rows
                .get(tab.cursor.row)
                .and_then(|r| r.get(tab.cursor.col))
                .map(|cell| {
                    let col = tab
                        .columns
                        .get(tab.cursor.col)
                        .cloned()
                        .unwrap_or_else(|| "value".into());
                    (cell.raw().to_string(), format!("Cell ({col})"))
                })
        };
        if let Some((text, what)) = copy {
            self.request_copy(text, &what);
        }
    }

    fn copy_active_data_row(&mut self) {
        if self.data_tabs.is_empty() {
            return;
        }
        let idx = self.active_data_tab.min(self.data_tabs.len() - 1);
        let copy = {
            let tab = &self.data_tabs[idx];
            tab.rows.get(tab.cursor.row).map(|row| {
                let tsv = row.iter().map(|c| c.raw()).collect::<Vec<_>>().join("\t");
                let n = tab.page * tab.page_size as u64 + tab.cursor.row as u64 + 1;
                (tsv, format!("Row {n}"))
            })
        };
        if let Some((text, what)) = copy {
            self.request_copy(text, &what);
        }
    }
}

// ---------------------------------------------------------------------------
// Backups workspace
// ---------------------------------------------------------------------------

impl App {
    pub fn selected_job(&self) -> Option<&BackupJob> {
        if self.data.backup_jobs.is_empty() {
            None
        } else {
            self.data
                .backup_jobs
                .get(self.jobs_sel.min(self.data.backup_jobs.len() - 1))
        }
    }

    pub fn open_new_backup_form(&mut self) {
        if self.data.connections.is_empty() {
            self.toast_warn(
                "Add a database connection first — backup jobs need something to back up.",
            );
            return;
        }
        let form = BackupForm::new(&self.data.connections, self.active_conn.as_deref());
        self.overlay = Some(Overlay::BackupForm(form));
    }

    fn open_edit_backup_form(&mut self, id: &str) {
        if self.running_jobs.contains(id) {
            self.toast_warn("This backup is running — wait for it to finish before editing.");
            return;
        }
        let Some(job) = self.data.job(id).cloned() else {
            self.toast_warn("Backup job not found.");
            return;
        };
        self.overlay = Some(Overlay::BackupForm(BackupForm::from_job(
            &job,
            &self.data.connections,
        )));
    }

    fn open_edit_selected_backup(&mut self) {
        let Some(id) = self.selected_job().map(|j| j.id.clone()) else {
            self.toast_info("No backup job selected.");
            return;
        };
        self.open_edit_backup_form(&id);
    }

    fn save_backup_form(&mut self) {
        let now = now_ts();
        let result = match self.overlay.as_ref() {
            Some(Overlay::BackupForm(f)) => {
                f.validate(&self.data.backup_jobs, &self.data.connections, now)
            }
            _ => return,
        };
        let mut job = match result {
            Ok(job) => job,
            Err(msg) => {
                if let Some(Overlay::BackupForm(f)) = self.overlay.as_mut() {
                    f.error = Some(msg);
                }
                return;
            }
        };
        let editing =
            matches!(&self.overlay, Some(Overlay::BackupForm(f)) if f.editing_id.is_some());
        let mut existed = false;
        if let Some(pos) = self.data.backup_jobs.iter().position(|j| j.id == job.id) {
            // Preserve runtime metadata in case a scheduled run finished while
            // the form was open.
            let live = &self.data.backup_jobs[pos];
            job.created_at = live.created_at;
            job.last_run_at = live.last_run_at;
            job.last_status = live.last_status;
            job.last_message = live.last_message.clone();
            job.last_file = live.last_file.clone();
            job.last_duration_ms = live.last_duration_ms;
            self.data.backup_jobs[pos] = job;
            self.jobs_sel = pos;
            existed = true;
        } else {
            self.data.backup_jobs.push(job);
            self.jobs_sel = self.data.backup_jobs.len() - 1;
        }
        self.overlay = None;
        self.nav = NavTab::Backups;
        self.focus = Focus::Backups;
        self.persist();
        let name = self
            .data
            .backup_jobs
            .get(self.jobs_sel)
            .map(|j| j.name.clone())
            .unwrap_or_else(|| "job".into());
        let verb = if existed && editing {
            "updated"
        } else {
            "saved"
        };
        self.toast_success(format!("Backup job \"{name}\" {verb}"));
    }

    fn delete_backup_job_now(&mut self, id: &str) {
        let Some(pos) = self.data.backup_jobs.iter().position(|j| j.id == id) else {
            return;
        };
        if self.running_jobs.contains(id) {
            self.toast_warn("This backup is running — wait for it to finish before deleting.");
            return;
        }
        let removed = self.data.backup_jobs.remove(pos);
        if self.data.backup_jobs.is_empty() {
            self.jobs_sel = 0;
        } else if pos < self.jobs_sel {
            self.jobs_sel -= 1;
        } else if self.jobs_sel >= self.data.backup_jobs.len() {
            self.jobs_sel = self.data.backup_jobs.len() - 1;
        }
        self.jobs_scroll = self.jobs_scroll.min(self.jobs_sel);
        self.persist();
        self.toast_info(format!("Deleted backup job \"{}\"", removed.name));
    }

    fn confirm_delete_backup_job(&mut self, id: &str) {
        let Some(job) = self.data.job(id).cloned() else {
            return;
        };
        if self.running_jobs.contains(id) {
            self.toast_warn("This backup is running — wait for it to finish before deleting.");
            return;
        }
        self.overlay = Some(Overlay::Confirm(ConfirmDialog::new(
            "Delete backup job?",
            format!(
                "Delete backup job \"{}\"? Existing archive files in the destination folder are left untouched.",
                job.name
            ),
            "Delete",
            true,
            ConfirmAction::DeleteJob(id.to_string()),
        )));
    }

    fn toggle_backup_job(&mut self, id: &str) {
        if self.running_jobs.contains(id) {
            self.toast_warn(
                "This backup is running — wait for it to finish before pausing or resuming.",
            );
            return;
        }
        let now = now_ts();
        let Some(job) = self.data.job_mut(id) else {
            return;
        };
        job.enabled = !job.enabled;
        job.next_run_at = if job.enabled {
            backup::next_run_after(now, job.schedule)
        } else {
            None
        };
        let (name, enabled, manual) = (
            job.name.clone(),
            job.enabled,
            job.schedule == vault::Schedule::Manual,
        );
        self.persist();
        if enabled {
            if manual {
                self.toast_info(format!("Backup job \"{name}\" resumed (manual schedule)"));
            } else {
                self.toast_success(format!("Backup job \"{name}\" resumed"));
            }
        } else {
            self.toast_info(format!("Backup job \"{name}\" paused"));
        }
    }

    fn run_selected_job(&mut self) {
        let Some(id) = self.selected_job().map(|j| j.id.clone()) else {
            self.toast_info("No backup job selected.");
            return;
        };
        self.start_backup_job(&id);
    }

    pub fn start_backup_job(&mut self, id: &str) {
        if self.locked.is_some() {
            return;
        }
        if self.running_jobs.contains(id) {
            self.toast_info("This backup is already running.");
            return;
        }
        let Some(job) = self.data.job(id).cloned() else {
            self.toast_warn("Backup job not found.");
            return;
        };
        let Some(conn) = self.data.connection(&job.connection_id).cloned() else {
            let outcome = BackupOutcome {
                ok: false,
                message: format!(
                    "Connection profile for job \"{}\" no longer exists",
                    job.name
                ),
                file: None,
                duration_ms: 0,
            };
            self.record_backup_outcome(id, outcome);
            return;
        };
        if conn.kind == DbKind::Postgres && backup::find_pg_dump().is_none() {
            let outcome = BackupOutcome {
                ok: false,
                message: "pg_dump was not found. Install PostgreSQL client tools or set PGRS_PG_DUMP to the pg_dump path.".to_string(),
                file: None,
                duration_ms: 0,
            };
            self.record_backup_outcome(id, outcome);
            return;
        }
        let req = BackupRequest::from_job(&job, &conn);
        self.running_jobs.insert(id.to_string());
        // Do not change the workspace or focus here: scheduled runs must never
        // yank the user away from their editor. Completion is reported via a
        // toast and the Backups panel/log.
        self.toast_info(format!("Backup started · {}", job.name));
        let tx = self.tx.clone();
        let job_id = id.to_string();
        tokio::spawn(async move {
            let outcome = backup::run_backup(req).await;
            let _ = tx.send(AppEvent::BackupDone { job_id, outcome });
        });
    }

    fn handle_backup_done(&mut self, job_id: String, outcome: BackupOutcome) {
        self.running_jobs.remove(&job_id);
        if self.locked.is_some() {
            return;
        }
        self.record_backup_outcome(&job_id, outcome);
    }

    fn record_backup_outcome(&mut self, job_id: &str, outcome: BackupOutcome) {
        let now = now_ts();
        self.now = now;
        let exists = self.data.job(job_id).is_some();
        if !exists && self.running_jobs.remove(job_id) {
            // Job was removed while pending (normally impossible); still log.
        }
        let job_name = self
            .data
            .job(job_id)
            .map(|j| j.name.clone())
            .unwrap_or_else(|| "Backup".to_string());
        self.backup_logs.push_front(BackupLogEntry {
            ts: now,
            job_id: job_id.to_string(),
            job_name: job_name.clone(),
            ok: outcome.ok,
            message: outcome.message.clone(),
            duration_ms: outcome.duration_ms,
        });
        while self.backup_logs.len() > 200 {
            self.backup_logs.pop_back();
        }
        if let Some(job) = self.data.job_mut(job_id) {
            job.last_run_at = Some(now);
            job.last_status = Some(if outcome.ok {
                RunStatus::Success
            } else {
                RunStatus::Failed
            });
            job.last_message = Some(clip_chars(&outcome.message, 1024));
            job.last_file = outcome
                .file
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned());
            job.last_duration_ms = Some(outcome.duration_ms);
            job.next_run_at = if job.enabled {
                backup::next_run_after(now, job.schedule)
            } else {
                None
            };
        }
        self.persist();
        if outcome.ok {
            self.toast_success(format!(
                "Backup complete · {} · {}",
                job_name,
                format_duration_ms(outcome.duration_ms)
            ));
        } else {
            self.toast_error(format!(
                "Backup failed · {} · {}",
                job_name,
                clip_chars(first_line(&outcome.message), 90)
            ));
        }
    }

    pub fn scheduler_tick(&mut self) {
        if self.locked.is_some() {
            return;
        }
        let now = self.now;
        let due: Vec<String> = self
            .data
            .backup_jobs
            .iter()
            .filter(|j| {
                j.enabled
                    && !self.running_jobs.contains(&j.id)
                    && backup::is_due(now, j.next_run_at)
            })
            .map(|j| j.id.clone())
            .collect();
        for id in due {
            self.start_backup_job(&id);
        }
    }

    pub fn job_logs(&self, job_id: &str, limit: usize) -> Vec<&BackupLogEntry> {
        self.backup_logs
            .iter()
            .filter(|l| l.job_id == job_id)
            .take(limit)
            .collect()
    }
}

// ---------------------------------------------------------------------------
// AI assistant
// ---------------------------------------------------------------------------

impl App {
    /// Whether the local AI assistant is enabled in Settings. Disabled by
    /// default; nothing is detected for use or spawned until the user opts in.
    pub fn ai_enabled(&self) -> bool {
        self.is_unlocked() && self.data.settings.ai.enabled
    }

    pub fn detect_ai_tools(&self) -> Vec<ToolInfo> {
        ai::detect_tools_with_overrides(&self.data.settings.ai.tool_paths)
    }

    pub fn toggle_ai(&mut self) {
        if !self.is_unlocked() {
            return;
        }
        if self.cell_edit.is_some() {
            self.cancel_cell_edit();
        }
        if !self.data.settings.ai.enabled {
            if self.overlay.is_none() {
                self.open_settings();
            }
            self.toast_info(
                "AI assistant is disabled — enable it in Settings (Cmd+, / Ctrl+, / F9).",
            );
            return;
        }
        if self.ai.open {
            self.close_ai();
            return;
        }
        let current = self.ai.selected_kind();
        let preferred = self.data.settings.preferred_ai_tool.clone();
        self.ai.tools = self.detect_ai_tools();
        self.ai.selected = pick_tool_index(&self.ai.tools, current, preferred.as_deref());
        self.ai.open = true;
        if self.focus != Focus::AiPrompt {
            self.ai.return_focus = self.focus;
            self.focus = Focus::AiPrompt;
        }
    }

    pub fn close_ai(&mut self) {
        if !self.ai.open {
            return;
        }
        self.ai.open = false;
        if self.focus == Focus::AiPrompt {
            let target = self.ai.return_focus;
            self.focus = if target == Focus::AiPrompt {
                Focus::Editor
            } else {
                target
            };
        }
    }

    fn select_ai_tool(&mut self, kind: ToolKind) {
        let Some(pos) = self.ai.tools.iter().position(|t| t.kind == kind) else {
            return;
        };
        if !self.ai.tools[pos].available() {
            self.toast_warn(format!(
                "{} was not found on PATH. Install it and make sure it is executable.",
                kind.name()
            ));
            return;
        }
        if self.ai.selected != pos {
            self.ai.selected = pos;
            self.data.settings.preferred_ai_tool = Some(kind.key().to_string());
            self.persist();
        }
    }

    pub fn open_ai_and_run(&mut self, action: AiAction) {
        if !self.is_unlocked() {
            return;
        }
        if !self.data.settings.ai.enabled {
            self.overlay = None;
            self.open_settings();
            self.toast_warn(
                "Enable the AI assistant in Settings first, then run the action again.",
            );
            return;
        }
        if !self.ai.open {
            let current = self.ai.selected_kind();
            let preferred = self.data.settings.preferred_ai_tool.clone();
            self.ai.tools = self.detect_ai_tools();
            self.ai.selected = pick_tool_index(&self.ai.tools, current, preferred.as_deref());
            self.ai.open = true;
        }
        if self.focus != Focus::AiPrompt {
            self.ai.return_focus = self.focus;
            self.focus = Focus::AiPrompt;
        }
        self.run_ai(action);
    }

    pub fn run_ai(&mut self, action: AiAction) {
        if !self.is_unlocked() {
            return;
        }
        if !self.data.settings.ai.enabled {
            self.toast_warn(
                "AI assistant is disabled. Enable it in Settings (Cmd+, / Ctrl+, / F9).",
            );
            return;
        }
        if self.ai.running {
            self.toast_info("An AI request is already running — stop it or wait for it to finish.");
            return;
        }
        let Some(tool) = self.ai.selected_tool().cloned() else {
            self.toast_error("No AI tool selected.");
            return;
        };
        let Some(program) = tool.path.clone() else {
            self.toast_error(format!(
                "{} was not found on PATH. Install it, pick another tool, or set a binary override in Settings.",
                tool.kind.name()
            ));
            return;
        };
        let sql = self.editor.text();
        let question = self.ai.prompt.value.trim().to_string();
        let ai_settings = self.data.settings.ai.clone();
        let model = match ai_settings
            .tool_models
            .get(tool.kind.key())
            .map(String::as_str)
            .map(str::trim)
            .filter(|m| !m.is_empty())
        {
            Some(raw) => match ai::validate_model_name(raw) {
                Ok(model) => Some(model),
                Err(e) => {
                    self.toast_error(format!(
                        "Invalid model configured for {} in Settings: {e}",
                        tool.kind.name()
                    ));
                    return;
                }
            },
            None => None,
        };
        match action {
            AiAction::Ask if question.is_empty() => {
                self.focus = Focus::AiPrompt;
                self.toast_warn("Type a question for the AI first.");
                return;
            }
            AiAction::Explain | AiAction::Optimize if sql.trim().is_empty() => {
                self.focus = Focus::Editor;
                self.toast_warn("Write a SQL query in the editor first.");
                return;
            }
            AiAction::Fix if self.last_query_error.is_none() => {
                self.toast_warn("Run a query that fails first — Fix uses the last error.");
                return;
            }
            AiAction::Fix if sql.trim().is_empty() => {
                self.focus = Focus::Editor;
                self.toast_warn("Write a SQL query in the editor first.");
                return;
            }
            AiAction::Explain | AiAction::Optimize | AiAction::Fix if !ai_settings.include_sql => {
                self.toast_warn(
                    "This AI action needs the current SQL — enable Context: SQL in Settings first.",
                );
                return;
            }
            AiAction::Fix if !ai_settings.include_last_error => {
                self.toast_warn(
                    "Fix needs the last error — enable Context: Last error in Settings first.",
                );
                return;
            }
            _ => {}
        }
        let engine = self
            .active_conn
            .as_deref()
            .and_then(|id| self.data.connection(id))
            .map(|c| c.kind.label())
            .unwrap_or("unknown (no database connected)");
        let schema_text = if ai_settings.include_schema {
            self.schema
                .as_ref()
                .map(|s| s.describe_for_ai(ai_settings.schema_max_chars as usize))
                .unwrap_or_else(|| {
                    "-- schema not loaded (no database connected or schema loading failed)\n"
                        .to_string()
                })
        } else {
            String::new()
        };
        let error_text = if ai_settings.include_last_error {
            self.last_query_error.clone()
        } else {
            None
        };
        let prompt = {
            let ctx = PromptContext {
                engine,
                schema: &schema_text,
                sql: &sql,
                error: error_text.as_deref(),
                question: &question,
                include_schema: ai_settings.include_schema,
                include_sql: ai_settings.include_sql,
                include_error: ai_settings.include_last_error,
                schema_max_chars: ai_settings.schema_max_chars as usize,
                extra_instructions: &ai_settings.extra_instructions,
            };
            ai::build_prompt(action, &ctx)
        };
        let table_count = self.schema.as_ref().map(|s| s.tables.len()).unwrap_or(0);
        let run_id = self.next_token();
        let (cancel_tx, cancel_rx) = oneshot::channel();
        self.ai.run_id = run_id;
        self.ai.running = true;
        self.ai.cancel = Some(cancel_tx);
        self.ai.output.clear();
        self.ai.extracted_sql = None;
        self.ai.scroll = 0;
        self.ai.auto_scroll = true;
        self.ai.max_scroll = 0;
        self.ai.last_action = Some(action);
        let schema_note = if ai_settings.include_schema {
            format!("{table_count} objects")
        } else {
            "no schema".to_string()
        };
        let tool_label = match &model {
            Some(model) => format!("{} ({model})", tool.kind.name()),
            None => tool.kind.name().to_string(),
        };
        self.ai.context_note = format!(
            "{} · {} · {}{}",
            tool_label,
            engine,
            schema_note,
            match action {
                AiAction::Ask => "",
                AiAction::Explain => " · explain",
                AiAction::Optimize => " · optimize",
                AiAction::Fix => " · fix",
            }
        );
        let (ai_tx, mut ai_rx) = mpsc::unbounded_channel::<AiUpdate>();
        let app_tx = self.tx.clone();
        tokio::spawn(async move {
            while let Some(update) = ai_rx.recv().await {
                match update {
                    AiUpdate::Chunk { run_id, text } => {
                        let _ = app_tx.send(AppEvent::AiChunk { run_id, text });
                    }
                    AiUpdate::Done { run_id, result } => {
                        let _ = app_tx.send(AppEvent::AiDone { run_id, result });
                        break;
                    }
                }
            }
        });
        tokio::spawn(ai::run_and_stream(
            ai::AiRunRequest {
                tool: tool.kind,
                program,
                prompt,
                model,
                run_id,
                timeout: Duration::from_secs(ai_settings.timeout_seconds.max(1) as u64),
            },
            cancel_rx,
            ai_tx,
        ));
    }

    fn handle_ai_chunk(&mut self, run_id: u64, text: String) {
        if run_id != self.ai.run_id || !self.ai.running {
            return;
        }
        if self.ai.output.len() >= AI_OUTPUT_LIMIT {
            return;
        }
        let remaining = AI_OUTPUT_LIMIT - self.ai.output.len();
        if text.len() <= remaining {
            self.ai.output.push_str(&text);
        } else {
            let mut end = remaining;
            while end > 0 && !text.is_char_boundary(end) {
                end -= 1;
            }
            self.ai.output.push_str(&text[..end]);
            self.ai.output.push_str("\n… [output truncated]");
        }
    }

    fn handle_ai_done(&mut self, run_id: u64, result: AiResult) {
        if run_id != self.ai.run_id || !self.ai.running {
            return;
        }
        self.ai.running = false;
        self.ai.cancel = None;
        let tool = self
            .ai
            .selected_tool()
            .map(|t| t.kind.name().to_string())
            .unwrap_or_else(|| "AI".to_string());
        if result.ok {
            if self.ai.output.trim().is_empty() {
                self.ai.output = "The tool returned an empty response.".to_string();
                self.ai.extracted_sql = None;
                self.toast_warn(format!("{tool} returned no output"));
            } else {
                self.ai.extracted_sql = ai::extract_sql(&self.ai.output);
                if self.ai.extracted_sql.is_some() {
                    self.toast_success(format!(
                        "AI response ready · SQL extracted ({})",
                        format_duration_ms(result.duration_ms)
                    ));
                } else {
                    self.toast_success(format!(
                        "AI response ready · {}",
                        format_duration_ms(result.duration_ms)
                    ));
                }
            }
        } else {
            let message = result
                .error
                .unwrap_or_else(|| "Unknown AI error".to_string());
            if message == "Cancelled" {
                if self.ai.output.trim().is_empty() {
                    self.ai.output = "[Stopped]".to_string();
                } else {
                    self.ai.output.push_str("\n\n[Stopped]");
                }
                self.toast_info("AI request stopped");
            } else {
                if !self.ai.output.trim().is_empty() {
                    self.ai.output.push_str("\n\n");
                }
                self.ai
                    .output
                    .push_str(&format!("[{} error]\n{}", tool, message));
                self.toast_error(format!("{tool} failed — see the assistant panel"));
            }
            self.ai.extracted_sql = None;
        }
    }

    fn cancel_ai(&mut self) {
        if self.ai.running
            && let Some(cancel) = self.ai.cancel.take()
        {
            let _ = cancel.send(());
            self.toast_info("Stopping AI request…");
        }
    }

    fn clear_ai(&mut self) {
        if self.ai.running {
            self.toast_info("Stop the current AI request before clearing it.");
            return;
        }
        self.ai.output.clear();
        self.ai.extracted_sql = None;
        self.ai.scroll = 0;
        self.ai.auto_scroll = true;
        self.ai.max_scroll = 0;
        self.ai.last_action = None;
        self.ai.context_note.clear();
    }

    fn use_ai_sql(&mut self) {
        if !self.ai_enabled() {
            self.toast_warn(
                "AI assistant is disabled — enable it in Settings (Cmd+, / Ctrl+, / F9).",
            );
            return;
        }
        let Some(sql) = self.ai.extracted_sql.clone() else {
            self.toast_warn("No SQL code block found in the AI response.");
            return;
        };
        self.editor.replace_all(&sql);
        self.nav = NavTab::Query;
        self.focus = Focus::Editor;
        self.toast_info("SQL inserted into the editor · Ctrl+Z to undo · F5 to run");
    }

    fn scroll_ai_output(&mut self, delta: i64) {
        let max = self.ai.max_scroll;
        let cur = self.ai.scroll.min(max) as i64;
        let next = (cur + delta).clamp(0, max as i64) as usize;
        self.ai.scroll = next;
        self.ai.auto_scroll = next >= max;
    }
}

// ---------------------------------------------------------------------------
// Clipboard + commands + overlays opening
// ---------------------------------------------------------------------------

impl App {
    pub fn request_copy(&mut self, text: String, what: &str) {
        if text.is_empty() {
            self.toast_warn(format!("{what} is empty — nothing copied."));
            return;
        }
        if text.len() > CLIPBOARD_LIMIT {
            self.toast_warn(format!(
                "{what} is too large for OSC 52 clipboard ({} bytes, limit {}).",
                text.len(),
                CLIPBOARD_LIMIT
            ));
            return;
        }
        self.toast_success(format!("Sent {what} to clipboard (OSC 52)"));
        self.pending_clipboard = Some(text);
    }

    pub fn request_quit(&mut self) {
        if self.query_running
            || self.ai.running
            || !self.running_jobs.is_empty()
            || self.pending_cell_updates > 0
        {
            let mut parts = Vec::new();
            if self.query_running {
                parts.push("a query is running");
            }
            if self.pending_cell_updates > 0 {
                parts.push("a cell update is still being saved");
            }
            if self.ai.running {
                parts.push("an AI request is running");
            }
            if !self.running_jobs.is_empty() {
                parts.push("a backup is running");
            }
            self.overlay = Some(Overlay::Confirm(ConfirmDialog::new(
                "Quit pgrs while tasks are running?",
                format!(
                    "{}.\nQuitting now cancels in-flight work. Backups that already finished stay on disk.",
                    capitalize_first(&parts.join(", "))
                ),
                "Quit anyway",
                true,
                ConfirmAction::Quit,
            )));
            return;
        }
        self.persist();
        self.quit = true;
    }

    fn execute_confirm(&mut self, action: ConfirmAction) {
        match action {
            ConfirmAction::DeleteConnection(id) => self.delete_connection_now(&id),
            ConfirmAction::DeleteSnippet(id) => self.delete_snippet_now(&id),
            ConfirmAction::DeleteJob(id) => self.delete_backup_job_now(&id),
            // Handled specially in `confirm_now` because it needs the pending form.
            ConfirmAction::CreateSqliteDatabase => {}
            ConfirmAction::Quit => {
                self.persist();
                self.quit = true;
            }
        }
    }

    pub fn open_settings(&mut self) {
        if !self.is_unlocked() {
            return;
        }
        let form = SettingsForm::from_settings(&self.data.settings);
        self.overlay = Some(Overlay::Settings(form));
    }

    fn save_settings_form(&mut self) {
        let result = match self.overlay.as_ref() {
            Some(Overlay::Settings(f)) => f.validate(&self.data.settings),
            _ => return,
        };
        let settings = match result {
            Ok(settings) => settings,
            Err(msg) => {
                if let Some(Overlay::Settings(f)) = self.overlay.as_mut() {
                    f.error = Some(msg);
                }
                return;
            }
        };
        let was_enabled = self.data.settings.ai.enabled;
        self.data.settings = settings;
        self.overlay = None;
        let enabled = self.data.settings.ai.enabled;
        let want = self
            .data
            .settings
            .preferred_ai_tool
            .as_deref()
            .and_then(ToolKind::from_key);
        self.ai.tools = self.detect_ai_tools();
        self.ai.selected = pick_tool_index(&self.ai.tools, want, want.map(|k| k.key()));
        if !enabled {
            if let Some(cancel) = self.ai.cancel.take() {
                let _ = cancel.send(());
            }
            self.ai.open = false;
            if self.focus == Focus::AiPrompt {
                let target = self.ai.return_focus;
                self.focus = if target == Focus::AiPrompt {
                    Focus::Editor
                } else {
                    target
                };
            }
        }
        if !self.persist() {
            return;
        }
        if !enabled {
            self.toast_info("Settings saved · AI assistant disabled");
            return;
        }
        let preferred_available =
            want.is_some_and(|k| self.ai.tools.iter().any(|t| t.kind == k && t.available()));
        let any_available = self.ai.tools.iter().any(|t| t.available());
        if !preferred_available {
            if any_available {
                let fallback = self
                    .ai
                    .selected_kind()
                    .map(|k| k.name())
                    .unwrap_or("another tool");
                self.toast_warn(format!(
                    "Settings saved — preferred tool is unavailable; using {fallback} instead."
                ));
            } else {
                self.toast_warn(
                    "Settings saved, but no AI tool is available. Install one, set a binary override, or adjust the path.",
                );
            }
        } else if !was_enabled {
            self.toast_success("Settings saved · AI assistant enabled");
        } else {
            self.toast_success("Settings saved");
        }
    }

    pub fn open_help(&mut self) {
        self.overlay = Some(Overlay::Help(HelpState::new()));
    }

    pub fn open_history(&mut self) {
        let items = self.data.history.clone();
        self.overlay = Some(Overlay::History(HistoryModal::new(items)));
    }

    fn load_history_entry(&mut self, sql: &str) {
        self.editor.replace_all(sql);
        self.nav = NavTab::Query;
        self.focus = Focus::Editor;
        self.overlay = None;
        self.toast_info("History query loaded into the editor · Ctrl+Z to undo");
    }

    pub fn open_palette(&mut self) {
        let mut items: Vec<PaletteItem> = Vec::new();
        let mut add = |label: String, hint: String, category: &'static str, command: Command| {
            items.push(PaletteItem {
                label,
                hint,
                category,
                command,
            });
        };
        add(
            "Run query".into(),
            "F5 · Ctrl+Enter".into(),
            "Query",
            Command::RunQuery,
        );
        add(
            "Save SQL snippet…".into(),
            "Ctrl+S".into(),
            "Query",
            Command::SaveSnippet,
        );
        add(
            "Clear editor".into(),
            "Ctrl+L in editor · undoable".into(),
            "Query",
            Command::ClearEditor,
        );
        add(
            "Refresh schema".into(),
            "F6".into(),
            "Query",
            Command::RefreshSchema,
        );
        add(
            "AI: explain current SQL".into(),
            "uses current editor query".into(),
            "AI",
            Command::ExplainAi,
        );
        add(
            "AI: optimize current SQL".into(),
            "uses current editor query".into(),
            "AI",
            Command::OptimizeAi,
        );
        add(
            "AI: fix last error".into(),
            "uses last failed query".into(),
            "AI",
            Command::FixAi,
        );
        add(
            "Toggle AI assistant".into(),
            "F2".into(),
            "AI",
            Command::ToggleAi,
        );
        add(
            "Query history".into(),
            "saved in encrypted vault".into(),
            "Query",
            Command::OpenHistory,
        );
        if !self.data_tabs.is_empty() {
            add(
                "Close active data tab".into(),
                "Ctrl+W".into(),
                "Data",
                Command::CloseDataTab,
            );
            add(
                "Next data tab".into(),
                "Ctrl+→".into(),
                "Data",
                Command::NextDataTab,
            );
            add(
                "Previous data tab".into(),
                "Ctrl+←".into(),
                "Data",
                Command::PrevDataTab,
            );
        }
        add(
            "New connection…".into(),
            "+ in sidebar".into(),
            "Connections",
            Command::NewConnection,
        );
        if let Some(active) = self.active_conn.clone() {
            add(
                "Edit active connection…".into(),
                "e in sidebar".into(),
                "Connections",
                Command::EditActiveConnection,
            );
            add(
                "Delete active connection…".into(),
                "d in sidebar".into(),
                "Connections",
                Command::DeleteActiveConnection,
            );
            add(
                "Disconnect".into(),
                "x in sidebar".into(),
                "Connections",
                Command::Disconnect,
            );
            let _ = active;
        }
        for cfg in &self.data.connections {
            let hint = format!("{} · {}", cfg.kind.label(), cfg.target_label());
            add(
                format!("Connect: {}", cfg.name),
                hint,
                "Connect",
                Command::Connect(cfg.id.clone()),
            );
        }
        for snippet in &self.data.snippets {
            add(
                format!("Open snippet: {}", snippet.name),
                crate::sql::compact_preview(&snippet.sql, 60),
                "Snippets",
                Command::OpenSnippet(snippet.id.clone()),
            );
        }
        if let Some(schema) = &self.schema {
            for table in schema.tables.iter().take(200) {
                add(
                    format!("Browse: {}", table.display_name()),
                    format!("{} · {} columns", table.kind.label(), table.columns.len()),
                    "Tables",
                    Command::BrowseTable(table.key()),
                );
            }
        }
        add(
            "New backup job…".into(),
            "scheduled or manual".into(),
            "Backups",
            Command::NewBackupJob,
        );
        if let Some(job) = self.selected_job() {
            add(
                "Run selected backup job".into(),
                job.name.clone(),
                "Backups",
                Command::RunSelectedBackup,
            );
            add(
                "Edit selected backup job…".into(),
                job.name.clone(),
                "Backups",
                Command::EditJob(job.id.clone()),
            );
            add(
                "Delete selected backup job…".into(),
                job.name.clone(),
                "Backups",
                Command::DeleteJob(job.id.clone()),
            );
        }
        add(
            "Go to Query".into(),
            "Alt+1".into(),
            "Navigate",
            Command::GoQuery,
        );
        add(
            "Go to Data".into(),
            "Alt+2".into(),
            "Navigate",
            Command::GoData,
        );
        add(
            "Go to Backups".into(),
            "Alt+3".into(),
            "Navigate",
            Command::GoBackups,
        );
        add(
            "Settings…".into(),
            "Cmd+, / Ctrl+, / F9".into(),
            "App",
            Command::Settings,
        );
        add(
            "Lock vault".into(),
            "requires master password to reopen".into(),
            "Vault",
            Command::LockVault,
        );
        add("Help & shortcuts".into(), "F1".into(), "App", Command::Help);
        add("Quit pgrs".into(), "Ctrl+Q".into(), "App", Command::Quit);
        self.overlay = Some(Overlay::Palette(PaletteState::new(items)));
    }

    pub fn execute_command(&mut self, cmd: Command) {
        self.overlay = None;
        match cmd {
            Command::NewConnection => self.open_new_connection_form(DbKind::Sqlite),
            Command::EditActiveConnection => {
                if let Some(id) = self.active_conn.clone() {
                    self.open_edit_connection_form(&id);
                } else {
                    self.toast_info("No active connection.");
                }
            }
            Command::DeleteActiveConnection => {
                if let Some(id) = self.active_conn.clone() {
                    self.confirm_delete_connection(&id);
                } else {
                    self.toast_info("No active connection.");
                }
            }
            Command::EditConnection(id) => self.open_edit_connection_form(&id),
            Command::DeleteConnection(id) => self.confirm_delete_connection(&id),
            Command::Disconnect => self.disconnect(),
            Command::Connect(id) => self.connect_to(&id, true),
            Command::SaveSnippet => self.open_save_snippet(),
            Command::OpenSnippet(id) => self.load_snippet(&id),
            Command::DeleteSnippet(id) => self.confirm_delete_snippet(&id),
            Command::RunQuery => {
                self.nav = NavTab::Query;
                if self.focus != Focus::AiPrompt {
                    self.editor.snap_to_cursor();
                    self.focus = Focus::Editor;
                }
                self.run_query();
            }
            Command::ClearEditor => self.clear_editor(),
            Command::RefreshSchema => self.refresh_schema(),
            Command::EditDataCell => {
                self.focus = Focus::DataGrid;
                self.nav = NavTab::Data;
                self.start_cell_edit();
            }
            Command::ShowDataRow => self.open_record_from_data(),
            Command::CopyDataCell => self.copy_active_data_cell(),
            Command::CopyDataRow => self.copy_active_data_row(),
            Command::ToggleAi => self.toggle_ai(),
            Command::ExplainAi => self.open_ai_and_run(AiAction::Explain),
            Command::OptimizeAi => self.open_ai_and_run(AiAction::Optimize),
            Command::FixAi => self.open_ai_and_run(AiAction::Fix),
            Command::GoQuery => self.switch_nav(NavTab::Query),
            Command::GoData => self.switch_nav(NavTab::Data),
            Command::GoBackups => self.switch_nav(NavTab::Backups),
            Command::NewBackupJob => {
                self.nav = NavTab::Backups;
                self.focus = Focus::Backups;
                self.open_new_backup_form();
            }
            Command::RunSelectedBackup => self.run_selected_job(),
            Command::RunJob(id) => self.start_backup_job(&id),
            Command::EditJob(id) => {
                self.nav = NavTab::Backups;
                self.focus = Focus::Backups;
                self.open_edit_backup_form(&id);
            }
            Command::ToggleJob(id) => self.toggle_backup_job(&id),
            Command::DeleteJob(id) => self.confirm_delete_backup_job(&id),
            Command::BrowseTable(key) => {
                let table = self
                    .schema
                    .as_ref()
                    .and_then(|s| s.tables.iter().find(|t| t.key() == key).cloned());
                match table {
                    Some(t) => self.open_table(t),
                    None => self.toast_warn("That table is no longer in the schema."),
                }
            }
            Command::OpenHistory => self.open_history(),
            Command::Settings => self.open_settings(),
            Command::LockVault => self.lock_vault(),
            Command::Help => self.open_help(),
            Command::Quit => self.request_quit(),
            Command::CloseDataTab => {
                if self.data_tabs.is_empty() {
                    self.toast_info("No data tabs are open.");
                } else {
                    self.nav = NavTab::Data;
                    self.close_active_data_tab();
                }
            }
            Command::NextDataTab => {
                if self.data_tabs.len() < 2 {
                    self.toast_info("Only one data tab is open.");
                } else {
                    self.nav = NavTab::Data;
                    self.switch_data_tab(1);
                }
            }
            Command::PrevDataTab => {
                if self.data_tabs.len() < 2 {
                    self.toast_info("Only one data tab is open.");
                } else {
                    self.nav = NavTab::Data;
                    self.switch_data_tab(-1);
                }
            }
        }
    }

    fn open_header_connection_menu(&mut self, x: u16, y: u16) {
        let items: Vec<ContextItem> = self
            .data
            .connections
            .iter()
            .map(|c| {
                let is_active = self.active_conn.as_deref() == Some(c.id.as_str());
                ContextItem {
                    label: if is_active {
                        format!("{}  (reconnect)", c.name)
                    } else {
                        c.name.clone()
                    },
                    hint: format!("{} · {}", c.kind.short(), clip_chars(&c.target_label(), 30)),
                    command: Some(Command::Connect(c.id.clone())),
                    enabled: true,
                }
            })
            .chain(std::iter::once(ContextItem::new(
                "New connection…",
                "+",
                Command::NewConnection,
            )))
            .collect();
        self.overlay = Some(Overlay::Context(ContextMenu::new(x, y, items)));
    }

    fn open_vault_menu(&mut self, x: u16, y: u16) {
        let items = vec![
            ContextItem::new("Settings…", "Cmd+,", Command::Settings),
            ContextItem::new("Lock vault", "Ctrl+P", Command::LockVault),
            ContextItem::new("Help & shortcuts", "F1", Command::Help),
            ContextItem::new("Quit pgrs", "Ctrl+Q", Command::Quit),
        ];
        self.overlay = Some(Overlay::Context(ContextMenu::new(x, y, items)));
    }
}

fn capitalize_first(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) => c.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

// ---------------------------------------------------------------------------
// Events
// ---------------------------------------------------------------------------

impl App {
    pub fn handle_event(&mut self, event: AppEvent) {
        match event {
            AppEvent::Term(ev) => self.handle_term(ev),
            AppEvent::Connected { token, result } => self.handle_connected(token, result),
            AppEvent::SchemaLoaded { token, result } => self.handle_schema_loaded(token, result),
            AppEvent::QueryDone {
                token,
                outcome,
                sql,
                conn_name,
                conn_kind,
            } => self.handle_query_done(token, outcome, sql, conn_name, conn_kind),
            AppEvent::TableDataDone {
                token,
                tab_id,
                result,
            } => self.handle_table_data_done(token, tab_id, result),
            AppEvent::ConnectionTested { token, result } => {
                self.handle_connection_tested(token, result)
            }
            AppEvent::BackupDone { job_id, outcome } => self.handle_backup_done(job_id, outcome),
            AppEvent::CellUpdateDone {
                token,
                tab_id,
                column,
                row_index,
                col_index,
                original,
                new_text,
                set_null,
                result,
            } => self.handle_cell_update_done(
                token, tab_id, column, row_index, col_index, original, new_text, set_null, result,
            ),
            AppEvent::AiChunk { run_id, text } => self.handle_ai_chunk(run_id, text),
            AppEvent::AiDone { run_id, result } => self.handle_ai_done(run_id, result),
            AppEvent::Tick => self.on_tick(),
        }
    }

    fn handle_term(&mut self, ev: ratatui::crossterm::event::Event) {
        use ratatui::crossterm::event::{Event, KeyEventKind};
        match ev {
            Event::Key(key) if key.kind != KeyEventKind::Release => self.handle_key(key),
            Event::Mouse(mouse) => self.handle_mouse(mouse),
            Event::Paste(text) => self.handle_paste(&text),
            _ => {}
        }
    }

    pub fn on_tick(&mut self) {
        self.now = now_ts();
        self.tick_count = self.tick_count.wrapping_add(1);
        if self
            .toast
            .as_ref()
            .is_some_and(|t| Instant::now() >= t.until)
        {
            self.toast = None;
        }
        self.scheduler_tick();
    }
}

// ---------------------------------------------------------------------------
// Locked screen keys
// ---------------------------------------------------------------------------

impl App {
    fn handle_locked_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        if ctrl
            && !alt
            && matches!(
                key.code,
                KeyCode::Char('q') | KeyCode::Char('Q') | KeyCode::Char('c') | KeyCode::Char('C')
            )
        {
            self.quit = true;
            return;
        }
        let mut submit = false;
        if let Some(locked) = self.locked.as_mut() {
            match locked {
                LockedUi::Setup {
                    pw,
                    confirm,
                    active,
                    error,
                } => match key.code {
                    KeyCode::Tab | KeyCode::Down => {
                        *active = (*active + 1) % 2;
                        *error = None;
                    }
                    KeyCode::BackTab | KeyCode::Up => {
                        *active = (*active + 1) % 2;
                        *error = None;
                    }
                    KeyCode::Enter => {
                        if *active == 0 {
                            *active = 1;
                            *error = None;
                        } else {
                            submit = true;
                        }
                    }
                    KeyCode::Esc => {
                        *error = Some("Press Ctrl+Q to quit pgrs.".to_string());
                    }
                    _ => {
                        let input = if *active == 0 { pw } else { confirm };
                        if input.handle_edit_key(&key) {
                            *error = None;
                        }
                    }
                },
                LockedUi::Unlock { pw, error } => match key.code {
                    KeyCode::Enter => submit = true,
                    KeyCode::Esc => {
                        *error = Some("Press Ctrl+Q to quit pgrs.".to_string());
                    }
                    _ => {
                        if pw.handle_edit_key(&key) {
                            *error = None;
                        }
                    }
                },
            }
        }
        if submit {
            self.submit_locked();
        }
    }
}

// ---------------------------------------------------------------------------
// Key routing
// ---------------------------------------------------------------------------

impl App {
    pub fn handle_key(&mut self, key: KeyEvent) {
        if self.locked.is_some() {
            self.handle_locked_key(key);
            return;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        if ctrl && !alt && matches!(key.code, KeyCode::Char('q') | KeyCode::Char('Q')) {
            self.request_quit();
            return;
        }
        if ctrl && !alt && matches!(key.code, KeyCode::Char('c') | KeyCode::Char('C')) {
            if self.overlay.is_none()
                && self.focus == Focus::Editor
                && self.nav == NavTab::Query
                && let Some(text) = self.editor.selection_text()
            {
                self.request_copy(text, "Selection");
                return;
            }
            self.request_quit();
            return;
        }
        if self.overlay.is_some() {
            self.handle_overlay_key(key);
            return;
        }
        if !self.is_unlocked() {
            return;
        }
        // While a table cell is being edited, all keyboard input belongs to the
        // inline editor (Esc cancels, Enter saves, F8 toggles NULL). This keeps
        // refresh/navigation shortcuts from swapping rows underneath the edit.
        if self.focus == Focus::DataEdit {
            self.handle_data_edit_key(key);
            return;
        }
        if self.cell_edit.is_some() {
            self.cancel_cell_edit();
        }
        // Settings: Cmd+, (macOS terminals that forward Super), Ctrl+, and F9
        // as a portable fallback.
        let super_key = key.modifiers.contains(KeyModifiers::SUPER);
        if (super_key && key.code == KeyCode::Char(','))
            || (ctrl && !alt && key.code == KeyCode::Char(','))
            || key.code == KeyCode::F(9)
        {
            self.open_settings();
            return;
        }
        if ctrl && !alt {
            match key.code {
                KeyCode::Char('p') | KeyCode::Char('P') => {
                    self.open_palette();
                    return;
                }
                KeyCode::Char('1') => {
                    self.switch_nav(NavTab::Query);
                    return;
                }
                KeyCode::Char('2') => {
                    self.switch_nav(NavTab::Data);
                    return;
                }
                KeyCode::Char('3') => {
                    self.switch_nav(NavTab::Backups);
                    return;
                }
                KeyCode::Char('s') | KeyCode::Char('S') => {
                    self.open_save_snippet();
                    return;
                }
                KeyCode::Char('w') if self.nav == NavTab::Data && self.focus == Focus::DataGrid => {
                    self.close_active_data_tab();
                    return;
                }
                _ => {}
            }
        }
        // Alt+1/2/3 reliably switches workspaces (Ctrl+digit is rarely
        // transmitted as a distinct key by terminals, so it is only an alias).
        let alt_switch = if alt && !ctrl {
            match key.code {
                KeyCode::Char('1') => Some(NavTab::Query),
                KeyCode::Char('2') => Some(NavTab::Data),
                KeyCode::Char('3') => Some(NavTab::Backups),
                _ => None,
            }
        } else {
            None
        };
        if let Some(tab) = alt_switch {
            self.switch_nav(tab);
            return;
        }
        match key.code {
            KeyCode::F(1) => {
                self.open_help();
                return;
            }
            KeyCode::F(2) => {
                self.toggle_ai();
                return;
            }
            KeyCode::F(3) => {
                self.use_ai_sql();
                return;
            }
            KeyCode::F(4) => {
                self.toggle_sidebar_focus();
                return;
            }
            KeyCode::F(5) => {
                match (self.nav, self.focus) {
                    // Never execute SQL or backups from a text prompt/sidebar by
                    // accident: F5 only runs when SQL results/editor are focused.
                    (NavTab::Query, Focus::Editor | Focus::Results) => self.run_query(),
                    (NavTab::Data, _) => self.reload_active_data(),
                    _ => {}
                }
                return;
            }
            KeyCode::F(6) => {
                self.refresh_schema();
                if self.nav == NavTab::Data && self.focus == Focus::DataGrid {
                    self.reload_active_data();
                }
                return;
            }
            _ => {}
        }
        match self.focus {
            Focus::Sidebar => self.handle_sidebar_key(key),
            Focus::Editor => self.handle_editor_key(key),
            Focus::Results => self.handle_results_key(key),
            Focus::DataGrid => self.handle_data_grid_key(key),
            Focus::DataFilter => self.handle_data_filter_key(key),
            Focus::DataEdit => self.handle_data_edit_key(key),
            Focus::Backups => self.handle_backups_key(key),
            Focus::AiPrompt => self.handle_ai_prompt_key(key),
        }
    }

    fn handle_editor_key(&mut self, key: KeyEvent) {
        if self.nav != NavTab::Query {
            self.nav = NavTab::Query;
        }
        // Any key press ends a multi-click (double/triple) streak.
        self.last_editor_click = None;
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if key.code == KeyCode::Enter && ctrl {
            self.run_query();
            return;
        }
        if key.code == KeyCode::Char('l') && ctrl {
            self.clear_editor();
            return;
        }
        if key.code == KeyCode::Esc {
            if self.outcome.is_some() {
                self.editor.snap_to_cursor();
                self.focus = Focus::Results;
            }
            return;
        }
        self.editor.handle_key(&key);
    }

    fn handle_sidebar_key(&mut self, key: KeyEvent) {
        let mut activate = false;
        let mut edit_conn: Option<String> = None;
        let mut delete_conn: Option<String> = None;
        let mut delete_snippet: Option<String> = None;
        let mut disconnect = false;
        let mut open_snippet: Option<String> = None;
        let mut open_obj: Option<TableInfo> = None;
        let mut new_conn = false;
        if let Some(locked) = self.locked.as_ref() {
            let _ = locked;
            return;
        }
        match self.sidebar_section {
            SidebarSection::Connections => {
                let len = self.data.connections.len();
                match key.code {
                    KeyCode::Esc => {
                        self.leave_sidebar();
                        return;
                    }
                    KeyCode::Tab | KeyCode::BackTab => {
                        self.sidebar_section = SidebarSection::Lower;
                        self.sync_sidebar_selections();
                        return;
                    }
                    KeyCode::Up | KeyCode::Char('k') if len > 0 => {
                        self.sidebar_conn_sel = self.sidebar_conn_sel.saturating_sub(1);
                    }
                    KeyCode::Down | KeyCode::Char('j') if len > 0 => {
                        self.sidebar_conn_sel = (self.sidebar_conn_sel + 1).min(len - 1);
                    }
                    KeyCode::Home => self.sidebar_conn_sel = 0,
                    KeyCode::End => self.sidebar_conn_sel = len.saturating_sub(1),
                    KeyCode::Enter => activate = true,
                    KeyCode::Char('a') => new_conn = true,
                    KeyCode::Char('e') => {
                        edit_conn = self
                            .data
                            .connections
                            .get(self.sidebar_conn_sel)
                            .map(|c| c.id.clone());
                    }
                    KeyCode::Char('d') => {
                        delete_conn = self
                            .data
                            .connections
                            .get(self.sidebar_conn_sel)
                            .map(|c| c.id.clone());
                    }
                    KeyCode::Char('x') => {
                        if let Some(c) = self.data.connections.get(self.sidebar_conn_sel)
                            && self.active_conn.as_deref() == Some(c.id.as_str())
                        {
                            disconnect = true;
                        }
                    }
                    _ => {}
                }
            }
            SidebarSection::Lower => {
                match key.code {
                    KeyCode::Esc => {
                        self.leave_sidebar();
                        return;
                    }
                    KeyCode::Tab | KeyCode::BackTab => {
                        self.sidebar_section = SidebarSection::Connections;
                        self.sync_sidebar_selections();
                        return;
                    }
                    KeyCode::Left | KeyCode::Right => {
                        self.sidebar_tab = match self.sidebar_tab {
                            SidebarTab::Objects => SidebarTab::Saved,
                            SidebarTab::Saved => SidebarTab::Objects,
                        };
                        return;
                    }
                    KeyCode::Char('a') => {
                        new_conn = true;
                    }
                    _ => {}
                }
                if new_conn {
                    // handled below
                } else {
                    match self.sidebar_tab {
                        SidebarTab::Objects => {
                            let len = self.schema.as_ref().map(|s| s.tables.len()).unwrap_or(0);
                            match key.code {
                                KeyCode::Up | KeyCode::Char('k') if len > 0 => {
                                    self.sidebar_obj_sel = self.sidebar_obj_sel.saturating_sub(1);
                                }
                                KeyCode::Down | KeyCode::Char('j') if len > 0 => {
                                    self.sidebar_obj_sel = (self.sidebar_obj_sel + 1).min(len - 1);
                                }
                                KeyCode::Home if len > 0 => self.sidebar_obj_sel = 0,
                                KeyCode::End if len > 0 => self.sidebar_obj_sel = len - 1,
                                KeyCode::Enter => {
                                    open_obj = self
                                        .schema
                                        .as_ref()
                                        .and_then(|s| s.tables.get(self.sidebar_obj_sel).cloned());
                                }
                                _ => {}
                            }
                        }
                        SidebarTab::Saved => {
                            let len = self.data.snippets.len();
                            match key.code {
                                KeyCode::Up | KeyCode::Char('k') if len > 0 => {
                                    self.sidebar_saved_sel =
                                        self.sidebar_saved_sel.saturating_sub(1);
                                }
                                KeyCode::Down | KeyCode::Char('j') if len > 0 => {
                                    self.sidebar_saved_sel =
                                        (self.sidebar_saved_sel + 1).min(len - 1);
                                }
                                KeyCode::Home if len > 0 => self.sidebar_saved_sel = 0,
                                KeyCode::End if len > 0 => self.sidebar_saved_sel = len - 1,
                                KeyCode::Enter => {
                                    open_snippet = self
                                        .data
                                        .snippets
                                        .get(self.sidebar_saved_sel)
                                        .map(|s| s.id.clone());
                                }
                                KeyCode::Char('d') => {
                                    delete_snippet = self
                                        .data
                                        .snippets
                                        .get(self.sidebar_saved_sel)
                                        .map(|s| s.id.clone());
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
        }
        if new_conn {
            self.open_new_connection_form(DbKind::Sqlite);
            return;
        }
        if let Some(t) = open_obj {
            self.open_table(t);
            return;
        }
        if let Some(id) = open_snippet {
            self.load_snippet(&id);
            return;
        }
        if let Some(id) = edit_conn {
            self.open_edit_connection_form(&id);
            return;
        }
        if let Some(id) = delete_conn {
            self.confirm_delete_connection(&id);
            return;
        }
        if let Some(id) = delete_snippet {
            self.confirm_delete_snippet(&id);
            return;
        }
        if disconnect {
            self.disconnect();
            return;
        }
        if activate {
            let Some(cfg) = self.data.connections.get(self.sidebar_conn_sel).cloned() else {
                self.toast_info("No connections yet — press a or click + to add one.");
                return;
            };
            if self.active_conn.as_deref() == Some(cfg.id.as_str())
                && self.conn_status == ConnStatus::Ready
            {
                self.toast_info(format!("Already connected to {}", cfg.name));
                return;
            }
            self.connect_to(&cfg.id, true);
        }
    }

    fn handle_results_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        if key.code == KeyCode::Esc {
            self.editor.snap_to_cursor();
            self.focus = Focus::Editor;
            return;
        }
        if self.outcome.is_none() {
            self.focus = Focus::Editor;
            return;
        }
        let result_len = self.outcome.as_ref().map(|o| o.results.len()).unwrap_or(0);
        // Switch result tabs with [ and ].
        if result_len > 1 && !ctrl && !alt {
            match key.code {
                KeyCode::Char('[') => {
                    self.active_result = (self.active_result + result_len - 1) % result_len;
                    return;
                }
                KeyCode::Char(']') => {
                    self.active_result = (self.active_result + 1) % result_len;
                    return;
                }
                _ => {}
            }
        }
        let active = self.active_result.min(result_len.saturating_sub(1));
        let mut open_record = false;
        let mut copy_text: Option<(String, String)> = None;
        let mut type_into_editor = false;
        {
            let Some(res) = self.outcome.as_ref().and_then(|o| o.results.get(active)) else {
                return;
            };
            let tabular = res.is_tabular();
            let row_count = res.rows.len();
            let col_count = res.columns.len();
            if self.result_cursors.len() < result_len {
                self.result_cursors
                    .resize(result_len, GridCursor::default());
            }
            match key.code {
                KeyCode::Left if !ctrl && !alt && tabular && col_count > 0 => {
                    let cur = &mut self.result_cursors[active];
                    cur.col = cur.col.saturating_sub(1).min(col_count - 1);
                }
                KeyCode::Right if !ctrl && !alt && tabular && col_count > 0 => {
                    let cur = &mut self.result_cursors[active];
                    cur.col = (cur.col + 1).min(col_count - 1);
                }
                KeyCode::Up if !ctrl && !alt && tabular && row_count > 0 => {
                    let cur = &mut self.result_cursors[active];
                    cur.row = cur.row.saturating_sub(1).min(row_count - 1);
                }
                KeyCode::Down if !ctrl && !alt && tabular && row_count > 0 => {
                    let cur = &mut self.result_cursors[active];
                    cur.row = (cur.row + 1).min(row_count - 1);
                }
                KeyCode::PageUp if tabular && row_count > 0 => {
                    let n = self.results_page_rows.max(1);
                    let cur = &mut self.result_cursors[active];
                    cur.row = cur.row.saturating_sub(n);
                }
                KeyCode::PageDown if tabular && row_count > 0 => {
                    let n = self.results_page_rows.max(1);
                    let cur = &mut self.result_cursors[active];
                    cur.row = (cur.row + n).min(row_count - 1);
                }
                KeyCode::Home if tabular => {
                    let cur = &mut self.result_cursors[active];
                    if ctrl {
                        cur.row = 0;
                        cur.col = 0;
                    } else {
                        cur.col = 0;
                    }
                }
                KeyCode::End if tabular => {
                    let cur = &mut self.result_cursors[active];
                    if ctrl {
                        cur.row = row_count.saturating_sub(1);
                        cur.col = col_count.saturating_sub(1);
                    } else {
                        cur.col = col_count.saturating_sub(1);
                    }
                }
                KeyCode::Enter if !ctrl && !alt && tabular => {
                    open_record = true;
                }
                KeyCode::Char('y') if !ctrl && !alt && tabular => {
                    let cur = self.result_cursors.get(active).copied().unwrap_or_default();
                    if let Some(cell) = res.rows.get(cur.row).and_then(|r| r.get(cur.col)) {
                        let col = res
                            .columns
                            .get(cur.col)
                            .cloned()
                            .unwrap_or_else(|| "value".into());
                        copy_text = Some((cell.raw().to_string(), format!("Cell ({col})")));
                    }
                }
                KeyCode::Char('Y') if !ctrl && !alt && tabular => {
                    let cur = self.result_cursors.get(active).copied().unwrap_or_default();
                    if let Some(row) = res.rows.get(cur.row) {
                        let tsv = row.iter().map(|c| c.raw()).collect::<Vec<_>>().join("\t");
                        copy_text = Some((tsv, format!("Row {}", cur.row + 1)));
                    }
                }
                KeyCode::Char(_) if !(ctrl && !alt) => {
                    // Includes AltGr (Ctrl+Alt+char) composed characters.
                    type_into_editor = true;
                }
                KeyCode::Backspace | KeyCode::Delete if !ctrl && !alt => {
                    type_into_editor = true;
                }
                _ => {}
            }
        }
        if open_record {
            self.open_record_from_results();
        } else if let Some((text, what)) = copy_text {
            self.request_copy(text, &what);
        } else if type_into_editor {
            self.focus = Focus::Editor;
            self.editor.handle_key(&key);
        }
    }

    fn handle_data_grid_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        if self.data_tabs.is_empty() {
            return;
        }
        if ctrl && !alt {
            match key.code {
                KeyCode::Left => {
                    self.switch_data_tab(-1);
                    return;
                }
                KeyCode::Right => {
                    self.switch_data_tab(1);
                    return;
                }
                KeyCode::Home => {
                    let tab = &mut self.data_tabs[self.active_data_tab];
                    tab.cursor.row = 0;
                    tab.cursor.col = 0;
                    return;
                }
                KeyCode::End => {
                    let tab = &mut self.data_tabs[self.active_data_tab];
                    tab.cursor.row = tab.rows.len().saturating_sub(1);
                    tab.cursor.col = tab.columns.len().saturating_sub(1);
                    return;
                }
                _ => {}
            }
        }
        let tab = &mut self.data_tabs[self.active_data_tab];
        let rows = tab.rows.len();
        let cols = tab.columns.len();
        match key.code {
            KeyCode::Esc => {
                // Leave table browser and return to the SQL editor.
                self.nav = NavTab::Query;
                self.editor.snap_to_cursor();
                self.focus = Focus::Editor;
            }
            KeyCode::Left | KeyCode::Char('h') if !alt && cols > 0 => {
                tab.cursor.col = tab.cursor.col.saturating_sub(1).min(cols - 1);
            }
            KeyCode::Right | KeyCode::Char('l') if !alt && cols > 0 => {
                tab.cursor.col = (tab.cursor.col + 1).min(cols - 1);
            }
            KeyCode::Up | KeyCode::Char('k') if !alt && rows > 0 => {
                tab.cursor.row = tab.cursor.row.saturating_sub(1).min(rows - 1);
            }
            KeyCode::Down | KeyCode::Char('j') if !alt && rows > 0 => {
                tab.cursor.row = (tab.cursor.row + 1).min(rows - 1);
            }
            KeyCode::PageUp if rows > 0 => {
                let n = tab.viewport_rows.max(1);
                tab.cursor.row = tab.cursor.row.saturating_sub(n);
            }
            KeyCode::PageDown if rows > 0 => {
                let n = tab.viewport_rows.max(1);
                tab.cursor.row = (tab.cursor.row + n).min(rows - 1);
            }
            KeyCode::Home if cols > 0 => tab.cursor.col = 0,
            KeyCode::End if cols > 0 => tab.cursor.col = cols - 1,
            KeyCode::Char('g') if !ctrl && !alt && rows > 0 => {
                tab.cursor.row = 0;
            }
            KeyCode::Char('G') if !ctrl && !alt && rows > 0 => {
                tab.cursor.row = rows - 1;
            }
            KeyCode::Char('f') | KeyCode::Char('/') if !ctrl && !alt => {
                self.focus = Focus::DataFilter;
            }
            KeyCode::Char('r') if !ctrl && !alt => {
                self.reload_active_data();
            }
            KeyCode::Char('s') if !ctrl && !alt => {
                let col = tab.cursor.col;
                self.cycle_data_sort(col);
            }
            KeyCode::Char('[') if !ctrl && !alt => {
                self.goto_data_page(-1);
            }
            KeyCode::Char(']') if !ctrl && !alt => {
                self.goto_data_page(1);
            }
            KeyCode::Enter | KeyCode::Char('e') if !ctrl && !alt => {
                self.start_cell_edit();
            }
            KeyCode::Char('o') if !ctrl && !alt => {
                self.open_record_from_data();
            }
            KeyCode::Char('y') if !ctrl && !alt => {
                if let Some(cell) = tab
                    .rows
                    .get(tab.cursor.row)
                    .and_then(|r| r.get(tab.cursor.col))
                {
                    let col = tab
                        .columns
                        .get(tab.cursor.col)
                        .cloned()
                        .unwrap_or_else(|| "value".into());
                    let text = cell.raw().to_string();
                    self.request_copy(text, &format!("Cell ({col})"));
                }
            }
            KeyCode::Char('Y') if !ctrl && !alt => {
                if let Some(row) = tab.rows.get(tab.cursor.row) {
                    let tsv = row.iter().map(|c| c.raw()).collect::<Vec<_>>().join("\t");
                    let n = tab.page * tab.page_size as u64 + tab.cursor.row as u64 + 1;
                    self.request_copy(tsv, &format!("Row {n}"));
                }
            }
            _ => {
                let _ = shift;
            }
        }
    }

    fn handle_data_filter_key(&mut self, key: KeyEvent) {
        if self.data_tabs.is_empty() {
            self.focus = Focus::DataGrid;
            return;
        }
        match key.code {
            KeyCode::Enter => {
                self.apply_data_filter();
                return;
            }
            KeyCode::Esc => {
                self.cancel_filter_edit();
                return;
            }
            KeyCode::Tab => {
                self.apply_data_filter();
                return;
            }
            _ => {}
        }
        let idx = self.active_data_tab.min(self.data_tabs.len() - 1);
        if self.data_tabs[idx].filter_input.handle_edit_key(&key) {
            // Editing the filter clears a stale error indicator only when applied.
        }
    }

    fn handle_backups_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        if ctrl || alt {
            return;
        }
        let len = self.data.backup_jobs.len();
        let mut action: Option<&'static str> = None;
        match key.code {
            KeyCode::Up | KeyCode::Char('k') if len > 0 => {
                self.jobs_sel = self.jobs_sel.saturating_sub(1);
            }
            KeyCode::Down | KeyCode::Char('j') if len > 0 => {
                self.jobs_sel = (self.jobs_sel + 1).min(len - 1);
            }
            KeyCode::Home => self.jobs_sel = 0,
            KeyCode::End => self.jobs_sel = len.saturating_sub(1),
            KeyCode::Char('n') | KeyCode::Char('a') => action = Some("new"),
            KeyCode::Char('e') | KeyCode::Enter => action = Some("edit"),
            KeyCode::Char('r') => action = Some("run"),
            KeyCode::Char('p') | KeyCode::Char(' ') => action = Some("toggle"),
            KeyCode::Char('d') | KeyCode::Delete => action = Some("delete"),
            _ => {}
        }
        match action {
            Some("new") => self.open_new_backup_form(),
            Some("edit") => self.open_edit_selected_backup(),
            Some("run") => self.run_selected_job(),
            Some("toggle") => {
                if let Some(id) = self.selected_job().map(|j| j.id.clone()) {
                    self.toggle_backup_job(&id);
                }
            }
            Some("delete") => {
                if let Some(id) = self.selected_job().map(|j| j.id.clone()) {
                    self.confirm_delete_backup_job(&id);
                }
            }
            _ => {}
        }
    }

    fn handle_ai_prompt_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => {
                self.close_ai();
                return;
            }
            KeyCode::Enter if !key.modifiers.contains(KeyModifiers::ALT) => {
                self.run_ai(AiAction::Ask);
                return;
            }
            KeyCode::Up => {
                self.scroll_ai_output(-2);
                return;
            }
            KeyCode::Down => {
                self.scroll_ai_output(2);
                return;
            }
            KeyCode::PageUp => {
                self.scroll_ai_output(-8);
                return;
            }
            KeyCode::PageDown => {
                self.scroll_ai_output(8);
                return;
            }
            KeyCode::Home if ctrl => {
                self.scroll_ai_output(-(self.ai.max_scroll as i64) - 1);
                return;
            }
            KeyCode::End if ctrl => {
                self.scroll_ai_output(self.ai.max_scroll as i64 + 1);
                return;
            }
            _ => {}
        }
        self.ai.prompt.handle_edit_key(&key);
    }
}

// ---------------------------------------------------------------------------
// Overlay keys
// ---------------------------------------------------------------------------

impl App {
    fn handle_overlay_key(&mut self, key: KeyEvent) {
        enum Kind {
            Conn,
            Snippet,
            Backup,
            Settings,
            Confirm,
            Message,
            Palette,
            Help,
            Record,
            History,
            Context,
        }
        let kind = match self.overlay.as_ref() {
            Some(Overlay::ConnectionForm(_)) => Kind::Conn,
            Some(Overlay::SnippetForm(_)) => Kind::Snippet,
            Some(Overlay::BackupForm(_)) => Kind::Backup,
            Some(Overlay::Settings(_)) => Kind::Settings,
            Some(Overlay::Confirm(_)) => Kind::Confirm,
            Some(Overlay::Message(_)) => Kind::Message,
            Some(Overlay::Palette(_)) => Kind::Palette,
            Some(Overlay::Help(_)) => Kind::Help,
            Some(Overlay::Record(_)) => Kind::Record,
            Some(Overlay::History(_)) => Kind::History,
            Some(Overlay::Context(_)) => Kind::Context,
            None => return,
        };
        match kind {
            Kind::Conn => self.key_connection_form(key),
            Kind::Snippet => self.key_snippet_form(key),
            Kind::Backup => self.key_backup_form(key),
            Kind::Settings => self.key_settings_form(key),
            Kind::Confirm => self.key_confirm(key),
            Kind::Message => {
                if matches!(
                    key.code,
                    KeyCode::Enter | KeyCode::Esc | KeyCode::Char(' ') | KeyCode::Char('q')
                ) {
                    self.overlay = None;
                }
            }
            Kind::Palette => self.key_palette(key),
            Kind::Help => self.key_help(key),
            Kind::Record => self.key_record(key),
            Kind::History => self.key_history(key),
            Kind::Context => self.key_context(key),
        }
    }

    fn key_connection_form(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let mut action = 0u8; // 1 save, 2 cancel, 3 test
        if let Some(Overlay::ConnectionForm(f)) = self.overlay.as_mut() {
            let last = f.visible_fields().len().saturating_sub(1);
            let field = f.active_field();
            match key.code {
                KeyCode::Esc => action = 2,
                KeyCode::Tab | KeyCode::Down => f.cycle_field(1),
                KeyCode::BackTab | KeyCode::Up => f.cycle_field(-1),
                KeyCode::Enter => {
                    if ctrl || f.active >= last {
                        action = 1;
                    } else {
                        f.cycle_field(1);
                    }
                }
                KeyCode::Char(c) if ctrl && !alt && c.eq_ignore_ascii_case(&'s') => action = 1,
                KeyCode::Char(c) if ctrl && !alt && c.eq_ignore_ascii_case(&'t') => action = 3,
                _ => match field {
                    ConnField::Kind => {
                        if matches!(
                            key.code,
                            KeyCode::Left | KeyCode::Right | KeyCode::Char(' ')
                        ) && !ctrl
                            && !alt
                        {
                            let next = if f.kind == DbKind::Sqlite {
                                DbKind::Postgres
                            } else {
                                DbKind::Sqlite
                            };
                            f.set_kind(next);
                        }
                    }
                    ConnField::Ssl => {
                        if !ctrl && !alt {
                            match key.code {
                                KeyCode::Left => {
                                    f.ssl = f.ssl.prev();
                                    f.test_result = None;
                                }
                                KeyCode::Right | KeyCode::Char(' ') => {
                                    f.ssl = f.ssl.next();
                                    f.test_result = None;
                                }
                                _ => {}
                            }
                        }
                    }
                    _ => {
                        if let Some(inp) = f.active_input_mut()
                            && inp.handle_edit_key(&key)
                        {
                            f.error = None;
                            f.test_result = None;
                        }
                    }
                },
            }
        }
        match action {
            1 => self.save_connection_form(),
            2 => self.overlay = None,
            3 => self.start_connection_test(),
            _ => {}
        }
    }

    fn key_snippet_form(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let mut action = 0u8;
        if let Some(Overlay::SnippetForm(f)) = self.overlay.as_mut() {
            match key.code {
                KeyCode::Esc => action = 2,
                KeyCode::Enter => action = 1,
                KeyCode::Char(c) if ctrl && c.eq_ignore_ascii_case(&'s') => action = 1,
                _ => {
                    if f.name.handle_edit_key(&key) {
                        f.error = None;
                    }
                }
            }
        }
        match action {
            1 => self.save_snippet_form(),
            2 => self.overlay = None,
            _ => {}
        }
    }

    fn key_backup_form(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let mut action = 0u8; // 1 save, 2 cancel
        if let Some(Overlay::BackupForm(f)) = self.overlay.as_mut() {
            let last = f.visible_fields().len().saturating_sub(1);
            let field = f.active_field();
            match key.code {
                KeyCode::Esc => action = 2,
                KeyCode::Tab | KeyCode::Down => f.cycle_field(1),
                KeyCode::BackTab | KeyCode::Up => f.cycle_field(-1),
                KeyCode::Enter => {
                    if ctrl || f.active >= last {
                        action = 1;
                    } else {
                        f.cycle_field(1);
                    }
                }
                KeyCode::Char(c) if ctrl && !alt && c.eq_ignore_ascii_case(&'s') => action = 1,
                _ => match field {
                    BackupField::Connection => {
                        if !ctrl && !alt {
                            match key.code {
                                KeyCode::Left => f.cycle_connection(-1),
                                KeyCode::Right | KeyCode::Char(' ') => f.cycle_connection(1),
                                _ => {}
                            }
                        }
                    }
                    BackupField::ScheduleKind => {
                        if !ctrl && !alt {
                            match key.code {
                                KeyCode::Left => f.cycle_schedule_kind(false),
                                KeyCode::Right | KeyCode::Char(' ') => f.cycle_schedule_kind(true),
                                _ => {}
                            }
                        }
                    }
                    BackupField::Format => {
                        if !ctrl
                            && !alt
                            && matches!(
                                key.code,
                                KeyCode::Left | KeyCode::Right | KeyCode::Char(' ')
                            )
                        {
                            f.cycle_format();
                        }
                    }
                    BackupField::Enabled => {
                        if !ctrl
                            && !alt
                            && matches!(
                                key.code,
                                KeyCode::Left | KeyCode::Right | KeyCode::Char(' ')
                            )
                        {
                            f.enabled = !f.enabled;
                            f.error = None;
                        }
                    }
                    _ => {
                        if let Some(inp) = f.active_input_mut()
                            && inp.handle_edit_key(&key)
                        {
                            f.error = None;
                        }
                    }
                },
            }
        }
        match action {
            1 => self.save_backup_form(),
            2 => self.overlay = None,
            _ => {}
        }
    }

    fn key_settings_form(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let mut action = 0u8; // 1 save, 2 cancel
        if let Some(Overlay::Settings(f)) = self.overlay.as_mut() {
            let last = f.visible_fields().len().saturating_sub(1);
            let field = f.active_field();
            match key.code {
                KeyCode::Esc => action = 2,
                KeyCode::Tab | KeyCode::Down => f.cycle_field(1),
                KeyCode::BackTab | KeyCode::Up => f.cycle_field(-1),
                KeyCode::Enter => {
                    if ctrl || f.active >= last {
                        action = 1;
                    } else {
                        f.cycle_field(1);
                    }
                }
                KeyCode::Char(c) if ctrl && !alt && c.eq_ignore_ascii_case(&'s') => action = 1,
                _ => match field {
                    SettingsField::Tool => {
                        if !ctrl && !alt {
                            match key.code {
                                KeyCode::Left => f.cycle_tool(false),
                                KeyCode::Right | KeyCode::Char(' ') => f.cycle_tool(true),
                                _ => {}
                            }
                        }
                    }
                    SettingsField::PageSize => {
                        if !ctrl && !alt {
                            match key.code {
                                KeyCode::Left => f.cycle_page(false),
                                KeyCode::Right | KeyCode::Char(' ') => f.cycle_page(true),
                                _ => {}
                            }
                        }
                    }
                    fld if fld.is_toggle() => {
                        if !ctrl
                            && !alt
                            && matches!(
                                key.code,
                                KeyCode::Left | KeyCode::Right | KeyCode::Char(' ')
                            )
                        {
                            f.change_active(true);
                        }
                    }
                    _ => {
                        if let Some(inp) = f.active_input_mut()
                            && inp.handle_edit_key(&key)
                        {
                            f.error = None;
                        }
                    }
                },
            }
        }
        match action {
            1 => self.save_settings_form(),
            2 => self.overlay = None,
            _ => {}
        }
    }

    fn key_confirm(&mut self, key: KeyEvent) {
        let mut decision: Option<bool> = None;
        if let Some(Overlay::Confirm(d)) = self.overlay.as_mut() {
            match key.code {
                KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('N') => decision = Some(false),
                KeyCode::Char('y') | KeyCode::Char('Y') => decision = Some(true),
                KeyCode::Enter => decision = Some(d.confirm_selected),
                KeyCode::Left | KeyCode::Right | KeyCode::Tab | KeyCode::BackTab => {
                    d.confirm_selected = !d.confirm_selected;
                }
                _ => {}
            }
        }
        if let Some(confirmed) = decision {
            self.confirm_now(confirmed);
        }
    }

    fn confirm_now(&mut self, confirmed: bool) {
        let action = match self.overlay.as_ref() {
            Some(Overlay::Confirm(d)) if confirmed => Some(d.action.clone()),
            _ => None,
        };
        self.overlay = None;
        match action {
            Some(ConfirmAction::CreateSqliteDatabase) => self.confirm_create_sqlite(),
            Some(action) => self.execute_confirm(action),
            None => {
                // Cancelling the "create SQLite database" confirmation restores
                // the filled connection form untouched.
                if self.pending_connection_form.is_some() {
                    self.cancel_pending_connection();
                }
            }
        }
    }

    fn key_palette(&mut self, key: KeyEvent) {
        let mut close = false;
        let mut exec: Option<Command> = None;
        if let Some(Overlay::Palette(p)) = self.overlay.as_mut() {
            match key.code {
                KeyCode::Esc => close = true,
                KeyCode::Enter => exec = p.selected_item().map(|i| i.command.clone()),
                KeyCode::Up => p.move_selection(-1, 10),
                KeyCode::Down => p.move_selection(1, 10),
                KeyCode::PageUp => p.move_selection(-8, 10),
                KeyCode::PageDown => p.move_selection(8, 10),
                KeyCode::Tab => {}
                _ => {
                    if p.input.handle_edit_key(&key) {
                        p.refresh();
                    }
                }
            }
        }
        if close {
            self.overlay = None;
        } else if let Some(cmd) = exec {
            self.overlay = None;
            self.execute_command(cmd);
        }
    }

    fn key_help(&mut self, key: KeyEvent) {
        let mut close = false;
        if let Some(Overlay::Help(h)) = self.overlay.as_mut() {
            let max = h.max_scroll as i64;
            match key.code {
                KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q') | KeyCode::F(1) => close = true,
                KeyCode::Up | KeyCode::Char('k') => {
                    h.scroll = h.scroll.saturating_sub(1).min(h.max_scroll);
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    h.scroll = (h.scroll + 1).min(h.max_scroll);
                }
                KeyCode::PageUp => {
                    h.scroll = h.scroll.saturating_sub(8).min(h.max_scroll);
                }
                KeyCode::PageDown | KeyCode::Char(' ') => {
                    h.scroll = (h.scroll + 8).min(h.max_scroll);
                }
                KeyCode::Home => h.scroll = 0,
                KeyCode::End => h.scroll = max as usize,
                _ => {}
            }
        }
        if close {
            self.overlay = None;
        }
    }

    fn key_record(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let mut close = false;
        let mut copy: Option<(String, String)> = None;
        if let Some(Overlay::Record(m)) = self.overlay.as_mut() {
            let fields = m.columns.len() as isize;
            match key.code {
                KeyCode::Esc => close = true,
                KeyCode::Up | KeyCode::Char('k') if !ctrl => m.move_selection(-1),
                KeyCode::Down | KeyCode::Char('j') if !ctrl => m.move_selection(1),
                KeyCode::PageUp => m.move_selection(-5),
                KeyCode::PageDown => m.move_selection(5),
                KeyCode::Home => m.move_selection(-fields),
                KeyCode::End => m.move_selection(fields),
                KeyCode::Char('y') if !ctrl => {
                    if let Some(cell) = m.selected_cell() {
                        let col = m
                            .columns
                            .get(m.selected)
                            .cloned()
                            .unwrap_or_else(|| "value".into());
                        copy = Some((cell.raw().to_string(), format!("Cell ({col})")));
                    }
                }
                KeyCode::Char('Y') => {
                    copy = Some((m.row_tsv(), "Row (TSV)".to_string()));
                }
                _ => {}
            }
        }
        if close {
            self.overlay = None;
        } else if let Some((text, what)) = copy {
            self.request_copy(text, &what);
        }
    }

    fn key_history(&mut self, key: KeyEvent) {
        let mut close = false;
        let mut load: Option<String> = None;
        if let Some(Overlay::History(h)) = self.overlay.as_mut() {
            let len = h.filtered.len() as isize;
            match key.code {
                KeyCode::Esc => close = true,
                KeyCode::Enter => load = h.selected_item().map(|e| e.sql.clone()),
                KeyCode::Up => h.move_selection(-1, 10),
                KeyCode::Down => h.move_selection(1, 10),
                KeyCode::PageUp => h.move_selection(-8, 10),
                KeyCode::PageDown => h.move_selection(8, 10),
                KeyCode::Home => h.move_selection(-len, 10),
                KeyCode::End => h.move_selection(len, 10),
                _ => {
                    if h.filter.handle_edit_key(&key) {
                        h.refresh();
                    }
                }
            }
        }
        if close {
            self.overlay = None;
        } else if let Some(sql) = load {
            self.load_history_entry(&sql);
        }
    }

    fn key_context(&mut self, key: KeyEvent) {
        let mut close = false;
        let mut exec: Option<Command> = None;
        if let Some(Overlay::Context(m)) = self.overlay.as_mut() {
            match key.code {
                KeyCode::Esc | KeyCode::Char('q') => close = true,
                KeyCode::Up | KeyCode::Char('k') => m.move_selection(-1),
                KeyCode::Down | KeyCode::Char('j') => m.move_selection(1),
                KeyCode::Enter => {
                    exec = m.selected_command();
                    if exec.is_none() {
                        // Disabled items do not execute; keep the menu open.
                    }
                }
                _ => {}
            }
        }
        if close {
            self.overlay = None;
        } else if let Some(cmd) = exec {
            self.execute_command(cmd);
        }
    }

    fn handle_overlay_hit(&mut self, hit: Hit, double: bool) {
        match hit {
            Hit::FormField(i) => {
                if let Some(Overlay::ConnectionForm(f)) = self.overlay.as_mut() {
                    let len = f.visible_fields().len();
                    f.active = i.min(len.saturating_sub(1));
                } else if let Some(Overlay::BackupForm(f)) = self.overlay.as_mut() {
                    let len = f.visible_fields().len();
                    f.active = i.min(len.saturating_sub(1));
                } else if let Some(Overlay::Settings(f)) = self.overlay.as_mut() {
                    let len = f.visible_fields().len();
                    f.active = i.min(len.saturating_sub(1));
                }
            }
            Hit::SettingsToggle(idx) => {
                if let Some(Overlay::Settings(f)) = self.overlay.as_mut() {
                    let len = f.visible_fields().len();
                    f.active = idx.min(len.saturating_sub(1));
                    f.change_active(true);
                    f.error = None;
                }
            }
            Hit::SettingsTool(kind) => {
                if let Some(Overlay::Settings(f)) = self.overlay.as_mut() {
                    f.set_active_field(SettingsField::Tool);
                    f.select_tool(kind);
                }
            }
            Hit::SettingsPage(idx) => {
                if let Some(Overlay::Settings(f)) = self.overlay.as_mut() {
                    f.set_active_field(SettingsField::PageSize);
                    if idx < crate::forms::PAGE_SIZE_OPTIONS.len() {
                        f.page_idx = idx;
                        f.error = None;
                    }
                }
            }
            Hit::FormConnKind(kind) => {
                if let Some(Overlay::ConnectionForm(f)) = self.overlay.as_mut() {
                    f.set_kind(kind);
                }
            }
            Hit::FormConnSsl(mode) => {
                if let Some(Overlay::ConnectionForm(f)) = self.overlay.as_mut() {
                    f.ssl = mode;
                    f.test_result = None;
                    f.error = None;
                }
            }
            Hit::FormTest => self.start_connection_test(),
            Hit::FormSave => {
                enum Save {
                    None,
                    Conn,
                    Snippet,
                    Backup,
                    Settings,
                }
                let which = match self.overlay.as_ref() {
                    Some(Overlay::ConnectionForm(_)) => Save::Conn,
                    Some(Overlay::SnippetForm(_)) => Save::Snippet,
                    Some(Overlay::BackupForm(_)) => Save::Backup,
                    Some(Overlay::Settings(_)) => Save::Settings,
                    _ => Save::None,
                };
                match which {
                    Save::Conn => self.save_connection_form(),
                    Save::Snippet => self.save_snippet_form(),
                    Save::Backup => self.save_backup_form(),
                    Save::Settings => self.save_settings_form(),
                    Save::None => {}
                }
            }
            Hit::FormCancel => self.overlay = None,
            Hit::FormScheduleKind(kind) => {
                if let Some(Overlay::BackupForm(f)) = self.overlay.as_mut() {
                    f.schedule_kind = kind;
                    f.error = None;
                    let len = f.visible_fields().len();
                    f.active = f.active.min(len.saturating_sub(1));
                }
            }
            Hit::FormFormat(fmt) => {
                if let Some(Overlay::BackupForm(f)) = self.overlay.as_mut() {
                    f.format = fmt;
                    f.error = None;
                }
            }
            Hit::FormEnabled(v) => {
                if let Some(Overlay::BackupForm(f)) = self.overlay.as_mut() {
                    f.enabled = v;
                    f.error = None;
                }
            }
            Hit::FormConnPrev => {
                if let Some(Overlay::BackupForm(f)) = self.overlay.as_mut() {
                    f.cycle_connection(-1);
                }
            }
            Hit::FormConnNext => {
                if let Some(Overlay::BackupForm(f)) = self.overlay.as_mut() {
                    f.cycle_connection(1);
                }
            }
            Hit::PaletteItem(idx) => {
                let cmd = if let Some(Overlay::Palette(p)) = self.overlay.as_mut() {
                    if idx < p.filtered.len() {
                        p.selected = idx;
                        p.selected_item().map(|i| i.command.clone())
                    } else {
                        None
                    }
                } else {
                    None
                };
                if let Some(cmd) = cmd {
                    self.overlay = None;
                    self.execute_command(cmd);
                }
            }
            Hit::ContextItem(idx) => {
                let cmd = if let Some(Overlay::Context(m)) = self.overlay.as_mut() {
                    if let Some(item) = m.items.get(idx) {
                        if item.enabled {
                            m.selected = idx;
                            item.command.clone()
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                } else {
                    None
                };
                if let Some(cmd) = cmd {
                    self.overlay = None;
                    self.execute_command(cmd);
                }
            }
            Hit::ConfirmYes => self.confirm_now(true),
            Hit::ConfirmNo => self.confirm_now(false),
            Hit::MessageOk => self.overlay = None,
            Hit::RecordField(col) => {
                if let Some(Overlay::Record(m)) = self.overlay.as_mut() {
                    m.selected = col.min(m.columns.len().saturating_sub(1));
                }
            }
            Hit::HistoryItem(idx) => {
                let sql = if let Some(Overlay::History(h)) = self.overlay.as_mut() {
                    if idx < h.filtered.len() {
                        h.selected = idx;
                        if double {
                            h.entry_at_filtered(idx).map(|e| e.sql.clone())
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                } else {
                    None
                };
                if let Some(sql) = sql {
                    self.load_history_entry(&sql);
                }
            }
            _ => {}
        }
    }
}

// ---------------------------------------------------------------------------
// Mouse + paste
// ---------------------------------------------------------------------------

fn in_rect(r: Rect, x: u16, y: u16) -> bool {
    r.width > 0
        && r.height > 0
        && x >= r.x
        && x < r.x.saturating_add(r.width)
        && y >= r.y
        && y < r.y.saturating_add(r.height)
}

impl App {
    fn hit_at(&self, x: u16, y: u16) -> Option<Hit> {
        self.hits
            .iter()
            .rev()
            .find(|zone| in_rect(zone.rect, x, y))
            .map(|zone| zone.hit.clone())
    }

    pub fn handle_mouse(&mut self, mouse: MouseEvent) {
        self.mouse_pos = Some((mouse.column, mouse.row));
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                self.on_left_click(mouse.column, mouse.row, mouse.modifiers)
            }
            MouseEventKind::Down(MouseButton::Right) => {
                self.on_right_click(mouse.column, mouse.row)
            }
            MouseEventKind::Drag(MouseButton::Left) => self.on_drag(mouse.column, mouse.row),
            MouseEventKind::Up(MouseButton::Left) => {
                self.dragging = DragKind::None;
            }
            MouseEventKind::ScrollUp => self.on_scroll(mouse.column, mouse.row, -1),
            MouseEventKind::ScrollDown => self.on_scroll(mouse.column, mouse.row, 1),
            _ => {}
        }
    }

    fn on_left_click(&mut self, x: u16, y: u16, modifiers: KeyModifiers) {
        if self.locked.is_some() {
            self.last_click = None;
            self.last_editor_click = None;
            match self.hit_at(x, y) {
                Some(Hit::LockField(i)) => {
                    if let Some(locked) = self.locked.as_mut() {
                        match locked {
                            LockedUi::Setup { active, error, .. } => {
                                *active = i.min(1);
                                *error = None;
                            }
                            LockedUi::Unlock { error, .. } => {
                                *error = None;
                            }
                        }
                    }
                }
                Some(Hit::LockSubmit) => self.submit_locked(),
                _ => {}
            }
            return;
        }
        if self.overlay.is_some() {
            self.last_editor_click = None;
            let inside = self.layout.modal.is_some_and(|r| in_rect(r, x, y));
            if !inside {
                let transient = matches!(
                    self.overlay,
                    Some(Overlay::Context(_))
                        | Some(Overlay::Palette(_))
                        | Some(Overlay::Help(_))
                        | Some(Overlay::History(_))
                        | Some(Overlay::Record(_))
                        | Some(Overlay::Message(_))
                );
                if transient {
                    self.overlay = None;
                }
                self.last_click = None;
                return;
            }
            let Some(hit) = self.hit_at(x, y) else {
                self.last_click = None;
                return;
            };
            let now = Instant::now();
            let double = if matches!(hit, Hit::HistoryItem(_)) {
                let d = self.last_click.as_ref().is_some_and(|(t, h)| {
                    *h == hit && now.duration_since(*t) <= Duration::from_millis(400)
                });
                self.last_click = if d { None } else { Some((now, hit.clone())) };
                d
            } else {
                self.last_click = None;
                false
            };
            self.handle_overlay_hit(hit, double);
            return;
        }
        if !self.is_unlocked() {
            return;
        }
        let hit = self.hit_at(x, y);
        // Leaving an inline editor or an unapplied filter draft cancels it in
        // the very same click that activates the new target, so clicks always
        // do what they point at (never swallowed by a stale draft).
        let edit_bar_hit = matches!(
            hit,
            Some(Hit::CellEditSave | Hit::CellEditCancel | Hit::CellEditNull | Hit::CellEditFocus)
        );
        if self.focus == Focus::DataEdit && !edit_bar_hit {
            self.cancel_cell_edit();
        }
        if self.focus == Focus::DataFilter && !matches!(hit, Some(Hit::DataFilterField)) {
            self.cancel_filter_edit();
        }
        if let Some(hit) = hit {
            self.last_editor_click = None;
            let now = Instant::now();
            let doubleable = matches!(
                hit,
                Hit::ResultCell { .. } | Hit::DataCell { .. } | Hit::JobRow(_)
            );
            let double = doubleable
                && self.last_click.as_ref().is_some_and(|(t, h)| {
                    *h == hit && now.duration_since(*t) <= Duration::from_millis(400)
                });
            if doubleable {
                self.last_click = if double {
                    None
                } else {
                    Some((now, hit.clone()))
                };
            } else {
                self.last_click = None;
            }
            self.handle_main_hit(hit, x, y, double);
            return;
        }
        self.last_click = None;
        // Background click: focus whichever workspace region owns the point
        // without disturbing any selection.
        self.focus_from_background_click(x, y, modifiers);
    }

    /// Route a click that did not land on an explicit hit zone to the region
    /// under the pointer: editor text/gutter/panel, results, data grid,
    /// backups, sidebar sections or the AI drawer.
    fn focus_from_background_click(&mut self, x: u16, y: u16, modifiers: KeyModifiers) {
        // The AI drawer may overlay the workspace on narrow terminals, so it
        // must win over the panels underneath before their fallbacks run.
        if self.ai.open && self.layout.ai.is_some_and(|r| in_rect(r, x, y)) {
            self.last_editor_click = None;
            self.focus = Focus::AiPrompt;
            return;
        }
        if self.nav == NavTab::Query {
            if let Some(rect) = self.layout.editor_text
                && in_rect(rect, x, y)
            {
                self.click_editor_text(x, y, modifiers);
                return;
            }
            if let Some(rect) = self.layout.editor_gutter
                && in_rect(rect, x, y)
            {
                self.last_editor_click = None;
                self.focus = Focus::Editor;
                let rel_row = (y - rect.y) as usize;
                let row = self.editor.scroll_row + rel_row;
                if row < self.editor.lines.len() {
                    self.editor.set_cursor_from_mouse(row, 0, false);
                }
                return;
            }
            if self.layout.editor_panel.is_some_and(|r| in_rect(r, x, y))
                || self.layout.query_toolbar.is_some_and(|r| in_rect(r, x, y))
            {
                self.last_editor_click = None;
                self.editor.snap_to_cursor();
                self.focus = Focus::Editor;
                return;
            }
            if self.layout.results.is_some_and(|r| in_rect(r, x, y)) {
                self.last_editor_click = None;
                self.focus = if self.outcome.is_some() {
                    Focus::Results
                } else {
                    Focus::Editor
                };
                return;
            }
        }
        if self.nav == NavTab::Data && self.layout.data_panel.is_some_and(|r| in_rect(r, x, y)) {
            self.last_editor_click = None;
            if !self.data_tabs.is_empty() {
                self.focus = Focus::DataGrid;
            }
            return;
        }
        if self.nav == NavTab::Backups && self.layout.jobs_panel.is_some_and(|r| in_rect(r, x, y)) {
            self.last_editor_click = None;
            self.focus = Focus::Backups;
            return;
        }
        if in_rect(self.layout.sidebar, x, y) {
            self.last_editor_click = None;
            let lower = self.layout.sidebar_lower.is_some_and(|r| in_rect(r, x, y));
            if self.focus != Focus::Sidebar {
                self.sync_sidebar_selections();
            }
            self.focus = Focus::Sidebar;
            self.sidebar_section = if lower {
                SidebarSection::Lower
            } else {
                SidebarSection::Connections
            };
            return;
        }
        self.last_editor_click = None;
    }

    /// Editor text clicks: single click places the cursor, double-click selects
    /// the word, triple-click selects the line; Shift extends the selection.
    fn click_editor_text(&mut self, x: u16, y: u16, modifiers: KeyModifiers) {
        let Some(rect) = self.layout.editor_text else {
            return;
        };
        let rel_row = (y - rect.y) as usize;
        let rel_x = (x - rect.x) as usize;
        let row = self.editor.scroll_row + rel_row;
        if row >= self.editor.lines.len() {
            self.last_editor_click = None;
            self.focus = Focus::Editor;
            return;
        }
        self.focus = Focus::Editor;
        self.dragging = DragKind::Editor;
        if modifiers.contains(KeyModifiers::SHIFT) {
            self.last_editor_click = None;
            self.editor.set_cursor_from_mouse(row, rel_x, true);
            return;
        }
        let now = Instant::now();
        let streak = match self.last_editor_click {
            Some((t, r, c, n))
                if r == row
                    && c == rel_x
                    && now.duration_since(t) <= Duration::from_millis(400) =>
            {
                n.saturating_add(1).min(3)
            }
            _ => 1,
        };
        self.last_editor_click = Some((now, row, rel_x, streak));
        match streak {
            2 => self.editor.select_word_at(row, rel_x),
            3 => self.editor.select_line_at(row),
            _ => self.editor.begin_mouse_selection(row, rel_x),
        }
    }

    fn on_drag(&mut self, x: u16, y: u16) {
        if self.dragging != DragKind::Editor
            || self.locked.is_some()
            || self.overlay.is_some()
            || self.nav != NavTab::Query
        {
            return;
        }
        let Some(rect) = self.layout.editor_text else {
            return;
        };
        if rect.width == 0 || rect.height == 0 {
            return;
        }
        let cx = x.clamp(rect.x, rect.x + rect.width - 1);
        let cy = y.clamp(rect.y, rect.y + rect.height - 1);
        let rel_row = (cy - rect.y) as usize;
        let rel_x = (cx - rect.x) as usize;
        let row = (self.editor.scroll_row + rel_row).min(self.editor.lines.len().saturating_sub(1));
        self.last_editor_click = None;
        self.focus = Focus::Editor;
        self.editor.set_cursor_from_mouse(row, rel_x, true);
    }

    fn on_right_click(&mut self, x: u16, y: u16) {
        if self.locked.is_some() {
            return;
        }
        if self.overlay.is_some() {
            if matches!(self.overlay, Some(Overlay::Context(_)))
                && !self.layout.modal.is_some_and(|r| in_rect(r, x, y))
            {
                self.overlay = None;
            }
            return;
        }
        if !self.is_unlocked() {
            return;
        }
        if self.focus == Focus::DataEdit {
            self.cancel_cell_edit();
        }
        if self.focus == Focus::DataFilter {
            self.cancel_filter_edit();
        }
        let Some(hit) = self.hit_at(x, y) else {
            return;
        };
        match hit {
            Hit::Connection(id) => {
                if let Some(pos) = self.data.connections.iter().position(|c| c.id == id) {
                    self.sidebar_conn_sel = pos;
                    self.sidebar_section = SidebarSection::Connections;
                    self.focus = Focus::Sidebar;
                }
                let is_active = self.active_conn.as_deref() == Some(id.as_str());
                let items =
                    crate::forms::connection_menu(&id, is_active, &self.data.connections, false);
                self.overlay = Some(Overlay::Context(ContextMenu::new(x, y, items)));
            }
            Hit::Snippet(id) => {
                if let Some(pos) = self.data.snippets.iter().position(|s| s.id == id) {
                    self.sidebar_saved_sel = pos;
                    self.sidebar_tab = SidebarTab::Saved;
                    self.sidebar_section = SidebarSection::Lower;
                    self.focus = Focus::Sidebar;
                }
                let items = vec![
                    ContextItem::new("Open snippet", "↵", Command::OpenSnippet(id.clone())),
                    ContextItem::new("Delete snippet…", "d", Command::DeleteSnippet(id)),
                ];
                self.overlay = Some(Overlay::Context(ContextMenu::new(x, y, items)));
            }
            Hit::Table(key) => {
                if let Some(schema) = self.schema.as_ref()
                    && let Some(pos) = schema.tables.iter().position(|t| t.key() == key)
                {
                    self.sidebar_obj_sel = pos;
                    self.sidebar_tab = SidebarTab::Objects;
                    self.sidebar_section = SidebarSection::Lower;
                    self.focus = Focus::Sidebar;
                }
                let items = vec![ContextItem::new(
                    "Browse rows",
                    "↵",
                    Command::BrowseTable(key),
                )];
                self.overlay = Some(Overlay::Context(ContextMenu::new(x, y, items)));
            }
            Hit::JobRow(i) => {
                if i < self.data.backup_jobs.len() {
                    self.jobs_sel = i;
                    self.nav = NavTab::Backups;
                    self.focus = Focus::Backups;
                    let job = self.data.backup_jobs[i].clone();
                    let running = self.running_jobs.contains(&job.id);
                    let items = crate::forms::job_menu(&job, running);
                    self.overlay = Some(Overlay::Context(ContextMenu::new(x, y, items)));
                }
            }
            Hit::HeaderConnection => self.open_header_connection_menu(x, y),
            Hit::DataCell { row, col } => {
                if self.data_tabs.is_empty() {
                    return;
                }
                self.active_data_tab = self.active_data_tab.min(self.data_tabs.len() - 1);
                if let Some(tab) = self.data_tabs.get_mut(self.active_data_tab) {
                    tab.cursor.row = row;
                    tab.cursor.col = col;
                }
                self.nav = NavTab::Data;
                self.focus = Focus::DataGrid;
                let items = vec![
                    ContextItem::new("Edit cell…", "Enter", Command::EditDataCell),
                    ContextItem::new("Row details", "o", Command::ShowDataRow),
                    ContextItem::new("Copy cell", "y", Command::CopyDataCell),
                    ContextItem::new("Copy row", "Y", Command::CopyDataRow),
                ];
                self.overlay = Some(Overlay::Context(ContextMenu::new(x, y, items)));
            }
            Hit::DataTab(id) => {
                if let Some(pos) = self.data_tabs.iter().position(|t| t.id == id) {
                    self.active_data_tab = pos;
                    self.focus = Focus::DataGrid;
                    let items = vec![ContextItem::new(
                        "Close tab",
                        "Ctrl+W",
                        Command::CloseDataTab,
                    )];
                    self.overlay = Some(Overlay::Context(ContextMenu::new(x, y, items)));
                }
            }
            _ => {}
        }
    }

    fn on_scroll(&mut self, x: u16, y: u16, dir: i32) {
        if self.locked.is_some() {
            return;
        }
        if self.overlay.is_some() {
            if !self.layout.modal.is_some_and(|r| in_rect(r, x, y)) {
                return;
            }
            if let Some(overlay) = self.overlay.as_mut() {
                match overlay {
                    Overlay::Help(h) => {
                        let s = h.scroll as i64 + dir as i64 * 3;
                        h.scroll = s.clamp(0, h.max_scroll as i64) as usize;
                    }
                    Overlay::Record(m) => m.move_selection(dir as isize),
                    Overlay::History(h) => h.move_selection(dir as isize, 10),
                    Overlay::Palette(p) => p.move_selection(dir as isize, 10),
                    Overlay::Context(m) => m.move_selection(dir as isize),
                    _ => {}
                }
            }
            return;
        }
        if !self.is_unlocked() {
            return;
        }
        if self.ai.open && self.layout.ai.is_some_and(|r| in_rect(r, x, y)) {
            self.scroll_ai_output(dir as i64 * 3);
            return;
        }
        if self.nav == NavTab::Query {
            let over_editor = self.layout.editor_text.is_some_and(|r| in_rect(r, x, y))
                || self.layout.editor_gutter.is_some_and(|r| in_rect(r, x, y));
            if over_editor {
                self.editor
                    .scroll_view(dir as i64 * 3, self.editor.page_rows);
                return;
            }
            if self.layout.results.is_some_and(|r| in_rect(r, x, y)) {
                self.scroll_results(dir as i64 * 3);
                return;
            }
        }
        if self.nav == NavTab::Data && self.layout.data_grid.is_some_and(|r| in_rect(r, x, y)) {
            self.scroll_data(dir as i64 * 3);
            return;
        }
        if self.layout.sidebar_conn.is_some_and(|r| in_rect(r, x, y)) {
            let len = self.data.connections.len();
            if len > 0 {
                self.sidebar_conn_sel =
                    (self.sidebar_conn_sel as i64 + dir as i64).clamp(0, len as i64 - 1) as usize;
            }
            return;
        }
        if self.layout.sidebar_lower.is_some_and(|r| in_rect(r, x, y)) {
            self.scroll_lower_selection(dir);
            return;
        }
        if self.nav == NavTab::Backups && self.layout.jobs_list.is_some_and(|r| in_rect(r, x, y)) {
            let len = self.data.backup_jobs.len();
            if len > 0 {
                self.jobs_sel =
                    (self.jobs_sel as i64 + dir as i64).clamp(0, len as i64 - 1) as usize;
            }
        }
    }

    fn scroll_lower_selection(&mut self, dir: i32) {
        match self.sidebar_tab {
            SidebarTab::Objects => {
                let len = self.schema.as_ref().map(|s| s.tables.len()).unwrap_or(0);
                if len > 0 {
                    self.sidebar_obj_sel = (self.sidebar_obj_sel as i64 + dir as i64)
                        .clamp(0, len as i64 - 1)
                        as usize;
                }
            }
            SidebarTab::Saved => {
                let len = self.data.snippets.len();
                if len > 0 {
                    self.sidebar_saved_sel = (self.sidebar_saved_sel as i64 + dir as i64)
                        .clamp(0, len as i64 - 1)
                        as usize;
                }
            }
        }
    }

    fn scroll_results(&mut self, delta: i64) {
        let Some(outcome) = self.outcome.as_ref() else {
            return;
        };
        let active = self
            .active_result
            .min(outcome.results.len().saturating_sub(1));
        let Some(res) = outcome.results.get(active) else {
            return;
        };
        if !res.is_tabular() || res.rows.is_empty() {
            return;
        }
        let len = outcome.results.len();
        if self.result_cursors.len() < len {
            self.result_cursors.resize(len, GridCursor::default());
        }
        let rows = res.rows.len() as i64;
        let cur = &mut self.result_cursors[active];
        cur.row = (cur.row as i64 + delta).clamp(0, rows - 1) as usize;
    }

    fn scroll_data(&mut self, delta: i64) {
        if self.focus == Focus::DataEdit || self.data_tabs.is_empty() {
            // Do not move the grid cursor underneath an open inline editor.
            return;
        }
        let idx = self.active_data_tab.min(self.data_tabs.len() - 1);
        let tab = &mut self.data_tabs[idx];
        if tab.rows.is_empty() {
            return;
        }
        let rows = tab.rows.len() as i64;
        tab.cursor.row = (tab.cursor.row as i64 + delta).clamp(0, rows - 1) as usize;
    }

    fn handle_main_hit(&mut self, hit: Hit, x: u16, y: u16, double: bool) {
        let edit_bar_hit = matches!(
            hit,
            Hit::CellEditSave | Hit::CellEditCancel | Hit::CellEditNull | Hit::CellEditFocus
        );
        if self.focus == Focus::DataEdit && !edit_bar_hit {
            // Clicking anywhere outside the edit bar is an explicit cancel of
            // the unsaved draft (never an implicit write).
            self.cancel_cell_edit();
        }
        if self.focus == Focus::DataFilter && !matches!(hit, Hit::DataFilterField) {
            // Leaving the filter field discards an unapplied draft so the
            // toolbar never shows text that is not actually filtering rows.
            self.cancel_filter_edit();
        }
        match hit {
            Hit::CellEditSave => self.commit_cell_edit(),
            Hit::CellEditCancel => self.cancel_cell_edit(),
            Hit::CellEditNull => {
                self.focus = Focus::DataEdit;
                self.toggle_cell_edit_null();
            }
            Hit::CellEditFocus => {
                if self.cell_edit.is_some() {
                    self.focus = Focus::DataEdit;
                }
            }
            Hit::Nav(tab) => self.switch_nav(tab),
            Hit::HeaderConnection => self.open_header_connection_menu(x, y),
            Hit::HeaderVault => self.open_vault_menu(x, y),
            Hit::HeaderAi => self.toggle_ai(),
            Hit::Connection(id) => {
                if self.focus != Focus::Sidebar {
                    self.sync_sidebar_selections();
                }
                if let Some(pos) = self.data.connections.iter().position(|c| c.id == id) {
                    self.sidebar_conn_sel = pos;
                }
                self.sidebar_section = SidebarSection::Connections;
                // Keep the sidebar focused after clicking a connection so
                // e / d / x / ↑↓ work immediately.
                self.focus = Focus::Sidebar;
                self.connect_to(&id, false);
            }
            Hit::NewConnection => self.open_new_connection_form(DbKind::Sqlite),
            Hit::SidebarTab(tab) => {
                if self.focus != Focus::Sidebar {
                    self.sync_sidebar_selections();
                }
                self.sidebar_tab = tab;
                self.sidebar_section = SidebarSection::Lower;
                // Clicking a sidebar tab also focuses the sidebar so ↑↓/Enter
                // navigate the list immediately.
                self.focus = Focus::Sidebar;
            }
            Hit::Table(key) => {
                if let Some(schema) = self.schema.as_ref()
                    && let Some(pos) = schema.tables.iter().position(|t| t.key() == key)
                {
                    self.sidebar_obj_sel = pos;
                    let table = schema.tables[pos].clone();
                    self.open_table(table);
                }
            }
            Hit::Snippet(id) => {
                if let Some(pos) = self.data.snippets.iter().position(|s| s.id == id) {
                    self.sidebar_saved_sel = pos;
                }
                self.load_snippet(&id);
            }
            Hit::RunQuery => {
                self.editor.snap_to_cursor();
                self.focus = Focus::Editor;
                self.run_query();
            }
            Hit::SaveSnippet => {
                self.editor.snap_to_cursor();
                self.focus = Focus::Editor;
                self.open_save_snippet();
            }
            Hit::ToggleAi => self.toggle_ai(),
            Hit::ClearEditor => self.clear_editor(),
            Hit::RefreshSchema => {
                self.editor.snap_to_cursor();
                self.focus = Focus::Editor;
                self.refresh_schema();
            }
            Hit::ResultTab(i) => {
                let len = self.outcome.as_ref().map(|o| o.results.len()).unwrap_or(0);
                if i < len {
                    self.active_result = i;
                    self.nav = NavTab::Query;
                    self.focus = Focus::Results;
                    self.ensure_result_cursors();
                }
            }
            Hit::ResultCell { tab, row, col } => {
                let len = self.outcome.as_ref().map(|o| o.results.len()).unwrap_or(0);
                if tab < len {
                    self.active_result = tab;
                    self.nav = NavTab::Query;
                    self.focus = Focus::Results;
                    self.ensure_result_cursors();
                    if let Some(cur) = self.result_cursors.get_mut(tab) {
                        cur.row = row;
                        cur.col = col;
                    }
                    if double {
                        self.open_record_from_results();
                    }
                }
            }
            Hit::DataTab(id) => {
                if let Some(pos) = self.data_tabs.iter().position(|t| t.id == id) {
                    self.active_data_tab = pos;
                    self.nav = NavTab::Data;
                    self.focus = Focus::DataGrid;
                }
            }
            Hit::DataTabClose(id) => self.close_data_tab_by_id(id),
            Hit::DataPrevPage => {
                self.focus = Focus::DataGrid;
                self.goto_data_page(-1);
            }
            Hit::DataNextPage => {
                self.focus = Focus::DataGrid;
                self.goto_data_page(1);
            }
            Hit::DataRefresh => {
                self.focus = Focus::DataGrid;
                self.reload_active_data();
            }
            Hit::DataFilterField => {
                if !self.data_tabs.is_empty() {
                    self.focus = Focus::DataFilter;
                }
            }
            Hit::DataClearFilter => {
                self.focus = Focus::DataGrid;
                self.clear_data_filter();
            }
            Hit::DataSort(col) => {
                self.focus = Focus::DataGrid;
                self.cycle_data_sort(col);
            }
            Hit::DataCell { row, col } => {
                if let Some(tab) = self.data_tabs.get_mut(self.active_data_tab) {
                    tab.cursor.row = row;
                    tab.cursor.col = col;
                }
                self.nav = NavTab::Data;
                self.focus = Focus::DataGrid;
                if double {
                    self.start_cell_edit();
                }
            }
            Hit::JobRow(i) => {
                if i < self.data.backup_jobs.len() {
                    self.jobs_sel = i;
                    self.nav = NavTab::Backups;
                    self.focus = Focus::Backups;
                    if double {
                        self.open_edit_selected_backup();
                    }
                }
            }
            Hit::JobNew => {
                self.focus = Focus::Backups;
                self.open_new_backup_form();
            }
            Hit::JobRun => {
                self.focus = Focus::Backups;
                self.run_selected_job();
            }
            Hit::JobEdit => {
                self.focus = Focus::Backups;
                self.open_edit_selected_backup();
            }
            Hit::JobToggle => {
                self.focus = Focus::Backups;
                if let Some(id) = self.selected_job().map(|j| j.id.clone()) {
                    self.toggle_backup_job(&id);
                }
            }
            Hit::JobDelete => {
                self.focus = Focus::Backups;
                if let Some(id) = self.selected_job().map(|j| j.id.clone()) {
                    self.confirm_delete_backup_job(&id);
                }
            }
            Hit::AiBlank => {
                self.focus = Focus::AiPrompt;
            }
            Hit::AiTool(kind) => {
                self.select_ai_tool(kind);
                self.focus = Focus::AiPrompt;
            }
            Hit::AiQuick(action) => {
                self.focus = Focus::AiPrompt;
                if action != AiAction::Ask {
                    self.run_ai(action);
                }
            }
            Hit::AiUseSql => self.use_ai_sql(),
            Hit::AiCancel => self.cancel_ai(),
            Hit::AiClear => self.clear_ai(),
            Hit::AiSend => {
                self.focus = Focus::AiPrompt;
                self.run_ai(AiAction::Ask);
            }
            Hit::AiPromptField => {
                self.focus = Focus::AiPrompt;
            }
            _ => {}
        }
    }

    fn ensure_result_cursors(&mut self) {
        let len = self.outcome.as_ref().map(|o| o.results.len()).unwrap_or(0);
        if self.result_cursors.len() < len {
            self.result_cursors.resize(len, GridCursor::default());
        }
        if len > 0 && self.active_result >= len {
            self.active_result = len - 1;
        }
        if let Some(res) = self
            .outcome
            .as_ref()
            .and_then(|o| o.results.get(self.active_result))
        {
            let rows = res.rows.len();
            let cols = res.columns.len();
            for cur in &mut self.result_cursors[..len] {
                cur.row = if rows == 0 { 0 } else { cur.row.min(rows - 1) };
                cur.col = if cols == 0 { 0 } else { cur.col.min(cols - 1) };
            }
        }
    }

    pub fn handle_paste(&mut self, text: &str) {
        if let Some(locked) = self.locked.as_mut() {
            match locked {
                LockedUi::Setup {
                    pw,
                    confirm,
                    active,
                    error,
                } => {
                    let input = if *active == 0 { pw } else { confirm };
                    input.insert_str(text);
                    *error = None;
                }
                LockedUi::Unlock { pw, error } => {
                    pw.insert_str(text);
                    *error = None;
                }
            }
            return;
        }
        if let Some(overlay) = self.overlay.as_mut() {
            match overlay {
                Overlay::ConnectionForm(f) => {
                    if let Some(input) = f.active_input_mut() {
                        input.insert_str(text);
                        f.error = None;
                        f.test_result = None;
                    }
                }
                Overlay::BackupForm(f) => {
                    if let Some(input) = f.active_input_mut() {
                        input.insert_str(text);
                        f.error = None;
                    }
                }
                Overlay::SnippetForm(f) => {
                    f.name.insert_str(text);
                    f.error = None;
                }
                Overlay::Settings(f) => {
                    if let Some(input) = f.active_input_mut() {
                        input.insert_str(text);
                        f.error = None;
                    }
                }
                Overlay::Palette(p) => {
                    p.input.insert_str(text);
                    p.refresh();
                }
                _ => {}
            }
            return;
        }
        if !self.is_unlocked() {
            return;
        }
        match self.focus {
            Focus::Editor | Focus::Results => {
                let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
                self.editor.insert_paste(&normalized);
                if self.focus == Focus::Results {
                    self.focus = Focus::Editor;
                }
            }
            Focus::DataEdit => {
                if let Some(edit) = self.cell_edit.as_mut() {
                    edit.set_null = false;
                    let flat = text.replace(['\r', '\n', '\t'], " ");
                    edit.input.insert_str(&flat);
                }
            }
            Focus::DataFilter => {
                if let Some(tab) = self.data_tabs.get_mut(self.active_data_tab) {
                    tab.filter_input.insert_str(text);
                }
            }
            Focus::AiPrompt => {
                self.ai.prompt.insert_str(text);
            }
            _ => {}
        }
    }
}
