//! Modal form/dialog state and validation. UI rendering lives in `ui::overlays`.

use crate::backup::next_run_after;
use crate::editor::Input;
use crate::vault::{
    BackupFormat, BackupJob, ConnectionConfig, DbKind, Schedule, Snippet, SslMode, expand_tilde,
    new_id,
};

// ---------------------------------------------------------------------------
// Commands (palette, context menus, shortcuts)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Command {
    NewConnection,
    EditActiveConnection,
    DeleteActiveConnection,
    EditConnection(String),
    DeleteConnection(String),
    Disconnect,
    Connect(String),
    SaveSnippet,
    OpenSnippet(String),
    DeleteSnippet(String),
    RunQuery,
    ClearEditor,
    RefreshSchema,
    ToggleAi,
    ExplainAi,
    OptimizeAi,
    FixAi,
    GoQuery,
    GoData,
    GoBackups,
    NewBackupJob,
    RunSelectedBackup,
    RunJob(String),
    EditJob(String),
    ToggleJob(String),
    DeleteJob(String),
    BrowseTable(String),
    OpenHistory,
    LockVault,
    Help,
    Quit,
    CloseDataTab,
    NextDataTab,
    PrevDataTab,
}

impl Command {
    pub fn short_label(&self) -> String {
        match self {
            Command::NewConnection => "New connection".into(),
            Command::EditActiveConnection => "Edit active connection".into(),
            Command::DeleteActiveConnection => "Delete active connection".into(),
            Command::EditConnection(id) => format!("Edit connection: {id}"),
            Command::DeleteConnection(id) => format!("Delete connection: {id}"),
            Command::Disconnect => "Disconnect".into(),
            Command::Connect(id) => format!("Connect: {id}"),
            Command::SaveSnippet => "Save SQL snippet".into(),
            Command::OpenSnippet(id) => format!("Open snippet: {id}"),
            Command::DeleteSnippet(id) => format!("Delete snippet: {id}"),
            Command::RunQuery => "Run query".into(),
            Command::ClearEditor => "Clear editor".into(),
            Command::RefreshSchema => "Refresh schema".into(),
            Command::ToggleAi => "Toggle AI assistant".into(),
            Command::ExplainAi => "AI: explain current SQL".into(),
            Command::OptimizeAi => "AI: optimize current SQL".into(),
            Command::FixAi => "AI: fix last error".into(),
            Command::GoQuery => "Go to Query".into(),
            Command::GoData => "Go to Data".into(),
            Command::GoBackups => "Go to Backups".into(),
            Command::NewBackupJob => "New backup job".into(),
            Command::RunSelectedBackup => "Run selected backup job".into(),
            Command::RunJob(id) => format!("Run backup job: {id}"),
            Command::EditJob(id) => format!("Edit backup job: {id}"),
            Command::ToggleJob(id) => format!("Pause/resume backup job: {id}"),
            Command::DeleteJob(id) => format!("Delete backup job: {id}"),
            Command::BrowseTable(key) => format!("Browse table: {key}"),
            Command::OpenHistory => "Query history".into(),
            Command::LockVault => "Lock vault".into(),
            Command::Help => "Help & shortcuts".into(),
            Command::Quit => "Quit pgrs".into(),
            Command::CloseDataTab => "Close data tab".into(),
            Command::NextDataTab => "Next data tab".into(),
            Command::PrevDataTab => "Previous data tab".into(),
        }
    }
}

// ---------------------------------------------------------------------------
// Command palette
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct PaletteItem {
    pub label: String,
    pub hint: String,
    pub category: &'static str,
    pub command: Command,
}

pub struct PaletteState {
    pub input: Input,
    pub items: Vec<PaletteItem>,
    pub filtered: Vec<usize>,
    pub selected: usize,
    pub scroll: usize,
}

impl PaletteState {
    pub fn new(items: Vec<PaletteItem>) -> Self {
        let mut state = Self {
            input: Input::new(false),
            items,
            filtered: Vec::new(),
            selected: 0,
            scroll: 0,
        };
        state.refresh();
        state
    }

    pub fn refresh(&mut self) {
        let query = self.input.value.trim().to_lowercase();
        let tokens: Vec<&str> = query.split_whitespace().collect();
        let mut matched: Vec<(u8, usize)> = Vec::new();
        for (idx, item) in self.items.iter().enumerate() {
            let label = item.label.to_lowercase();
            let hay = format!(
                "{} {} {} {}",
                label,
                item.category.to_lowercase(),
                item.hint.to_lowercase(),
                item.command.short_label().to_lowercase()
            );
            if !tokens.iter().all(|t| hay.contains(t)) {
                continue;
            }
            let score = if query.is_empty() || label.starts_with(&query) {
                0
            } else if label.contains(&query) {
                1
            } else {
                2
            };
            matched.push((score, idx));
        }
        matched.sort_by_key(|(score, idx)| (*score, *idx));
        self.filtered = matched.into_iter().map(|(_, i)| i).collect();
        self.selected = 0;
        self.scroll = 0;
    }

