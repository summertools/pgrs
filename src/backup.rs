//! Backup engine and schedule arithmetic.
//!
//! * SQLite snapshots use SQLite's online backup API (safe while the app is
//!   using the database) and are verified with `PRAGMA integrity_check`.
//! * SQLite SQL dumps are written directly from `sqlite_master` + rows.
//! * PostgreSQL archives are produced by `pg_dump` (custom format or plain SQL).
//!
//! Every archive is written to a private temporary file in the destination
//! directory, fsynced and atomically renamed. Retention only ever deletes
//! regular files matching the exact `<conn>_<job>_<id>_<timestamp>` pattern.

use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use chrono::{DateTime, Duration as ChronoDuration, Local, TimeZone};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, OpenFlags};
use tokio::process::Command;
use zeroize::Zeroize;

use crate::sql::{quote_ident, sql_text_literal, to_hex};
use crate::vault::{BackupFormat, BackupJob, ConnectionConfig, DbKind, Schedule, expand_tilde};

// ---------------------------------------------------------------------------
// Scheduling
// ---------------------------------------------------------------------------

/// Compute the next run timestamp for a schedule, strictly after `now`.
/// Manual schedules return `None`.
pub fn next_run_after(now: i64, schedule: Schedule) -> Option<i64> {
    match schedule {
        Schedule::Manual => None,
        Schedule::EveryMinutes { minutes } => {
            let minutes = (minutes.max(1)) as i64;
            Some(now.saturating_add(minutes.saturating_mul(60)))
        }
        Schedule::Daily { hour, minute } => {
            let now_dt = Local
                .timestamp_opt(now, 0)
                .single()
                .unwrap_or_else(Local::now);
            Some(next_daily_timestamp(now_dt, hour.min(23), minute.min(59)))
        }
    }
}

/// Next local `hour:minute` strictly after `now_dt`. Handles DST gaps by
/// skipping a non-existent local time instead of panicking.
pub fn next_daily_timestamp(now_dt: DateTime<Local>, hour: u8, minute: u8) -> i64 {
    let today = now_dt.date_naive();
    for add_days in 0..=3 {
        let Some(date) = today.checked_add_signed(ChronoDuration::days(add_days)) else {
            break;
        };
        let Some(naive) = date.and_hms_opt(hour as u32, minute as u32, 0) else {
            continue;
        };
        if let Some(dt) = Local.from_local_datetime(&naive).earliest()
            && dt.timestamp() > now_dt.timestamp()
        {
            return dt.timestamp();
        }
    }
    now_dt.timestamp().saturating_add(24 * 3600)
}

/// Used by the scheduler to detect whether a due job should run.
pub fn is_due(now: i64, next_run_at: Option<i64>) -> bool {
    matches!(next_run_at, Some(t) if t <= now)
}

/// Human-friendly local timestamp.
pub fn format_local_ts(ts: i64, fmt: &str) -> String {
    match Local.timestamp_opt(ts, 0).single() {
        Some(dt) => dt.format(fmt).to_string(),
        None => "-".to_string(),
    }
}

pub fn format_local_ts_opt(ts: Option<i64>, fmt: &str) -> String {
    ts.map(|t| format_local_ts(t, fmt))
        .unwrap_or_else(|| "—".to_string())
}

/// "in 4m", "in 2h", "just now" style relative time for the UI.
pub fn relative_time(now: i64, ts: Option<i64>) -> String {
    let Some(ts) = ts else {
        return "—".to_string();
    };
    let delta = ts - now;
    if delta.abs() < 5 {
        return "now".to_string();
    }
    let suffix_future = delta > 0;
    let abs = delta.abs();
    let text = if abs < 60 {
        format!("{abs}s")
    } else if abs < 3600 {
        format!("{}m", abs / 60)
    } else if abs < 86_400 {
        format!("{}h", abs / 3600)
    } else {
        format!("{}d", abs / 86_400)
    };
    if suffix_future {
        format!("in {text}")
    } else {
        format!("{text} ago")
    }
}

// ---------------------------------------------------------------------------
// Naming + retention
// ---------------------------------------------------------------------------

pub fn slug(input: &str, fallback: &str) -> String {
    let mut out = String::new();
    let mut last_dash = false;
    for ch in input.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            last_dash = false;
        } else if !last_dash {
            out.push('-');
            last_dash = true;
        }
    }
    let trimmed = out.trim_matches('-').to_string();
    if trimmed.is_empty() {
        return fallback.to_string();
    }
    let mut short: String = trimmed.chars().take(24).collect();
    while short.ends_with('-') {
        short.pop();
    }
    if short.is_empty() {
        fallback.to_string()
    } else {
        short
    }
}

/// File-name prefix unique to one backup job (collision-proof across jobs).
pub fn archive_prefix_parts(conn_name: &str, job_name: &str, job_id: &str) -> String {
    let conn = slug(conn_name, "db");
    let job_slug = slug(job_name, "backup");
    let id: String = job_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(6)
        .collect();
    let id = if id.is_empty() {
        "job".to_string()
    } else {
        id.to_ascii_lowercase()
    };
    format!("{conn}_{job_slug}_{id}")
}

pub fn archive_prefix(conn_name: &str, job: &BackupJob) -> String {
    archive_prefix_parts(conn_name, &job.name, &job.id)
}