    pub fn move_selection(&mut self, delta: isize, visible: usize) {
        if self.filtered.is_empty() {
            self.selected = 0;
            self.scroll = 0;
            return;
        }
        let len = self.filtered.len();
        let cur = self.selected.min(len - 1) as isize;
        let next = (cur + delta).clamp(0, len as isize - 1) as usize;
        self.selected = next;
        let visible = visible.max(1);
        if self.selected < self.scroll {
            self.scroll = self.selected;
        } else if self.selected >= self.scroll + visible {
            self.scroll = self.selected + 1 - visible;
        }
    }

    pub fn selected_item(&self) -> Option<&PaletteItem> {
        self.filtered
            .get(self.selected)
            .and_then(|i| self.items.get(*i))
    }
}

// ---------------------------------------------------------------------------
// Confirm / message / context menu
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConfirmAction {
    DeleteConnection(String),
    DeleteSnippet(String),
    DeleteJob(String),
    Quit,
}

pub struct ConfirmDialog {
    pub title: String,
    pub message: String,
    pub confirm_label: String,
    pub danger: bool,
    pub action: ConfirmAction,
    /// `false` selects Cancel (the safe default), `true` selects Confirm.
    pub confirm_selected: bool,
}

impl ConfirmDialog {
    pub fn new(
        title: impl Into<String>,
        message: impl Into<String>,
        confirm_label: impl Into<String>,
        danger: bool,
        action: ConfirmAction,
    ) -> Self {
        Self {
            title: title.into(),
            message: message.into(),
            confirm_label: confirm_label.into(),
            danger,
            action,
            confirm_selected: false,
        }
    }
}

pub struct MessageDialog {
    pub title: String,
    pub message: String,
    pub is_error: bool,
}

impl MessageDialog {
    pub fn error(title: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            message: message.into(),
            is_error: true,
        }
    }

    pub fn info(title: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            message: message.into(),
            is_error: false,
        }
    }
}

#[derive(Clone, Debug)]
pub struct ContextItem {
    pub label: String,
    pub hint: String,
    pub command: Option<Command>,
    pub enabled: bool,
}

impl ContextItem {
    pub fn new(label: impl Into<String>, hint: impl Into<String>, command: Command) -> Self {
        Self {
            label: label.into(),
            hint: hint.into(),
            command: Some(command),
            enabled: true,
        }
    }

    pub fn disabled(label: impl Into<String>, hint: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            hint: hint.into(),
            command: None,
            enabled: false,
        }
    }
}

pub struct ContextMenu {
    pub x: u16,
    pub y: u16,
    pub items: Vec<ContextItem>,
    pub selected: usize,
}

impl ContextMenu {
    pub fn new(x: u16, y: u16, items: Vec<ContextItem>) -> Self {
        Self {
            x,
            y,
            items,
            selected: 0,
        }
    }

    pub fn move_selection(&mut self, delta: isize) {
        if self.items.is_empty() {
            return;
        }
        let len = self.items.len() as isize;
        let mut next = (self.selected as isize + delta).rem_euclid(len) as usize;
        // Skip disabled items when moving.
        for _ in 0..self.items.len() {
            if self.items[next].enabled {
                break;
            }
            next = (next + 1) % self.items.len();
        }
        if self.items[next].enabled {
            self.selected = next;
        }
    }

    pub fn selected_command(&self) -> Option<Command> {
        self.items.get(self.selected).and_then(|i| {
            if i.enabled {
                i.command.clone()
            } else {
                None
            }
        })
    }
}

// ---------------------------------------------------------------------------
// Connection form
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnField {
    Name,
    Kind,
    Path,
    Host,
    Port,
    Database,
    User,
    Password,
    Ssl,
}

pub struct ConnectionForm {
    pub editing_id: Option<String>,
    pub name: Input,
    pub kind: DbKind,
    pub path: Input,
    pub host: Input,
    pub port: Input,
    pub database: Input,
    pub user: Input,
    pub password: Input,
    pub ssl: SslMode,
    pub active: usize,
    pub error: Option<String>,
    pub testing: Option<u64>,
    pub test_result: Option<Result<String, String>>,
}

impl ConnectionForm {
    pub fn new(kind: DbKind) -> Self {
        Self {
            editing_id: None,
            name: Input::new(false),
            kind,
            path: Input::new(false),
            host: Input::with_value("localhost", false),
            port: Input::with_value("5432", false),
            database: Input::new(false),
            user: Input::new(false),
            password: Input::new(true),
            ssl: SslMode::default(),
            active: 0,
            error: None,
            testing: None,
            test_result: None,
        }
    }

    pub fn from_config(cfg: &ConnectionConfig) -> Self {
        Self {
            editing_id: Some(cfg.id.clone()),
            name: Input::with_value(cfg.name.clone(), false),
            kind: cfg.kind,
            path: Input::with_value(cfg.path.clone(), false),
            host: Input::with_value(cfg.host.clone(), false),
            port: Input::with_value(if cfg.port == 0 { "5432".into() } else { cfg.port.to_string() }, false),
            database: Input::with_value(cfg.database.clone(), false),
            user: Input::with_value(cfg.user.clone(), false),
            password: Input::with_value(cfg.password.clone(), true),
            ssl: cfg.ssl_mode,
            active: 0,
            error: None,
            testing: None,
            test_result: None,
        }
    }

    pub fn title(&self) -> &'static str {
        if self.editing_id.is_some() {
            "Edit connection"
        } else {
            "New connection"
        }
    }

    pub fn visible_fields(&self) -> Vec<ConnField> {
        match self.kind {
            DbKind::Sqlite => vec![ConnField::Name, ConnField::Kind, ConnField::Path],
            DbKind::Postgres => vec![
                ConnField::Name,
                ConnField::Kind,
                ConnField::Host,
                ConnField::Port,
                ConnField::Database,
                ConnField::User,
                ConnField::Password,
                ConnField::Ssl,
            ],
        }
    }

    pub fn active_field(&self) -> ConnField {
        let fields = self.visible_fields();
        fields[self.active.min(fields.len().saturating_sub(1))]
    }

    pub fn cycle_field(&mut self, delta: isize) {
        let len = self.visible_fields().len() as isize;
        if len > 0 {
            self.active = (self.active as isize + delta).rem_euclid(len) as usize;
        }
    }

    pub fn set_active_field(&mut self, field: ConnField) {
        if let Some(pos) = self.visible_fields().iter().position(|f| *f == field) {
            self.active = pos;
        }
    }

    pub fn set_kind(&mut self, kind: DbKind) {
        if self.kind != kind {
            self.kind = kind;
            self.error = None;
            self.test_result = None;
            self.testing = None;
            let len = self.visible_fields().len();
            self.active = self.active.min(len.saturating_sub(1));
        }
    }

    pub fn field_input(&self, field: ConnField) -> Option<&Input> {
        match field {
            ConnField::Name => Some(&self.name),
            ConnField::Path => Some(&self.path),
            ConnField::Host => Some(&self.host),
            ConnField::Port => Some(&self.port),
            ConnField::Database => Some(&self.database),
            ConnField::User => Some(&self.user),
            ConnField::Password => Some(&self.password),
            ConnField::Kind | ConnField::Ssl => None,
        }
    }

    pub fn field_input_mut(&mut self, field: ConnField) -> Option<&mut Input> {
        match field {
            ConnField::Name => Some(&mut self.name),
            ConnField::Path => Some(&mut self.path),
            ConnField::Host => Some(&mut self.host),
            ConnField::Port => Some(&mut self.port),
            ConnField::Database => Some(&mut self.database),
            ConnField::User => Some(&mut self.user),
            ConnField::Password => Some(&mut self.password),
            ConnField::Kind | ConnField::Ssl => None,
        }
    }

    pub fn active_input_mut(&mut self) -> Option<&mut Input> {
        let field = self.active_field();
        self.field_input_mut(field)
    }

    fn parse_sqlite_path(&self) -> Result<String, String> {
        let raw = self.path.value.trim();
        if raw.is_empty() {
            return Err("Enter the path to a SQLite database file.".into());
        }
        let expanded = expand_tilde(raw);
        let meta = std::fs::metadata(&expanded).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => format!("Database file not found: {}", expanded.display()),
            _ => format!("Cannot access {}: {e}", expanded.display()),
        })?;
        if !meta.is_file() {
            return Err(format!("Not a regular file: {}", expanded.display()));
        }
        let canonical = std::fs::canonicalize(&expanded).unwrap_or(expanded);
        Ok(canonical.to_string_lossy().into_owned())
    }

    fn build_postgres(&self, id: String, name: String) -> Result<ConnectionConfig, String> {
        let host = self.host.value.trim();
        if host.is_empty() {
            return Err("Host is required.".into());
        }
        let port_str = self.port.value.trim();
        let port: u16 = port_str
            .parse()
            .map_err(|_| "Port must be a number between 1 and 65535.".to_string())?;
        if port == 0 {
            return Err("Port must be between 1 and 65535.".into());
        }
        let database = self.database.value.trim();
        if database.is_empty() {
            return Err("Database name is required.".into());
        }
        let user = self.user.value.trim();
        if user.is_empty() {
            return Err("User is required.".into());
        }
        let mut cfg = ConnectionConfig::new_postgres(name);
        cfg.id = id;
        cfg.host = host.to_string();
        cfg.port = port;
        cfg.database = database.to_string();
        cfg.user = user.to_string();
        cfg.password = self.password.value.clone();
        cfg.ssl_mode = self.ssl;
        Ok(cfg)
    }

    /// Full validation for saving. Duplicate names are rejected.
    pub fn validate(&self, existing: &[ConnectionConfig]) -> Result<ConnectionConfig, String> {
        let name = self.name.value.trim();
        if name.is_empty() {
            return Err("Connection name is required.".into());
        }
        if name.chars().count() > 60 {
            return Err("Connection name is too long (max 60 characters).".into());
        }
        let editing = self.editing_id.as_deref();
        if existing
            .iter()
            .any(|c| Some(c.id.as_str()) != editing && c.name.eq_ignore_ascii_case(name))
        {
            return Err(format!("A connection named \"{name}\" already exists."));
        }
        let id = editing.map(str::to_string).unwrap_or_else(new_id);
        match self.kind {
            DbKind::Sqlite => {
                let path = self.parse_sqlite_path()?;
                let mut cfg = ConnectionConfig::new_sqlite(name, path);
                cfg.id = id;
                Ok(cfg)
            }
            DbKind::Postgres => self.build_postgres(id, name.to_string()),
        }
    }

    /// Build a config for "Test connection" (name and uniqueness not required).
    pub fn test_target(&self) -> Result<ConnectionConfig, String> {
        let name = self.name.value.trim();
        let name = if name.is_empty() { "test" } else { name };
        let id = self.editing_id.clone().unwrap_or_else(|| "test".to_string());
        match self.kind {
            DbKind::Sqlite => {
                let path = self.parse_sqlite_path()?;
                let mut cfg = ConnectionConfig::new_sqlite(name, path);
                cfg.id = id;
                Ok(cfg)
            }
            DbKind::Postgres => self.build_postgres(id, name.to_string()),
        }
    }
}