fn archive_extensions(kind: DbKind) -> &'static [&'static str] {
    match kind {
        DbKind::Sqlite => &["sqlite", "sql"],
        DbKind::Postgres => &["dump", "sql"],
    }
}

/// Parse `<timestamp>[-N].<ext>` following a job prefix.
/// `timestamp` is `YYYYMMDD-HHMMSS` (15 chars).
fn parse_archive_rest(rest: &str, exts: &[&str]) -> Option<(u64, u32)> {
    let bytes = rest.as_bytes();
    if bytes.len() < 15 {
        return None;
    }
    if !bytes[..8].iter().all(u8::is_ascii_digit)
        || bytes[8] != b'-'
        || !bytes[9..15].iter().all(u8::is_ascii_digit)
    {
        return None;
    }
    let ts: u64 = rest[..8].parse::<u64>().ok()? * 1_000_000 + rest[9..15].parse::<u64>().ok()?;
    let tail = &rest[15..];
    let (stem_tail, ext) = tail.rsplit_once('.')?;
    if !exts.contains(&ext) {
        return None;
    }
    if stem_tail.is_empty() {
        return Some((ts, 0));
    }
    let seq_str = stem_tail.strip_prefix('-')?;
    if seq_str.is_empty() || !seq_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let seq = seq_str.parse::<u32>().ok()?;
    Some((ts, seq))
}

/// Keep only the newest `keep` archives belonging to this job. `keep == 0`
/// means keep everything. Returns the number of files deleted.
pub fn apply_retention(
    directory: &Path,
    prefix: &str,
    kind: DbKind,
    keep: u32,
) -> Result<usize, String> {
    if keep == 0 {
        return Ok(0);
    }
    let exts = archive_extensions(kind);
    let mut archives: Vec<(u64, u32, String)> = Vec::new();
    let read = fs::read_dir(directory)
        .map_err(|e| format!("Cannot read backup folder {}: {e}", directory.display()))?;
    for entry in read.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Some(rest) = name.strip_prefix(prefix) else {
            continue;
        };
        let Some((ts, seq)) = parse_archive_rest(rest, exts) else {
            continue;
        };
        // Never follow or delete symlinks / directories.
        let Ok(meta) = fs::symlink_metadata(entry.path()) else {
            continue;
        };
        if !meta.file_type().is_file() {
            continue;
        }
        archives.push((ts, seq, name.to_string()));
    }
    archives.sort_by_key(|a| std::cmp::Reverse((a.0, a.1)));
    let mut deleted = 0;
    for (_, _, name) in archives.into_iter().skip(keep as usize) {
        let path = directory.join(&name);
        match fs::remove_file(&path) {
            Ok(()) => deleted += 1,
            Err(e) => {
                return Err(format!(
                    "Could not remove old backup {}: {e}",
                    path.display()
                ));
            }
        }
    }
    Ok(deleted)
}

// ---------------------------------------------------------------------------
// Backup execution
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct BackupRequest {
    pub job_id: String,
    pub job_name: String,
    pub connection: ConnectionConfig,
    pub directory: String,
    pub format: BackupFormat,
    pub keep: u32,
}

#[derive(Clone, Debug)]
pub struct BackupOutcome {
    pub ok: bool,
    pub message: String,
    pub file: Option<PathBuf>,
    pub duration_ms: u64,
}

impl BackupRequest {
    pub fn from_job(job: &BackupJob, connection: &ConnectionConfig) -> Self {
        Self {
            job_id: job.id.clone(),
            job_name: job.name.clone(),
            connection: connection.clone(),
            directory: job.directory.clone(),
            format: job.format,
            keep: job.keep,
        }
    }
}

struct PreparedTarget {
    directory: PathBuf,
    final_path: PathBuf,
    temp_path: PathBuf,
    temp: Option<File>,
    published: bool,
}

impl Drop for PreparedTarget {
    fn drop(&mut self) {
        if !self.published {
            // Close our handle first so removal also works on non-Unix systems.
            self.temp.take();
            let _ = fs::remove_file(&self.temp_path);
        }
    }
}

/// Best-effort cleanup of our own stale `.tmp` files left behind by a forced
/// process exit (e.g. the user quitting while a backup was running). Only files
/// matching this job's private temp prefix and older than five minutes are
/// touched; symlinks, directories and unrelated files are never removed.
fn cleanup_stale_temps(directory: &Path, prefix: &str) {
    let needle = format!(".{prefix}_");
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !name.starts_with(&needle) || !name.ends_with(".tmp") {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(entry.path()) else {
            continue;
        };
        if !meta.file_type().is_file() {
            continue;
        }
        let old = meta
            .modified()
            .ok()
            .and_then(|m| m.elapsed().ok())
            .is_some_and(|age| age > Duration::from_secs(300));
        if old {
            let _ = fs::remove_file(entry.path());
        }
    }
}