// ---------------------------------------------------------------------------
// Snippet form
// ---------------------------------------------------------------------------

pub struct SnippetForm {
    pub name: Input,
    pub sql: String,
    pub editing_id: Option<String>,
    pub error: Option<String>,
}

impl SnippetForm {
    pub fn new(sql: String, existing: Option<&Snippet>) -> Self {
        Self {
            name: existing
                .map(|s| Input::with_value(s.name.clone(), false))
                .unwrap_or_else(|| Input::new(false)),
            sql,
            editing_id: existing.map(|s| s.id.clone()),
            error: None,
        }
    }

    pub fn validate(&self, snippets: &[Snippet], now: i64) -> Result<Snippet, String> {
        let name = self.name.value.trim();
        if name.is_empty() {
            return Err("Give this snippet a name.".into());
        }
        if name.chars().count() > 80 {
            return Err("Snippet name is too long (max 80 characters).".into());
        }
        if self.sql.trim().is_empty() {
            return Err("There is no SQL to save.".into());
        }
        let editing = self.editing_id.as_deref();
        let target = editing
            .map(str::to_string)
            .or_else(|| {
                snippets
                    .iter()
                    .find(|s| s.name.eq_ignore_ascii_case(name))
                    .map(|s| s.id.clone())
            });
        if let Some(target_id) = target {
            if snippets
                .iter()
                .any(|s| s.id != target_id && s.name.eq_ignore_ascii_case(name))
            {
                return Err(format!("A snippet named \"{name}\" already exists."));
            }
            if let Some(existing) = snippets.iter().find(|s| s.id == target_id) {
                let mut updated = existing.clone();
                updated.name = name.to_string();
                updated.sql = self.sql.clone();
                updated.updated_at = now;
                return Ok(updated);
            }
        }
        if snippets.iter().any(|s| s.name.eq_ignore_ascii_case(name)) {
            return Err(format!("A snippet named \"{name}\" already exists."));
        }
        Ok(Snippet {
            id: new_id(),
            name: name.to_string(),
            sql: self.sql.clone(),
            created_at: now,
            updated_at: now,
        })
    }
}

// ---------------------------------------------------------------------------
// Backup job form
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScheduleKind {
    Manual,
    Interval,
    Daily,
}

impl ScheduleKind {
    pub const ALL: [ScheduleKind; 3] = [ScheduleKind::Manual, ScheduleKind::Interval, ScheduleKind::Daily];