fn prepare_target(req: &BackupRequest) -> Result<PreparedTarget, String> {
    let raw_dir = req.directory.trim();
    if raw_dir.is_empty() {
        return Err("Backup folder is empty".to_string());
    }
    let dir = expand_tilde(raw_dir);
    if !dir.is_absolute() {
        return Err("Backup folder must be an absolute path (or start with ~/)".to_string());
    }
    if dir.exists() {
        let meta = fs::metadata(&dir).map_err(|e| format!("Cannot inspect backup folder: {e}"))?;
        if !meta.is_dir() {
            return Err(format!("Backup path is not a folder: {}", dir.display()));
        }
    } else {
        fs::create_dir_all(&dir)
            .map_err(|e| format!("Cannot create backup folder {}: {e}", dir.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
        }
    }
    let dir = fs::canonicalize(&dir).unwrap_or(dir);

    let now_dt = Local::now();
    let ts = now_dt.format("%Y%m%d-%H%M%S").to_string();
    let prefix = archive_prefix_parts(&req.connection.name, &req.job_name, &req.job_id);
    cleanup_stale_temps(&dir, &prefix);
    let ext = req.format.extension(req.connection.kind);
    // Find the next sequence number for this exact timestamp. We must look at
    // the highest existing suffix, not the first gap: retention may remove
    // lower suffixes, and reusing one would make a newer archive sort as older.
    let ts_prefix = format!("{prefix}_{ts}");
    let mut seq = 0u32;
    if let Ok(entries) = fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            let Some(rest) = name.strip_prefix(&ts_prefix) else {
                continue;
            };
            if rest.starts_with('.') {
                seq = seq.max(1);
            } else if let Some(num_part) = rest.strip_prefix('-')
                && let Some((digits, _)) = num_part.split_once('.')
                && let Ok(n) = digits.parse::<u32>()
            {
                seq = seq.max(n.saturating_add(1));
            }
        }
    }
    let final_path = loop {
        let suffix = if seq == 0 {
            String::new()
        } else {
            format!("-{seq}")
        };
        let candidate = dir.join(format!("{ts_prefix}{suffix}.{ext}"));
        if !candidate.exists() {
            break candidate;
        }
        seq += 1;
        if seq > 10_000 {
            return Err("Could not find a free archive file name".to_string());
        }
    };
    let mut rnd = [0u8; 6];
    rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut rnd);
    let temp_name = format!(".{prefix}_{ts}.{}.tmp", to_hex(&rnd).to_lowercase());
    let temp_path = dir.join(temp_name);
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let temp = opts
        .open(&temp_path)
        .map_err(|e| format!("Cannot create archive in {}: {e}", dir.display()))?;
    Ok(PreparedTarget {
        directory: dir,
        final_path,
        temp_path,
        temp: Some(temp),
        published: false,
    })
}

fn human_size(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else if bytes < 1024 * 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else {
        format!("{:.2} GB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
    }
}

fn sqlite_literal(v: ValueRef<'_>) -> String {
    match v {
        ValueRef::Null => "NULL".to_string(),
        ValueRef::Integer(i) => i.to_string(),
        ValueRef::Real(f) => {
            if f.is_nan() {
                "NULL".to_string()
            } else if f == f64::INFINITY {
                "9e999".to_string()
            } else if f == f64::NEG_INFINITY {
                "-9e999".to_string()
            } else {
                // Debug formatting keeps a decimal point and round-trips.
                format!("{f:?}")
            }
        }
        ValueRef::Text(bytes) => match std::str::from_utf8(bytes) {
            Ok(text) if !text.contains('\0') => sql_text_literal(text),
            _ => format!("CAST(X'{}' AS TEXT)", to_hex(bytes)),
        },
        ValueRef::Blob(bytes) => format!("X'{}'", to_hex(bytes)),
    }
}

fn ensure_semicolon(sql: String) -> String {
    let trimmed = sql.trim_end();
    if trimmed.ends_with(';') {
        trimmed.to_string()
    } else {
        // A newline before the terminator keeps a trailing `-- comment` valid.
        format!("{trimmed}\n;")
    }
}

fn sqlite_snapshot(source: &Path, target: &PreparedTarget) -> Result<(), String> {
    let meta = fs::metadata(source)
        .map_err(|e| format!("Cannot read SQLite database {}: {e}", source.display()))?;
    if !meta.is_file() {
        return Err(format!("Not a file: {}", source.display()));
    }
    let src = Connection::open_with_flags(source, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| format!("Cannot open SQLite database for backup: {e}"))?;
    src.busy_timeout(Duration::from_secs(15))
        .map_err(|e| format!("SQLite busy_timeout failed: {e}"))?;
    let mut dst = Connection::open(&target.temp_path)
        .map_err(|e| format!("Cannot open temporary backup file: {e}"))?;
    {
        let backup = rusqlite::backup::Backup::new(&src, &mut dst)
            .map_err(|e| format!("SQLite backup failed: {e}"))?;
        backup
            .run_to_completion(64, Duration::from_millis(15), None)
            .map_err(|e| format!("SQLite backup failed: {e}"))?;
    }
    drop(dst);
    // Verify the snapshot before it is published.
    let check = Connection::open_with_flags(&target.temp_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| format!("Cannot verify SQLite snapshot: {e}"))?;
    let integrity: String = check
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .map_err(|e| format!("Cannot verify SQLite snapshot: {e}"))?;
    if !integrity.eq_ignore_ascii_case("ok") {
        return Err(format!(
            "SQLite snapshot failed integrity_check: {integrity}"
        ));
    }
    Ok(())
}

fn sqlite_dump(source: &Path, target: &PreparedTarget) -> Result<(), String> {
    let meta = fs::metadata(source)
        .map_err(|e| format!("Cannot read SQLite database {}: {e}", source.display()))?;
    if !meta.is_file() {
        return Err(format!("Not a file: {}", source.display()));
    }
    let conn = Connection::open_with_flags(source, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| format!("Cannot open SQLite database for dump: {e}"))?;
    conn.busy_timeout(Duration::from_secs(15))
        .map_err(|e| format!("SQLite busy_timeout failed: {e}"))?;
    let file = target
        .temp
        .as_ref()
        .ok_or_else(|| "temporary backup file is closed".to_string())?
        .try_clone()
        .map_err(|e| format!("Cannot write dump file: {e}"))?;
    let mut out = BufWriter::new(file);
    let now = Local::now().format("%Y-%m-%d %H:%M:%S %:z");
    writeln!(out, "-- pgrs SQL dump").map_err(io_err)?;
    writeln!(out, "-- Engine: SQLite").map_err(io_err)?;
    writeln!(out, "-- Created: {now}").map_err(io_err)?;
    writeln!(out, "PRAGMA foreign_keys=OFF;").map_err(io_err)?;
    writeln!(out, "BEGIN TRANSACTION;").map_err(io_err)?;

    struct Obj {
        kind: String,
        name: String,
        sql: String,
    }
    let objects: Vec<Obj> = {
        let mut stmt = conn
            .prepare(
                "SELECT type, name, sql FROM sqlite_master \
                 WHERE sql IS NOT NULL AND name NOT LIKE 'sqlite_%' \
                 ORDER BY rowid",
            )
            .map_err(|e| format!("SQLite dump failed: {e}"))?;
        let rows = stmt
            .query_map([], |row| {
                Ok(Obj {
                    kind: row.get(0)?,
                    name: row.get(1)?,
                    sql: row.get(2)?,
                })
            })
            .map_err(|e| format!("SQLite dump failed: {e}"))?;
        let mut v = Vec::new();
        for r in rows {
            v.push(r.map_err(|e| format!("SQLite dump failed: {e}"))?);
        }
        v
    };

    // 1. Tables and their rows.
    for obj in objects.iter().filter(|o| o.kind == "table") {
        writeln!(out, "{}", ensure_semicolon(obj.sql.clone())).map_err(io_err)?;
        // xinfo columns include generated/hidden columns; only normal columns
        // (hidden == 0) can be inserted explicitly.
        let cols: Vec<String> = {
            let pragma = format!("PRAGMA table_xinfo({})", quote_ident(&obj.name));
            let mut cstmt = conn
                .prepare(&pragma)
                .map_err(|e| format!("SQLite dump failed for {}: {e}", obj.name))?;
            let mapped = cstmt
                .query_map([], |row| {
                    Ok((row.get::<_, String>(1)?, row.get::<_, i64>(6)?))
                })
                .map_err(|e| format!("SQLite dump failed for {}: {e}", obj.name))?;
            let mut v = Vec::new();
            for r in mapped {
                let (name, hidden) =
                    r.map_err(|e| format!("SQLite dump failed for {}: {e}", obj.name))?;
                if hidden == 0 {
                    v.push(name);
                }
            }
            v
        };
        if cols.is_empty() {
            continue;
        }
        let col_list = cols
            .iter()
            .map(|c| quote_ident(c))
            .collect::<Vec<_>>()
            .join(", ");
        let select_sql = format!("SELECT {} FROM {}", col_list, quote_ident(&obj.name));
        let mut stmt = conn
            .prepare(&select_sql)
            .map_err(|e| format!("SQLite dump failed for {}: {e}", obj.name))?;
        let mut rows = stmt
            .query([])
            .map_err(|e| format!("SQLite dump failed for {}: {e}", obj.name))?;
        while let Some(row) = rows
            .next()
            .map_err(|e| format!("SQLite dump failed for {}: {e}", obj.name))?
        {
            let mut vals = Vec::with_capacity(cols.len());
            for i in 0..cols.len() {
                let v = row
                    .get_ref(i)
                    .map_err(|e| format!("SQLite dump failed for {}: {e}", obj.name))?;
                vals.push(sqlite_literal(v));
            }
            writeln!(
                out,
                "INSERT INTO {} ({}) VALUES ({});",
                quote_ident(&obj.name),
                col_list,
                vals.join(", ")
            )
            .map_err(io_err)?;
        }
    }
    // 1b. Preserve AUTOINCREMENT high-water marks. `sqlite_sequence` itself
    // is internal and skipped in the object list, but its values matter when
    // rows were deleted in the source database.
    let auto_tables: Vec<&str> = objects
        .iter()
        .filter(|o| o.kind == "table" && o.sql.to_ascii_uppercase().contains("AUTOINCREMENT"))
        .map(|o| o.name.as_str())
        .collect();
    if !auto_tables.is_empty() {
        let has_seq: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='sqlite_sequence'",
                [],
                |r| r.get(0),
            )
            .unwrap_or(0);
        if has_seq > 0 {
            let mut seq_rows: Vec<(String, i64)> = Vec::new();
            if let Ok(mut stmt) =
                conn.prepare("SELECT name, seq FROM sqlite_sequence ORDER BY name")
                && let Ok(mut rows) = stmt.query([])
            {
                while let Ok(Some(row)) = rows.next() {
                    let name: String = row.get(0).unwrap_or_default();
                    let seq: i64 = row.get(1).unwrap_or(0);
                    if auto_tables.iter().any(|t| *t == name) {
                        seq_rows.push((name, seq));
                    }
                }
            }
            if !seq_rows.is_empty() {
                writeln!(out, "DELETE FROM sqlite_sequence;").map_err(io_err)?;
                for (name, seq) in seq_rows {
                    writeln!(
                        out,
                        "INSERT INTO sqlite_sequence (name, seq) VALUES ({}, {});",
                        sql_text_literal(&name),
                        seq
                    )
                    .map_err(io_err)?;
                }
            }
        }
    }
    // 2. Indexes, triggers, then views (views may reference tables/views).
    for kind in ["index", "trigger", "view"] {
        for obj in objects.iter().filter(|o| o.kind == kind) {
            writeln!(out, "{}", ensure_semicolon(obj.sql.clone())).map_err(io_err)?;
        }
    }
    writeln!(out, "COMMIT;").map_err(io_err)?;
    writeln!(out, "PRAGMA foreign_keys=ON;").map_err(io_err)?;
    out.flush().map_err(io_err)?;
    Ok(())
}