    pub fn label(self) -> &'static str {
        match self {
            Self::Manual => "Manual",
            Self::Interval => "Every N min",
            Self::Daily => "Daily",
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::Manual => Self::Interval,
            Self::Interval => Self::Daily,
            Self::Daily => Self::Manual,
        }
    }

    pub fn prev(self) -> Self {
        match self {
            Self::Manual => Self::Daily,
            Self::Interval => Self::Manual,
            Self::Daily => Self::Interval,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackupField {
    Name,
    Connection,
    ScheduleKind,
    Interval,
    Hour,
    Minute,
    Destination,
    Format,
    Keep,
    Enabled,
}

pub struct BackupForm {
    pub editing_id: Option<String>,
    pub original: Option<BackupJob>,
    pub name: Input,
    pub connections: Vec<(String, String)>, // (id, label)
    pub conn_idx: usize,
    pub schedule_kind: ScheduleKind,
    pub interval: Input,
    pub hour: Input,
    pub minute: Input,
    pub destination: Input,
    pub format: BackupFormat,
    pub keep: Input,
    pub enabled: bool,
    pub active: usize,
    pub error: Option<String>,
}

fn connection_label(cfg: &ConnectionConfig) -> String {
    format!("{} ({})", cfg.name, cfg.kind.label())
}

impl BackupForm {
    pub fn new(connections: &[ConnectionConfig], default_conn: Option<&str>) -> Self {
        let options: Vec<(String, String)> = connections
            .iter()
            .map(|c| (c.id.clone(), connection_label(c)))
            .collect();
        let conn_idx = default_conn
            .and_then(|id| options.iter().position(|(cid, _)| cid == id))
            .unwrap_or(0);
        Self {
            editing_id: None,
            original: None,
            name: Input::new(false),
            connections: options,
            conn_idx,
            schedule_kind: ScheduleKind::Manual,
            interval: Input::with_value("60", false),
            hour: Input::with_value("02", false),
            minute: Input::with_value("00", false),
            destination: Input::with_value("~/pgrs-backups", false),
            format: BackupFormat::Snapshot,
            keep: Input::with_value("7", false),
            enabled: true,
            active: 0,
            error: None,
        }
    }

    pub fn from_job(job: &BackupJob, connections: &[ConnectionConfig]) -> Self {
        let options: Vec<(String, String)> = connections
            .iter()
            .map(|c| (c.id.clone(), connection_label(c)))
            .collect();
        let conn_idx = options
            .iter()
            .position(|(id, _)| id == &job.connection_id)
            .unwrap_or(0);
        let (schedule_kind, interval, hour, minute) = match job.schedule {
            Schedule::Manual => (ScheduleKind::Manual, "60".to_string(), "02".to_string(), "00".to_string()),
            Schedule::EveryMinutes { minutes } => (
                ScheduleKind::Interval,
                minutes.to_string(),
                "02".to_string(),
                "00".to_string(),
            ),
            Schedule::Daily { hour, minute } => (
                ScheduleKind::Daily,
                "60".to_string(),
                format!("{hour:02}"),
                format!("{minute:02}"),
            ),
        };
        Self {
            editing_id: Some(job.id.clone()),
            original: Some(job.clone()),
            name: Input::with_value(job.name.clone(), false),
            connections: options,
            conn_idx,
            schedule_kind,
            interval: Input::with_value(interval, false),
            hour: Input::with_value(hour, false),
            minute: Input::with_value(minute, false),
            destination: Input::with_value(job.directory.clone(), false),
            format: job.format,
            keep: Input::with_value(job.keep.to_string(), false),
            enabled: job.enabled,
            active: 0,
            error: None,
        }
    }

    pub fn title(&self) -> &'static str {
        if self.editing_id.is_some() {
            "Edit backup job"
        } else {
            "New backup job"
        }
    }

    pub fn selected_connection(&self) -> Option<&(String, String)> {
        self.connections.get(self.conn_idx)
    }

    pub fn cycle_connection(&mut self, delta: isize) {
        if self.connections.is_empty() {
            return;
        }
        let len = self.connections.len() as isize;
        self.conn_idx = (self.conn_idx as isize + delta).rem_euclid(len) as usize;
        self.error = None;
    }

    pub fn cycle_schedule_kind(&mut self, forward: bool) {
        self.schedule_kind = if forward {
            self.schedule_kind.next()
        } else {
            self.schedule_kind.prev()
        };
        self.error = None;
        let len = self.visible_fields().len();
        self.active = self.active.min(len.saturating_sub(1));
    }

    pub fn cycle_format(&mut self) {
        self.format = match self.format {
            BackupFormat::Snapshot => BackupFormat::SqlDump,
            BackupFormat::SqlDump => BackupFormat::Snapshot,
        };
        self.error = None;
    }

    pub fn visible_fields(&self) -> Vec<BackupField> {
        let mut v = vec![
            BackupField::Name,
            BackupField::Connection,
            BackupField::ScheduleKind,
        ];
        match self.schedule_kind {
            ScheduleKind::Manual => {}
            ScheduleKind::Interval => v.push(BackupField::Interval),
            ScheduleKind::Daily => {
                v.push(BackupField::Hour);
                v.push(BackupField::Minute);
            }
        }
        v.extend([
            BackupField::Destination,
            BackupField::Format,
            BackupField::Keep,
            BackupField::Enabled,
        ]);
        v
    }

    pub fn active_field(&self) -> BackupField {
        let fields = self.visible_fields();
        fields[self.active.min(fields.len().saturating_sub(1))]
    }

    pub fn cycle_field(&mut self, delta: isize) {
        let len = self.visible_fields().len() as isize;
        if len > 0 {
            self.active = (self.active as isize + delta).rem_euclid(len) as usize;
        }
    }

    pub fn set_active_field(&mut self, field: BackupField) {
        if let Some(pos) = self.visible_fields().iter().position(|f| *f == field) {
            self.active = pos;
        }
    }

    pub fn field_input(&self, field: BackupField) -> Option<&Input> {
        match field {
            BackupField::Name => Some(&self.name),
            BackupField::Interval => Some(&self.interval),
            BackupField::Hour => Some(&self.hour),
            BackupField::Minute => Some(&self.minute),
            BackupField::Destination => Some(&self.destination),
            BackupField::Keep => Some(&self.keep),
            BackupField::Connection
            | BackupField::ScheduleKind
            | BackupField::Format
            | BackupField::Enabled => None,
        }
    }

    pub fn field_input_mut(&mut self, field: BackupField) -> Option<&mut Input> {
        match field {
            BackupField::Name => Some(&mut self.name),
            BackupField::Interval => Some(&mut self.interval),
            BackupField::Hour => Some(&mut self.hour),
            BackupField::Minute => Some(&mut self.minute),
            BackupField::Destination => Some(&mut self.destination),
            BackupField::Keep => Some(&mut self.keep),
            BackupField::Connection
            | BackupField::ScheduleKind
            | BackupField::Format
            | BackupField::Enabled => None,
        }
    }

    pub fn active_input_mut(&mut self) -> Option<&mut Input> {
        let field = self.active_field();
        self.field_input_mut(field)
    }

    pub fn validate(
        &self,
        existing_jobs: &[BackupJob],
        connections: &[ConnectionConfig],
        now: i64,
    ) -> Result<BackupJob, String> {
        let name = self.name.value.trim();
        if name.is_empty() {
            return Err("Backup job name is required.".into());
        }
        if name.chars().count() > 80 {
            return Err("Backup job name is too long (max 80 characters).".into());
        }
        let editing = self.editing_id.as_deref();
        if existing_jobs
            .iter()
            .any(|j| Some(j.id.as_str()) != editing && j.name.eq_ignore_ascii_case(name))
        {
            return Err(format!("A backup job named \"{name}\" already exists."));
        }
        let (conn_id, _) = self
            .connections
            .get(self.conn_idx)
            .ok_or_else(|| "Choose a connection to back up.".to_string())?;
        if !connections.iter().any(|c| &c.id == conn_id) {
            return Err("The selected connection no longer exists.".into());
        }
        let schedule = match self.schedule_kind {
            ScheduleKind::Manual => Schedule::Manual,
            ScheduleKind::Interval => {
                let minutes = parse_u32_range(&self.interval.value, 1, 10_080, "Interval must be between 1 and 10080 minutes.")?;
                Schedule::EveryMinutes { minutes }
            }
            ScheduleKind::Daily => {
                let hour = parse_u32_range(&self.hour.value, 0, 23, "Hour must be between 0 and 23.")? as u8;
                let minute = parse_u32_range(&self.minute.value, 0, 59, "Minute must be between 0 and 59.")? as u8;
                Schedule::Daily { hour, minute }
            }
        };
        let raw_dest = self.destination.value.trim();
        if raw_dest.is_empty() {
            return Err("Backup folder is required.".into());
        }
        let dest = expand_tilde(raw_dest);
        if !dest.is_absolute() {
            return Err("Backup folder must be an absolute path or start with ~/.".into());
        }
        if let Ok(meta) = std::fs::metadata(&dest) {
            if !meta.is_dir() {
                return Err(format!("Backup path exists but is not a folder: {}", dest.display()));
            }
        } else {
            // Walk up until an existing ancestor; it must be a directory.
            let mut probe = dest.parent();
            while let Some(p) = probe {
                if let Ok(meta) = std::fs::metadata(p) {
                    if !meta.is_dir() {
                        return Err(format!("Not a folder: {}", p.display()));
                    }
                    break;
                }
                probe = p.parent();
            }
        }
        let keep = parse_u32_range(&self.keep.value, 0, 10_000, "Keep must be between 0 and 10000 (0 = keep all).")?;
        let mut job = self.original.clone().unwrap_or_else(|| BackupJob {
            id: new_id(),
            created_at: now,
            ..BackupJob::default()
        });
        if job.id.is_empty() {
            job.id = new_id();
        }
        if job.created_at == 0 {
            job.created_at = now;
        }
        job.name = name.to_string();
        job.connection_id = conn_id.clone();
        job.directory = dest.to_string_lossy().into_owned();
        job.format = self.format;
        job.schedule = schedule;
        job.enabled = self.enabled;
        job.keep = keep;
        job.next_run_at = if self.enabled {
            next_run_after(now, schedule)
        } else {
            None
        };
        Ok(job)
    }
}

fn parse_u32_range(input: &str, min: u32, max: u32, message: &str) -> Result<u32, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return Err(message.to_string());
    }
    let value: u32 = trimmed.parse().map_err(|_| message.to_string())?;
    if value < min || value > max {
        return Err(message.to_string());
    }
    Ok(value)
}