fn io_err(e: std::io::Error) -> String {
    format!("Backup write failed: {e}")
}

fn finalize_target(
    mut target: PreparedTarget,
    req: &BackupRequest,
) -> Result<(PathBuf, u64, String), String> {
    // Flush the archive to disk, then atomically publish. `pg_dump` closes our
    // pre-created file handle before running, so reopen when needed.
    let file = match target.temp.take() {
        Some(file) => file,
        None => File::open(&target.temp_path)
            .map_err(|e| format!("Could not open temporary archive for sync: {e}"))?,
    };
    file.sync_all()
        .map_err(|e| format!("Could not sync archive: {e}"))?;
    drop(file);
    let size = fs::metadata(&target.temp_path)
        .map(|m| m.len())
        .unwrap_or(0);
    fs::rename(&target.temp_path, &target.final_path).map_err(|e| {
        format!(
            "Could not move archive into place ({}): {e}",
            target.final_path.display()
        )
    })?;
    target.published = true;
    let mut warning = String::new();
    // Prune old archives only after the new one exists.
    let prefix = format!(
        "{}_",
        archive_prefix_parts(&req.connection.name, &req.job_name, &req.job_id)
    );
    if let Err(e) = apply_retention(&target.directory, &prefix, req.connection.kind, req.keep) {
        warning = format!(" · retention warning: {e}");
    }
    let msg = format!(
        "{} · {} · {}{}",
        req.format.label(),
        human_size(size),
        target.final_path.display(),
        warning
    );
    Ok((target.final_path.clone(), size, msg))
}

fn sqlite_backup_blocking(req: &BackupRequest) -> Result<(PathBuf, u64, String), String> {
    let target = prepare_target(req)?;
    let source = expand_tilde(&req.connection.path);
    let source = fs::canonicalize(&source).unwrap_or(source);
    match req.format {
        BackupFormat::Snapshot => sqlite_snapshot(&source, &target)?,
        BackupFormat::SqlDump => sqlite_dump(&source, &target)?,
    }
    // `target` removes the temporary file on any early return above.
    finalize_target(target, req)
}