// ---------------------------------------------------------------------------
// Help / history / record overlays
// ---------------------------------------------------------------------------

pub struct HelpState {
    pub scroll: usize,
    pub max_scroll: usize,
}

impl HelpState {
    pub fn new() -> Self {
        Self {
            scroll: 0,
            max_scroll: 0,
        }
    }
}

pub struct HistoryModal {
    pub items: Vec<crate::vault::HistoryEntry>, // newest first
    pub selected: usize,
    pub scroll: usize,
}

impl HistoryModal {
    pub fn new(items: Vec<crate::vault::HistoryEntry>) -> Self {
        Self {
            items,
            selected: 0,
            scroll: 0,
        }
    }

    pub fn move_selection(&mut self, delta: isize, visible: usize) {
        if self.items.is_empty() {
            return;
        }
        let len = self.items.len() as isize;
        self.selected = (self.selected as isize + delta).clamp(0, len - 1) as usize;
        let visible = visible.max(1);
        if self.selected < self.scroll {
            self.scroll = self.selected;
        } else if self.selected >= self.scroll + visible {
            self.scroll = self.selected + 1 - visible;
        }
    }

    pub fn selected_item(&self) -> Option<&crate::vault::HistoryEntry> {
        self.items.get(self.selected)
    }
}

pub struct RecordModal {
    pub title: String,
    pub columns: Vec<String>,
    pub cells: Vec<crate::db::Cell>,
    pub selected: usize,
    pub scroll: usize,
    /// Updated while drawing: (start_line, height) for each field.
    pub field_offsets: Vec<(usize, usize)>,
    pub max_scroll: usize,
}