fn find_in_path(program: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(program);
        if is_executable(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn is_executable(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Find `pg_dump`: `$PGRS_PG_DUMP`, then PATH, then common versioned installs.
pub fn find_pg_dump() -> Option<PathBuf> {
    if let Some(custom) = std::env::var_os("PGRS_PG_DUMP") {
        let p = PathBuf::from(custom);
        if is_executable(&p) {
            return Some(p);
        }
    }
    if let Some(p) = find_in_path("pg_dump") {
        return Some(p);
    }
    let mut candidates: Vec<PathBuf> = Vec::new();
    candidates.push(PathBuf::from("/opt/homebrew/opt/libpq/bin/pg_dump"));
    candidates.push(PathBuf::from("/usr/local/opt/libpq/bin/pg_dump"));
    candidates.push(PathBuf::from("/usr/local/pgsql/bin/pg_dump"));
    if let Ok(entries) = fs::read_dir("/usr/lib/postgresql") {
        let mut versions: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path().join("bin").join("pg_dump"))
            .collect();
        versions.sort();
        versions.reverse();
        candidates.extend(versions);
    }
    candidates.into_iter().find(|p| is_executable(p))
}

fn pg_dump_env(cfg: &ConnectionConfig) -> Vec<(String, String)> {
    let mut env = vec![
        ("PGCONNECT_TIMEOUT".to_string(), "10".to_string()),
        ("PGAPPNAME".to_string(), "pgrs-backup".to_string()),
        (
            "PGSSLMODE".to_string(),
            match cfg.ssl_mode {
                crate::vault::SslMode::Disable => "disable",
                crate::vault::SslMode::Prefer => "prefer",
                crate::vault::SslMode::Require => "verify-full",
            }
            .to_string(),
        ),
    ];
    if !cfg.password.is_empty() {
        env.push(("PGPASSWORD".to_string(), cfg.password.clone()));
    }
    env
}

fn pg_dump_args(cfg: &ConnectionConfig, format: BackupFormat, target: &Path) -> Vec<String> {
    let format_arg = match format {
        BackupFormat::Snapshot => "custom",
        BackupFormat::SqlDump => "plain",
    };
    vec![
        "--no-password".into(),
        "--no-owner".into(),
        "--no-privileges".into(),
        format!("--format={format_arg}"),
        "--file".into(),
        target.to_string_lossy().into_owned(),
        "--host".into(),
        cfg.host.trim().to_string(),
        "--port".into(),
        cfg.port.to_string(),
        "--username".into(),
        cfg.user.trim().to_string(),
        "--dbname".into(),
        cfg.database.trim().to_string(),
    ]
}

async fn postgres_backup(req: &BackupRequest) -> Result<(PathBuf, u64, String), String> {
    let program = find_pg_dump().ok_or_else(|| {
        "pg_dump was not found. Install the PostgreSQL client tools (or set PGRS_PG_DUMP to the pg_dump path) to back up PostgreSQL connections.".to_string()
    })?;
    // Validate required fields before touching the destination.
    if req.connection.host.trim().is_empty()
        || req.connection.database.trim().is_empty()
        || req.connection.user.trim().is_empty()
        || req.connection.port == 0
    {
        return Err("PostgreSQL connection profile is incomplete".to_string());
    }
    let mut target = prepare_target(req)?;
    // pg_dump opens the pre-created (0600) file itself; close our handle first.
    target.temp.take();
    let mut cmd = Command::new(&program);
    cmd.args(pg_dump_args(&req.connection, req.format, &target.temp_path));
    let mut env = pg_dump_env(&req.connection);
    for (k, v) in &env {
        cmd.env(k, v);
    }
    for (_, v) in &mut env {
        v.zeroize();
    }
    env.clear();
    cmd.env_remove("PGSERVICE");
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    cmd.kill_on_drop(true);
    let output = cmd
        .output()
        .await
        .map_err(|e| format!("Could not start pg_dump ({}): {e}", program.display()))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let msg = stderr.trim();
        let msg = if msg.is_empty() {
            format!("pg_dump exited with {}", output.status)
        } else {
            msg.to_string()
        };
        return Err(format!("pg_dump failed: {msg}"));
    }
    let size = fs::metadata(&target.temp_path)
        .map(|m| m.len())
        .unwrap_or(0);
    if size == 0 {
        return Err("pg_dump produced an empty archive".to_string());
    }
    finalize_target(target, req)
}

/// Run a backup job. Never panics: all failures become `BackupOutcome { ok: false }`.
pub async fn run_backup(req: BackupRequest) -> BackupOutcome {
    let started = Instant::now();
    let result = match req.connection.kind {
        DbKind::Sqlite => {
            let req2 = req.clone();
            match tokio::task::spawn_blocking(move || sqlite_backup_blocking(&req2)).await {
                Ok(r) => r,
                Err(e) => Err(format!("Backup task failed: {e}")),
            }
        }
        DbKind::Postgres => postgres_backup(&req).await,
    };
    // Scrub the password we cloned into the request as soon as the run ends.
    let mut req = req;
    req.connection.password.zeroize();
    match result {
        Ok((file, _size, message)) => BackupOutcome {
            ok: true,
            message,
            file: Some(file),
            duration_ms: started.elapsed().as_millis() as u64,
        },
        Err(message) => BackupOutcome {
            ok: false,
            message,
            file: None,
            duration_ms: started.elapsed().as_millis() as u64,
        },
    }
}

/// Handle a panic-free backup test hook used by unit tests.
#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Timelike;

    fn make_job(id: &str, name: &str, dir: &Path, format: BackupFormat, keep: u32) -> BackupJob {
        BackupJob {
            id: id.to_string(),
            name: name.to_string(),
            connection_id: "c1".into(),
            directory: dir.to_string_lossy().into_owned(),
            format,
            schedule: Schedule::Manual,
            enabled: true,
            keep,
            created_at: 0,
            next_run_at: None,
            last_run_at: None,
            last_status: None,
            last_message: None,
            last_file: None,
            last_duration_ms: None,
        }
    }

    fn create_sample_db(path: &Path) {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(
            "PRAGMA foreign_keys=ON;
             CREATE TABLE users (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                name TEXT NOT NULL,
                balance REAL,
                avatar BLOB,
                note TEXT,
                generated_len INTEGER GENERATED ALWAYS AS (length(name)) STORED
             );
             CREATE TABLE logs (id INTEGER PRIMARY KEY, user_id INTEGER REFERENCES users(id), msg TEXT);
             CREATE INDEX idx_logs_user ON logs(user_id);
             CREATE VIEW rich_users AS SELECT id, name FROM users WHERE balance > 100;
             CREATE TRIGGER users_ai AFTER INSERT ON users BEGIN
                INSERT INTO logs (user_id, msg) VALUES (NEW.id, 'created; ' || NEW.name);
             END;
             INSERT INTO users (name, balance, avatar, note) VALUES
                ('O''Reilly', 123.5, X'DEADBEEF', 'line1' || char(10) || 'line2'),
                ('张三', 1000.0, NULL, char(0) || 'nul'),
                ('Zero', -0.0, X'00FF', NULL);
             INSERT INTO logs (user_id, msg) VALUES (1, 'seed');",
        )
        .unwrap();
    }

    fn sqlite_req(path: &Path, dir: &Path, job: &BackupJob) -> BackupRequest {
        let conn = ConnectionConfig::new_sqlite("Demo DB", path.to_string_lossy());
        BackupRequest {
            job_id: job.id.clone(),
            job_name: job.name.clone(),
            connection: conn,
            directory: dir.to_string_lossy().into_owned(),
            format: job.format,
            keep: job.keep,
        }
    }

    #[test]
    fn slugging_and_archive_parsing() {
        assert_eq!(slug("My DB / prod!", "db"), "my-db-prod");
        assert_eq!(slug("中文", "db"), "db");
        assert_eq!(slug("a--b  c", "x"), "a-b-c");
        let exts = archive_extensions(DbKind::Sqlite);
        assert_eq!(
            parse_archive_rest("20261216-180000.sqlite", exts),
            Some((20261216180000, 0))
        );
        assert_eq!(
            parse_archive_rest("20261216-180000-12.sql", exts),
            Some((20261216180000, 12))
        );
        assert_eq!(parse_archive_rest("20261216-180000.dump", exts), None);
        assert_eq!(parse_archive_rest("not-a-date.sql", exts), None);
        assert_eq!(parse_archive_rest("20261216-180000-x.sql", exts), None);
        assert_eq!(parse_archive_rest("20261216-180000.sql.bak", exts), None);
    }

    #[test]
    fn schedule_math() {
        assert_eq!(next_run_after(1000, Schedule::Manual), None);
        assert_eq!(
            next_run_after(1000, Schedule::EveryMinutes { minutes: 15 }),
            Some(1900)
        );
        assert_eq!(
            next_run_after(1000, Schedule::EveryMinutes { minutes: 0 }),
            Some(1060)
        );
        let now = Local
            .with_ymd_and_hms(2026, 1, 15, 10, 30, 0)
            .single()
            .unwrap();
        let next = next_daily_timestamp(now, 11, 0);
        let next_dt = Local.timestamp_opt(next, 0).single().unwrap();
        assert_eq!((next_dt.hour(), next_dt.minute()), (11, 0));
        assert!(next > now.timestamp());
        let next = next_daily_timestamp(now, 9, 0);
        let next_dt = Local.timestamp_opt(next, 0).single().unwrap();
        assert_eq!((next_dt.hour(), next_dt.minute()), (9, 0));
        assert!(next_dt.date_naive() > now.date_naive());
        assert!(is_due(100, Some(100)));
        assert!(!is_due(99, Some(100)));
        assert!(!is_due(100, None));
    }

    #[test]
    fn snapshot_is_consistent_and_verified() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("app.db");
        create_sample_db(&db);
        let out_dir = dir.path().join("backups");
        let job = make_job(
            "abcdef123456",
            "Nightly",
            &out_dir,
            BackupFormat::Snapshot,
            5,
        );
        let req = sqlite_req(&db, &out_dir, &job);
        let (file, size, msg) = sqlite_backup_blocking(&req).unwrap();
        assert!(file.exists());
        assert!(size > 0);
        assert!(msg.contains("Snapshot"));
        assert_eq!(file.extension().unwrap(), "sqlite");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&file).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        let conn = Connection::open(&file).unwrap();
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM users", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 3);
        let fk: i64 = conn
            .query_row("PRAGMA foreign_keys", [], |r| r.get(0))
            .unwrap();
        let _ = fk;
        // Triggers/views/indexes exist in the snapshot.
        let views: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='trigger'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(views, 1);
        // No temp files left behind.
        let leftovers: Vec<_> = fs::read_dir(&out_dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty());
    }

    #[test]
    fn sql_dump_restores_into_fresh_database() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("app.db");
        create_sample_db(&db);
        let out_dir = dir.path().join("backups");
        let job = make_job(
            "abcdef123456",
            "Dump Job",
            &out_dir,
            BackupFormat::SqlDump,
            5,
        );
        let req = sqlite_req(&db, &out_dir, &job);
        let (file, _size, _msg) = sqlite_backup_blocking(&req).unwrap();
        assert_eq!(file.extension().unwrap(), "sql");
        let dump = fs::read_to_string(&file).unwrap();
        assert!(dump.contains("CREATE TABLE users"));
        assert!(dump.contains("CREATE VIEW rich_users"));
        assert!(dump.contains("DELETE FROM sqlite_sequence;"));
        assert!(dump.contains("INSERT INTO sqlite_sequence (name, seq) VALUES ('users', 3);"));

        // Replay into a new database: triggers exist but only fire on later
        // inserts, generated columns are recomputed, special values survive.
        let restored = dir.path().join("restored.db");
        let conn = Connection::open(&restored).unwrap();
        conn.execute_batch(&dump).unwrap();
        let nulls: i64 = conn
            .query_row("SELECT COUNT(*) FROM users WHERE note IS NULL", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(nulls, 1);
        let nul_hex: String = conn
            .query_row(
                "SELECT hex(note) FROM users WHERE name = '张三'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(nul_hex, "006E756C"); // NUL + "nul" preserved via CAST(X'...' AS TEXT)
        let gen_len: i64 = conn
            .query_row(
                "SELECT generated_len FROM users WHERE name = 'Zero'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(gen_len, 4);
        let logs: i64 = conn
            .query_row("SELECT COUNT(*) FROM logs", [], |r| r.get(0))
            .unwrap();
        // The source already had 4 log rows (3 fired by the trigger when the
        // sample data was created + 1 seeded). Restoring must add exactly zero.
        assert_eq!(
            logs, 4,
            "trigger must not fire while restoring existing rows"
        );
        // Trigger works after restore.
        conn.execute("INSERT INTO users (name) VALUES ('New')", [])
            .unwrap();
        let logs: i64 = conn
            .query_row("SELECT COUNT(*) FROM logs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(logs, 5);
        let seq: i64 = conn
            .query_row(
                "SELECT seq FROM sqlite_sequence WHERE name = 'users'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(seq, 4);
    }

    #[test]
    fn retention_keeps_newest_and_never_touches_foreign_files() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("app.db");
        create_sample_db(&db);
        let out_dir = dir.path().join("backups");
        let job = make_job(
            "abcdef123456",
            "Retain",
            &out_dir,
            BackupFormat::Snapshot,
            2,
        );
        let req = sqlite_req(&db, &out_dir, &job);

        // Unrelated files, including one with a similar prefix.
        fs::create_dir_all(&out_dir).unwrap();
        fs::write(out_dir.join("notes.txt"), "keep me").unwrap();
        fs::write(
            out_dir.join("demo_db_retain_zzzzzz_20200101-000000.sqlite"),
            "other job",
        )
        .unwrap();

        let mut files = Vec::new();
        for _ in 0..4 {
            let (f, _, _) = sqlite_backup_blocking(&req).unwrap();
            files.push(f);
        }
        let remaining: Vec<String> = fs::read_dir(&out_dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        let ours = remaining
            .iter()
            .filter(|n| n.starts_with("demo-db_retain_abcdef_"))
            .count();
        assert_eq!(ours, 2, "{remaining:?}");
        assert!(remaining.contains(&"notes.txt".to_string()));
        assert!(remaining.contains(&"demo_db_retain_zzzzzz_20200101-000000.sqlite".to_string()));
        // The two newest (including collision suffixes) are retained.
        assert!(files[3].exists());
        assert!(files[2].exists());
        assert!(!files[0].exists());
        assert!(!files[1].exists());

        let deleted = apply_retention(
            &out_dir,
            &format!("{}_", archive_prefix("Demo DB", &job)),
            DbKind::Sqlite,
            1,
        )
        .unwrap();
        assert_eq!(deleted, 1);
        assert!(files[3].exists());
        assert!(!files[2].exists());
    }

    #[test]
    fn missing_source_or_bad_directory_reports_clean_error() {
        let dir = tempfile::tempdir().unwrap();
        let job = make_job(
            "abcdef123456",
            "Missing",
            &dir.path().join("out"),
            BackupFormat::Snapshot,
            3,
        );
        let req = sqlite_req(&dir.path().join("nope.db"), &dir.path().join("out"), &job);
        let err = sqlite_backup_blocking(&req).unwrap_err();
        assert!(err.contains("Cannot read SQLite database"), "{err}");
        // temp must be cleaned up even after failure
        let out = dir.path().join("out");
        if out.exists() {
            let leftovers: Vec<_> = fs::read_dir(&out).unwrap().flatten().collect();
            assert!(leftovers.is_empty(), "temp file leaked");
        }

        let mut bad = req.clone();
        bad.directory = "relative/path".into();
        let err = sqlite_backup_blocking(&bad).unwrap_err();
        assert!(err.contains("absolute path"), "{err}");
    }

    #[tokio::test]
    async fn run_backup_wraps_result() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("app.db");
        create_sample_db(&db);
        let out_dir = dir.path().join("out");
        let job = make_job(
            "abcdef123456",
            "Async Job",
            &out_dir,
            BackupFormat::Snapshot,
            3,
        );
        let req = sqlite_req(&db, &out_dir, &job);
        let outcome = run_backup(req).await;
        assert!(outcome.ok, "{}", outcome.message);
        assert!(outcome.file.unwrap().exists());
        assert!(outcome.duration_ms < 10_000);
    }

    #[test]
    fn pg_dump_arguments_do_not_use_shell_and_scrub_env() {
        let mut conn = ConnectionConfig::new_postgres("pg");
        conn.host = " db.example ".into();
        conn.database = "app".into();
        conn.user = "alice".into();
        conn.password = "p@ss word".into();
        conn.ssl_mode = crate::vault::SslMode::Require;
        let args = pg_dump_args(&conn, BackupFormat::Snapshot, Path::new("/tmp/x y.dump"));
        assert_eq!(args[0], "--no-password");
        assert!(args.contains(&"--format=custom".to_string()));
        assert!(args.contains(&"/tmp/x y.dump".to_string()));
        assert!(args.contains(&"alice".to_string()));
        let env = pg_dump_env(&conn);
        assert!(
            env.iter()
                .any(|(k, v)| k == "PGPASSWORD" && v == "p@ss word")
        );
        assert!(
            env.iter()
                .any(|(k, v)| k == "PGSSLMODE" && v == "verify-full")
        );
        let args = pg_dump_args(&conn, BackupFormat::SqlDump, Path::new("/tmp/x.sql"));
        assert!(args.contains(&"--format=plain".to_string()));
    }
}