impl RecordModal {
    pub fn new(title: String, columns: Vec<String>, cells: Vec<crate::db::Cell>) -> Self {
        Self {
            title,
            columns,
            cells,
            selected: 0,
            scroll: 0,
            field_offsets: Vec::new(),
            max_scroll: 0,
        }
    }

    pub fn move_selection(&mut self, delta: isize) {
        if self.columns.is_empty() {
            return;
        }
        let len = self.columns.len() as isize;
        self.selected = (self.selected as isize + delta).clamp(0, len - 1) as usize;
    }

    pub fn selected_cell(&self) -> Option<&crate::db::Cell> {
        self.cells.get(self.selected)
    }

    pub fn row_tsv(&self) -> String {
        self.cells
            .iter()
            .map(|c| c.raw())
            .collect::<Vec<_>>()
            .join("\t")
    }
}

/// Build context menu items for a connection row / header pill.
pub fn connection_menu(
    conn_id: &str,
    is_active: bool,
    all: &[ConnectionConfig],
    include_connect: bool,
) -> Vec<ContextItem> {
    let mut items = Vec::new();
    if include_connect {
        for c in all {
            let is_this = c.id == conn_id;
            items.push(ContextItem {
                label: if is_this {
                    format!("{}  (active)", c.name)
                } else {
                    c.name.clone()
                },
                hint: c.kind.short().to_string(),
                command: Some(Command::Connect(c.id.clone())),
                enabled: !(is_this && is_active),
            });
        }
    } else {
        items.push(ContextItem::new(
            if is_active { "Reconnect" } else { "Connect" },
            "↵",
            Command::Connect(conn_id.to_string()),
        ));
        items.push(ContextItem::new("Edit connection…", "e", Command::EditConnection(conn_id.to_string())));
        if is_active {
            items.push(ContextItem::new("Disconnect", "x", Command::Disconnect));
        }
        items.push(ContextItem::new(
            "Delete connection…",
            "d",
            Command::DeleteConnection(conn_id.to_string()),
        ));
        items.push(ContextItem::new("New connection…", "+", Command::NewConnection));
    }
    items
}

pub fn job_menu(job: &BackupJob, running: bool) -> Vec<ContextItem> {
    vec![
        ContextItem {
            label: "Run now".into(),
            hint: "r".into(),
            command: if running { None } else { Some(Command::RunJob(job.id.clone())) },
            enabled: !running,
        },
        ContextItem {
            label: "Edit job…".into(),
            hint: "e".into(),
            command: Some(Command::EditJob(job.id.clone())),
            enabled: !running,
        },
        ContextItem {
            label: if job.enabled { "Pause job" } else { "Resume job" }.into(),
            hint: "p".into(),
            command: Some(Command::ToggleJob(job.id.clone())),
            enabled: !running,
        },
        ContextItem {
            label: "Delete job…".into(),
            hint: "d".into(),
            command: Some(Command::DeleteJob(job.id.clone())),
            enabled: !running,
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn palette_filters_with_tokens_and_scores() {
        let items = vec![
            PaletteItem { label: "Run query".into(), hint: "F5".into(), category: "Query", command: Command::RunQuery },
            PaletteItem { label: "New backup job".into(), hint: "".into(), category: "Backups", command: Command::NewBackupJob },
            PaletteItem { label: "Lock vault".into(), hint: "".into(), category: "Vault", command: Command::LockVault },
        ];
        let mut p = PaletteState::new(items);
        assert_eq!(p.filtered.len(), 3);
        p.input.insert_str("new back");
        p.refresh();
        assert_eq!(p.filtered.len(), 1);
        assert_eq!(p.selected_item().unwrap().category, "Backups");
        p.input.set("zzz");
        p.refresh();
        assert!(p.selected_item().is_none());
        p.move_selection(1, 5);
        assert_eq!(p.selected, 0);
    }

    #[test]
    fn connection_form_validation() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("x.db");
        std::fs::write(&db, b"x").unwrap();
        let mut f = ConnectionForm::new(DbKind::Sqlite);
        assert!(f.validate(&[]).is_err());
        f.name.insert_str("Local");
        f.path.insert_str(db.to_string_lossy().as_ref());
        let cfg = f.validate(&[]).unwrap();
        assert_eq!(cfg.kind, DbKind::Sqlite);
        assert!(cfg.path.ends_with("x.db"));
        assert!(f.validate(&[cfg.clone()]).is_err(), "duplicate names rejected when adding");
        let mut edit = ConnectionForm::from_config(&cfg);
        edit.name.set("Local 2");
        assert!(edit.validate(&[cfg.clone()]).is_ok());
        edit.path.set("/definitely/missing.db");
        assert!(edit.validate(&[cfg]).is_err());
    }

    #[test]
    fn postgres_form_validation_and_ssl() {
        let mut f = ConnectionForm::new(DbKind::Postgres);
        f.name.insert_str("Prod");
        assert!(f.validate(&[]).is_err(), "database/user required");
        f.database.insert_str("app");
        f.user.insert_str("alice");
        f.password.insert_str("secret");
        f.port.set("0");
        assert!(f.validate(&[]).unwrap_err().contains("Port"));
        f.port.set("5432");
        f.ssl = SslMode::Require;
        let cfg = f.validate(&[]).unwrap();
        assert_eq!(cfg.ssl_mode, SslMode::Require);
        assert_eq!(cfg.password, "secret");
        assert_eq!(cfg.kind, DbKind::Postgres);
        let target = ConnectionForm::new(DbKind::Postgres);
        assert!(target.test_target().is_err(), "empty db/user rejected for tests too");
    }

    #[test]
    fn snippet_validation_updates_by_name_or_id() {
        let now = 1000;
        let mut f = SnippetForm::new("SELECT 1".into(), None);
        assert!(f.validate(&[], now).is_err());
        f.name.insert_str("One");
        let first = f.validate(&[], now).unwrap();
        assert_eq!(first.created_at, 1000);
        let second = f.validate(&[first.clone()], 2000).unwrap();
        assert_eq!(second.id, first.id);
        assert_eq!(second.updated_at, 2000);
        let mutated = SnippetForm::new("SELECT 2".into(), Some(&first));
        f = mutated;
        f.name.set("Two");
        let updated = f.validate(&[first.clone()], 3000).unwrap();
        assert_eq!(updated.id, first.id);
        assert_eq!(updated.name, "Two");
        assert_eq!(updated.sql, "SELECT 2");
        assert_eq!(updated.created_at, 1000);
    }

    #[test]
    fn backup_form_validation() {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = ConnectionConfig::new_sqlite("Demo", dir.path().join("d.db").to_string_lossy());
        conn.id = "c1".into();
        let mut f = BackupForm::new(std::slice::from_ref(&conn), Some("c1"));
        assert!(f.validate(&[], std::slice::from_ref(&conn), 1000).is_err());
        f.name.insert_str("Nightly");
        let job = f.validate(&[], std::slice::from_ref(&conn), 1000).unwrap();
        assert_eq!(job.schedule, Schedule::Manual);
        assert_eq!(job.next_run_at, None);
        assert_eq!(job.format, BackupFormat::Snapshot);
        assert_eq!(job.keep, 7);
        assert!(job.directory.starts_with('/') || job.directory.starts_with("~"));

        // Duplicate job names rejected while editing another.
        let existing = vec![job.clone()];
        assert!(f.validate(&existing, std::slice::from_ref(&conn), 1000).is_err());
        let mut edit = BackupForm::from_job(&job, std::slice::from_ref(&conn));
        edit.name.set("Nightly 2");
        edit.schedule_kind = ScheduleKind::Interval;
        edit.interval.set("30");
        let edited = edit.validate(&existing, std::slice::from_ref(&conn), 2000).unwrap();
        assert_eq!(edited.id, job.id);
        assert_eq!(edited.schedule, Schedule::EveryMinutes { minutes: 30 });
        assert_eq!(edited.next_run_at, Some(3800));

        // Invalid values.
        let mut bad = BackupForm::from_job(&job, std::slice::from_ref(&conn));
        bad.schedule_kind = ScheduleKind::Daily;
        bad.hour.set("25");
        assert!(bad.validate(&[], std::slice::from_ref(&conn), 0).unwrap_err().contains("Hour"));
        bad.hour.set("23");
        bad.minute.set("59");
        bad.keep.set("many");
        assert!(bad.validate(&[], std::slice::from_ref(&conn), 0).unwrap_err().contains("Keep"));
        bad.keep.set("0");
        bad.destination.set("relative/dir");
        assert!(bad.validate(&[], std::slice::from_ref(&conn), 0).unwrap_err().contains("absolute"));
        std::fs::write(dir.path().join("d.db"), b"x").unwrap();
        bad.destination.set(dir.path().join("d.db").to_string_lossy().into_owned());
        assert!(bad.validate(&[], std::slice::from_ref(&conn), 0).unwrap_err().contains("not a folder"));
        bad.destination.set(dir.path().to_string_lossy().into_owned());
        let job = bad.validate(&[], std::slice::from_ref(&conn), 0).unwrap();
        assert_eq!(job.keep, 0);
        assert!(matches!(job.schedule, Schedule::Daily { hour: 23, minute: 59 }));
    }

    #[test]
    fn record_modal_copy_helpers() {
        use crate::db::Cell;
        let modal = RecordModal::new("Row 1".into(), vec!["a".into(), "b".into()], vec![Cell::number("1"), Cell::null()]);
        assert_eq!(modal.row_tsv(), "1\t");
        assert_eq!(modal.selected_cell().unwrap().raw(), "1");
    }
}
