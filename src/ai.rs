//! Local AI assistant integration.
//!
//! pgrs shells out to AI CLIs that are already installed and authenticated on
//! the machine (`opencode`, `claude`, `codex`). It never embeds an API key and
//! never sends database credentials: only the engine name, schema summary, the
//! current SQL and the user's question/error text are placed in the prompt.
//! Child processes run in a fresh temporary working directory without a shell.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::{mpsc, oneshot};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ToolKind {
    Opencode,
    Claude,
    Codex,
}

impl ToolKind {
    pub const ALL: [ToolKind; 3] = [ToolKind::Opencode, ToolKind::Claude, ToolKind::Codex];

    pub fn name(self) -> &'static str {
        match self {
            Self::Opencode => "opencode",
            Self::Claude => "claude",
            Self::Codex => "codex",
        }
    }

    pub fn key(self) -> &'static str {
        self.name()
    }

    pub fn from_key(key: &str) -> Option<Self> {
        match key {
            "opencode" => Some(Self::Opencode),
            "claude" => Some(Self::Claude),
            "codex" => Some(Self::Codex),
            _ => None,
        }
    }
}

/// Maximum length (in Unicode scalar values) of a configured model name.
pub const MAX_MODEL_NAME_CHARS: usize = 160;

/// Validate and normalize a per-tool model override. Model names are passed as
/// a single `--model` argument (never through a shell); this rejects values
/// that could be misread as another CLI flag or break terminal/argv hygiene.
pub fn validate_model_name(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Model name cannot be empty.".into());
    }
    if trimmed.chars().count() > MAX_MODEL_NAME_CHARS {
        return Err(format!(
            "Model name is too long (max {MAX_MODEL_NAME_CHARS} characters)."
        ));
    }
    if trimmed.starts_with('-') {
        return Err("Model name cannot start with '-'.".into());
    }
    if trimmed
        .chars()
        .any(|c| c.is_control() || c.is_whitespace() || !c.is_ascii())
    {
        return Err(
            "Model name must be printable ASCII without spaces (e.g. provider/model or an alias)."
                .into(),
        );
    }
    Ok(trimmed.to_string())
}

#[derive(Clone, Debug)]
pub struct ToolInfo {
    pub kind: ToolKind,
    pub path: Option<PathBuf>,
}

impl ToolInfo {
    pub fn available(&self) -> bool {
        self.path.is_some()
    }
}

fn is_executable(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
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

fn find_in_path(program: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(program);
        if is_executable(&candidate) {
            return Some(candidate);
        }
        #[cfg(windows)]
        {
            let pathext = std::env::var("PATHEXT").unwrap_or_else(|_| ".EXE;.CMD;.BAT;.COM".into());
            for ext in pathext.split(';').filter(|e| !e.is_empty()) {
                let candidate = dir.join(format!("{program}{ext}"));
                if is_executable(&candidate) {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

/// Detect locally installed AI CLIs by scanning `PATH`. An explicit path
/// override replaces PATH lookup for that tool (if it is not executable the
/// tool is reported unavailable rather than silently falling back).
pub fn detect_tools_with_overrides(overrides: &BTreeMap<String, String>) -> Vec<ToolInfo> {
    ToolKind::ALL
        .into_iter()
        .map(|kind| {
            let override_path = overrides
                .get(kind.key())
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .map(PathBuf::from);
            let path = match override_path {
                Some(path) => {
                    if is_executable(&path) {
                        Some(path)
                    } else {
                        None
                    }
                }
                None => find_in_path(kind.name()),
            };
            ToolInfo { kind, path }
        })
        .collect()
}

/// Detect tools using PATH only (no overrides).
pub fn detect_tools() -> Vec<ToolInfo> {
    detect_tools_with_overrides(&BTreeMap::new())
}

#[derive(Clone, Debug)]
pub struct AiResult {
    pub ok: bool,
    pub exit_code: Option<i32>,
    /// Error/cancellation message. Never contains stdout content.
    pub error: Option<String>,
    pub duration_ms: u64,
}

#[derive(Clone, Debug)]
pub enum AiUpdate {
    Chunk { run_id: u64, text: String },
    Done { run_id: u64, result: AiResult },
}

struct CommandSpec {
    args: Vec<OsString>,
    stdin_prompt: bool,
}

fn model_args(model: Option<&str>) -> Vec<OsString> {
    match model {
        Some(model) => vec![OsString::from("--model"), OsString::from(model)],
        None => Vec::new(),
    }
}

/// Build the argument vector for a tool. Prompts are passed via stdin for
/// `opencode`/`claude` (no argv length limits, not visible in `ps`) and as a
/// single positional argument for `codex exec`. An optional configured model
/// is passed as a separate `--model <value>` argument (no shell involved).
fn command_spec(tool: ToolKind, prompt: &str, model: Option<&str>) -> CommandSpec {
    match tool {
        // `plan` is a built-in read-only agent; the temp working directory is
        // empty, and DB credential env vars are scrubbed before spawning.
        ToolKind::Opencode => {
            let mut args: Vec<OsString> = vec![
                "run".into(),
                "--agent".into(),
                "plan".into(),
                "--format".into(),
                "default".into(),
            ];
            args.extend(model_args(model));
            CommandSpec {
                args,
                stdin_prompt: true,
            }
        }
        // Disable all built-in Claude Code tools: this integration is strictly
        // one-shot text generation, never file or shell editing.
        ToolKind::Claude => {
            let mut args: Vec<OsString> = vec!["-p".into()];
            args.extend(model_args(model));
            args.extend([
                "--output-format".into(),
                "text".into(),
                "--no-session-persistence".into(),
                "--tools".into(),
                "".into(),
            ]);
            CommandSpec {
                args,
                stdin_prompt: true,
            }
        }
        ToolKind::Codex => {
            let mut args: Vec<OsString> = vec!["exec".into()];
            args.extend(model_args(model));
            args.extend([
                "--skip-git-repo-check".into(),
                "--sandbox".into(),
                "read-only".into(),
                "--color".into(),
                "never".into(),
                prompt.into(),
            ]);
            CommandSpec {
                args,
                stdin_prompt: false,
            }
        }
    }
}

// ---------------------------------------------------------------------------
// ANSI / control sequence sanitizer (streaming, chunk-boundary safe)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum SanState {
    Ground,
    Esc,
    EscIntermediate,
    Csi,
    Osc,
    OscEsc,
}

/// Strips ANSI/VT escape sequences, terminal control characters and normalizes
/// CRLF/CR while preserving UTF-8 characters split across chunk boundaries.
pub struct OutputSanitizer {
    state: SanState,
    utf8_carry: Vec<u8>,
    after_cr: bool,
}

impl Default for OutputSanitizer {
    fn default() -> Self {
        Self::new()
    }
}

impl OutputSanitizer {
    pub fn new() -> Self {
        Self {
            state: SanState::Ground,
            utf8_carry: Vec::new(),
            after_cr: false,
        }
    }

    pub fn feed(&mut self, chunk: &[u8]) -> String {
        let mut data = std::mem::take(&mut self.utf8_carry);
        data.extend_from_slice(chunk);
        let mut out: Vec<u8> = Vec::with_capacity(data.len());
        for &b in &data {
            match self.state {
                SanState::Ground => match b {
                    0x1b => self.state = SanState::Esc,
                    b'\r' => {
                        if !self.after_cr {
                            out.push(b'\n');
                        }
                        self.after_cr = true;
                    }
                    b'\n' => {
                        if !self.after_cr {
                            out.push(b'\n');
                        }
                        self.after_cr = false;
                    }
                    b'\t' => {
                        self.after_cr = false;
                        out.push(b'\t');
                    }
                    0x00..=0x1f | 0x7f => {
                        // Drop other C0 controls / DEL.
                    }
                    0x9b => {
                        // C1 CSI
                        self.after_cr = false;
                        self.state = SanState::Csi;
                    }
                    _ => {
                        self.after_cr = false;
                        out.push(b);
                    }
                },
                SanState::Esc => match b {
                    b'[' => self.state = SanState::Csi,
                    b']' | b'P' | b'^' | b'_' => self.state = SanState::Osc,
                    b'(' | b')' | b'*' | b'+' | b'#' | b'%' => {
                        self.state = SanState::EscIntermediate;
                    }
                    0x1b => {}
                    _ => self.state = SanState::Ground,
                },
                SanState::EscIntermediate => {
                    self.state = SanState::Ground;
                }
                SanState::Csi => {
                    if (0x40..=0x7e).contains(&b) {
                        self.state = SanState::Ground;
                    }
                }
                SanState::Osc => match b {
                    0x07 => self.state = SanState::Ground,
                    0x1b => self.state = SanState::OscEsc,
                    _ => {}
                },
                SanState::OscEsc => {
                    if b == b'\\' {
                        self.state = SanState::Ground;
                    } else if b != 0x1b {
                        self.state = SanState::Osc;
                    }
                }
            }
        }
        // Preserve an incomplete UTF-8 sequence at the tail for the next chunk.
        if self.state == SanState::Ground {
            let keep = incomplete_utf8_suffix(&out);
            if keep > 0 {
                self.utf8_carry = out.split_off(out.len() - keep);
            }
        }
        String::from_utf8_lossy(&out).into_owned()
    }

    pub fn finish(&mut self) -> String {
        let tail = std::mem::take(&mut self.utf8_carry);
        if tail.is_empty() {
            String::new()
        } else {
            String::from_utf8_lossy(&tail).into_owned()
        }
    }
}

/// Number of trailing bytes forming an incomplete (but so far valid) UTF-8 char.
fn incomplete_utf8_suffix(bytes: &[u8]) -> usize {
    let n = bytes.len();
    if n == 0 {
        return 0;
    }
    let max_back = n.min(3);
    for back in 1..=max_back {
        let b = bytes[n - back];
        if b & 0xC0 == 0x80 {
            continue; // continuation byte, keep looking for the lead byte
        }
        let expected = if b & 0x80 == 0 {
            1
        } else if b & 0xE0 == 0xC0 {
            2
        } else if b & 0xF0 == 0xE0 {
            3
        } else if b & 0xF8 == 0xF0 {
            4
        } else {
            return 0; // invalid lead byte; let lossy conversion handle it
        };
        return if back < expected { back } else { 0 };
    }
    0
}

/// Strip escapes from a complete string (stderr messages, tests, UI labels).
pub fn sanitize_text(input: &[u8]) -> String {
    let mut s = OutputSanitizer::new();
    let mut out = s.feed(input);
    out.push_str(&s.finish());
    out
}

// ---------------------------------------------------------------------------
// Prompts + SQL extraction
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AiAction {
    Ask,
    Explain,
    Optimize,
    Fix,
}

impl AiAction {
    pub fn label(self) -> &'static str {
        match self {
            Self::Ask => "Ask",
            Self::Explain => "Explain",
            Self::Optimize => "Optimize",
            Self::Fix => "Fix error",
        }
    }
}

pub struct PromptContext<'a> {
    pub engine: &'a str,
    pub schema: &'a str,
    pub sql: &'a str,
    pub error: Option<&'a str>,
    pub question: &'a str,
    /// Privacy switches controlled from Settings. Omitted sections are not
    /// merely hidden from the UI — their text is never placed in the prompt.
    pub include_schema: bool,
    pub include_sql: bool,
    pub include_error: bool,
    pub schema_max_chars: usize,
    pub extra_instructions: &'a str,
}

fn clip_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

pub fn build_prompt(action: AiAction, ctx: &PromptContext<'_>) -> String {
    let mut p = String::new();
    p.push_str(
        "You are an expert SQL assistant inside pgrs, a terminal SQL client. \
         Answer concisely and accurately. Do not use tools or modify files; reply with text only.\n",
    );
    p.push_str(&format!("Database engine: {}\n\n", ctx.engine));

    if ctx.include_schema {
        p.push_str("Database schema (tables, views and columns):\n");
        let schema = clip_chars(ctx.schema.trim(), ctx.schema_max_chars.max(1000));
        if schema.is_empty() {
            p.push_str("-- schema not available\n");
        } else {
            p.push_str(&schema);
            p.push('\n');
        }
        p.push('\n');
    } else {
        p.push_str(
            "Database schema: omitted by user settings. Do not assume specific table or column names; \
             if schema details are required, say what is needed.\n\n",
        );
    }

    if ctx.include_sql {
        p.push_str("Current SQL editor content:\n```sql\n");
        let sql = ctx.sql.trim();
        if sql.is_empty() {
            p.push_str("-- (empty)\n");
        } else {
            p.push_str(&clip_chars(sql, 12_000));
            p.push('\n');
        }
        p.push_str("```\n");
    } else {
        p.push_str("Current SQL editor content: omitted by user settings.\n");
    }

    if ctx.include_error
        && let Some(err) = ctx.error
    {
        let err = err.trim();
        if !err.is_empty() {
            p.push_str("\nLast execution error:\n```\n");
            p.push_str(&clip_chars(err, 3_000));
            p.push_str("\n```\n");
        }
    }

    let extra = ctx.extra_instructions.trim();
    if !extra.is_empty() {
        p.push_str("\nAdditional user instructions:\n");
        p.push_str(&clip_chars(extra, 1_000));
        p.push('\n');
    }

    p.push_str("\nTask:\n");
    match action {
        AiAction::Ask => {
            let q = ctx.question.trim();
            if q.is_empty() {
                p.push_str("Suggest a useful diagnostic or read-only query for this database.");
            } else {
                p.push_str(&clip_chars(q, 4_000));
            }
            p.push_str(
                "\n\nIf the answer contains SQL, put the runnable SQL in a fenced ```sql code block.",
            );
        }
        AiAction::Explain => {
            p.push_str(
                "Explain the current SQL query: what it returns or changes, how its clauses and joins work, \
                 and any correctness or performance concerns. Do not rewrite it unless it is actually wrong.",
            );
        }
        AiAction::Optimize => {
            p.push_str(
                "Review the current SQL query for correctness and performance. Suggest concrete improvements. \
                 If changes are warranted, provide the complete improved query in one fenced ```sql code block.",
            );
        }
        AiAction::Fix => {
            p.push_str(
                "Fix the current SQL so it runs successfully against the schema above, keeping the user's intent. \
                 Return the corrected complete SQL in one fenced ```sql code block, followed by a brief explanation of the fix.",
            );
        }
    }
    p.push_str("\n\n");
    if ctx.include_schema {
        p.push_str(
            "Only reference tables and columns that exist in the provided schema unless the user explicitly asks to create new objects. ",
        );
    } else {
        p.push_str(
            "Do not invent schema details; if the request depends on tables or columns that were not provided, explain what is needed. ",
        );
    }
    p.push_str("Return only the SQL statement(s) inside the ```sql block, without placeholders.\n");
    p
}

/// Extract the most relevant runnable SQL from an AI response.
pub fn extract_sql(output: &str) -> Option<String> {
    let mut blocks: Vec<(String, String)> = Vec::new();
    let mut in_block = false;
    let mut lang = String::new();
    let mut buf: Vec<&str> = Vec::new();
    for line in output.lines() {
        let trimmed = line.trim_start();
        if let Some(rest) = trimmed.strip_prefix("```") {
            if !in_block {
                lang = rest.trim().to_ascii_lowercase();
                buf.clear();
                in_block = true;
            } else {
                blocks.push((lang.clone(), buf.join("\n")));
                in_block = false;
                buf.clear();
            }
        } else if in_block {
            buf.push(line);
        }
    }
    if in_block && !buf.is_empty() {
        blocks.push((lang, buf.join("\n")));
    }

    let is_sql_lang = |lang: &str| {
        matches!(
            lang.split_whitespace().next().unwrap_or(""),
            "sql" | "sqlite" | "postgres" | "postgresql" | "psql" | "pgsql" | "plpgsql" | "mysql"
        )
    };
    // Prefer explicitly SQL-labelled blocks (the last one, usually the final answer).
    if let Some((_, content)) = blocks
        .iter()
        .rev()
        .find(|(l, c)| is_sql_lang(l) && !c.trim().is_empty())
    {
        return Some(content.trim().to_string());
    }
    // Otherwise accept an unlabelled/generic block only if it looks like SQL.
    for (lang, content) in blocks.iter().rev() {
        let content_trim = content.trim();
        if content_trim.is_empty() {
            continue;
        }
        if (lang.is_empty() || lang == "text" || lang == "txt")
            && crate::sql::looks_like_sql(content_trim)
        {
            return Some(content_trim.to_string());
        }
    }
    // Last resort: the whole response is a bare SQL statement.
    let whole = output.trim();
    if !whole.is_empty() && !whole.contains("```") && crate::sql::looks_like_sql(whole) {
        return Some(whole.to_string());
    }
    None
}

// ---------------------------------------------------------------------------
// Process runner
// ---------------------------------------------------------------------------

fn clean_stderr(raw: &str) -> String {
    let cleaned = sanitize_text(raw.as_bytes());
    // Collapse whitespace-only lines and trim length.
    let trimmed = cleaned.trim();
    clip_chars(trimmed, 2000)
}

/// One AI CLI invocation: tool, resolved program path, prompt, optional model
/// override, run identifier and timeout.
pub struct AiRunRequest {
    pub tool: ToolKind,
    pub program: PathBuf,
    pub prompt: String,
    pub model: Option<String>,
    pub run_id: u64,
    pub timeout: Duration,
}

/// Run one AI CLI call, streaming sanitized stdout chunks and a final result.
/// Never panics; spawn/write/exit failures become `AiResult { ok: false, .. }`.
pub async fn run_and_stream(
    request: AiRunRequest,
    mut cancel: oneshot::Receiver<()>,
    tx: mpsc::UnboundedSender<AiUpdate>,
) {
    let AiRunRequest {
        tool,
        program,
        prompt,
        model,
        run_id,
        timeout,
    } = request;
    let started = Instant::now();
    let finish = |ok: bool, exit_code: Option<i32>, error: Option<String>| AiUpdate::Done {
        run_id,
        result: AiResult {
            ok,
            exit_code,
            error,
            duration_ms: started.elapsed().as_millis() as u64,
        },
    };

    let workdir = match tempfile::Builder::new().prefix("pgrs-ai-").tempdir() {
        Ok(d) => d,
        Err(e) => {
            let _ = tx.send(finish(
                false,
                None,
                Some(format!("Could not create AI working directory: {e}")),
            ));
            return;
        }
    };
    let spec = command_spec(tool, &prompt, model.as_deref());
    let mut cmd = Command::new(&program);
    cmd.args(&spec.args)
        .current_dir(workdir.path())
        .stdin(if spec.stdin_prompt {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("NO_COLOR", "1")
        .env("CLICOLOR", "0")
        .env("TERM", "dumb")
        .kill_on_drop(true);
    // Do not leak unrelated database credentials from the user's shell into an
    // AI CLI process. AI provider credentials (e.g. ANTHROPIC_API_KEY) remain
    // available because the CLI needs them to authenticate.
    for var in [
        "PGSERVICE",
        "PGPASSWORD",
        "PGSERVICEFILE",
        "DATABASE_URL",
        "POSTGRES_PASSWORD",
        "MYSQL_PWD",
    ] {
        cmd.env_remove(var);
    }

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let _ = tx.send(finish(
                false,
                None,
                Some(format!(
                    "Could not start {} ({}): {e}",
                    tool.name(),
                    program.display()
                )),
            ));
            return;
        }
    };

    if spec.stdin_prompt
        && let Some(mut stdin) = child.stdin.take()
    {
        // If the child exits early (e.g. auth error) a broken pipe is fine;
        // the real error arrives via stderr/exit status.
        let bytes = prompt.into_bytes();
        let _ = stdin.write_all(&bytes).await;
        let _ = stdin.shutdown().await;
    }

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();

    let tx_out = tx.clone();
    let out_task = tokio::spawn(async move {
        let Some(mut stdout) = stdout else {
            return;
        };
        let mut sanitizer = OutputSanitizer::new();
        let mut buf = [0u8; 4096];
        loop {
            match stdout.read(&mut buf).await {
                Ok(0) => break,
                Ok(n) => {
                    let text = sanitizer.feed(&buf[..n]);
                    if !text.is_empty() {
                        let _ = tx_out.send(AiUpdate::Chunk { run_id, text });
                    }
                }
                Err(_) => break,
            }
        }
        let tail = sanitizer.finish();
        if !tail.is_empty() {
            let _ = tx_out.send(AiUpdate::Chunk { run_id, text: tail });
        }
    });
    let err_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        if let Some(stderr) = stderr {
            let mut limited = stderr.take(64 * 1024);
            let _ = limited.read_to_end(&mut buf).await;
        }
        String::from_utf8_lossy(&buf).into_owned()
    });

    let status = tokio::select! {
        _ = &mut cancel => {
            let _ = child.start_kill();
            let _ = child.wait().await;
            // Do not wait for pipe readers: a grandchild process may still hold
            // the pipe open. Aborting the readers closes our ends immediately.
            out_task.abort();
            err_task.abort();
            let _ = tx.send(finish(false, None, Some("Cancelled".to_string())));
            return;
        }
        _ = tokio::time::sleep(timeout.max(Duration::from_millis(1))) => {
            let _ = child.start_kill();
            let _ = child.wait().await;
            out_task.abort();
            err_task.abort();
            let _ = tx.send(finish(
                false,
                None,
                Some(format!("Timed out after {}s", timeout.as_secs().max(1))),
            ));
            return;
        }
        res = child.wait() => res,
    };
    // Wait for the stdout reader so every chunk is queued before Done.
    let _ = out_task.await;
    let stderr_raw = err_task.await.unwrap_or_default();
    drop(workdir);

    match status {
        Ok(status) if status.success() => {
            let _ = tx.send(finish(true, status.code(), None));
        }
        Ok(status) => {
            let stderr = clean_stderr(&stderr_raw);
            let msg = if stderr.is_empty() {
                format!("{} exited with {}", tool.name(), status)
            } else {
                stderr
            };
            let _ = tx.send(finish(false, status.code(), Some(msg)));
        }
        Err(e) => {
            let _ = tx.send(finish(
                false,
                None,
                Some(format!("{} failed: {e}", tool.name())),
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizer_strips_colors_osc_and_split_utf8() {
        let mut s = OutputSanitizer::new();
        let mut out = String::new();
        out.push_str(&s.feed(b"\x1b[1;32mSELECT\x1b[0m \x1b]8;;https://x\x1b\\link\x1b]8;;\x07 1"));
        // Split a 3-byte Chinese character across chunks.
        let bytes = "中文".as_bytes();
        out.push_str(&s.feed(&bytes[..2]));
        out.push_str(&s.feed(&bytes[2..]));
        out.push_str(&s.feed(b"\r\nline2\rline3\n\x1b(B"));
        out.push_str(&s.finish());
        assert_eq!(out, "SELECT link 1中文\nline2\nline3\n");
        assert!(!out.contains('\x1b'));
    }

    #[test]
    fn sanitizer_handles_csi_split_across_chunks() {
        let mut s = OutputSanitizer::new();
        let mut out = String::new();
        out.push_str(&s.feed(b"a\x1b[3"));
        out.push_str(&s.feed(b"1mb\x1b"));
        out.push_str(&s.feed(b"[0mc"));
        assert_eq!(out, "abc");
        assert_eq!(sanitize_text(b"\x1b[31mred\x1b[0m"), "red");
    }

    #[test]
    fn extract_sql_prefers_last_sql_block() {
        let text = "First try:\n```sql\nSELECT 1;\n```\nBetter:\n```sql\nSELECT id, name\nFROM users;\n```\nDone.";
        assert_eq!(extract_sql(text).unwrap(), "SELECT id, name\nFROM users;");

        let text = "Use this:\n```\nUPDATE t SET a = 1;\n```";
        assert_eq!(extract_sql(text).unwrap(), "UPDATE t SET a = 1;");

        let text = "```python\nprint('hi')\n```";
        assert!(extract_sql(text).is_none());

        let text = "SELECT 42;";
        assert_eq!(extract_sql(text).unwrap(), "SELECT 42;");

        let text = "Here is an explanation without SQL.";
        assert!(extract_sql(text).is_none());

        // Unclosed fence is still recoverable.
        let text = "```sql\nSELECT 7;";
        assert_eq!(extract_sql(text).unwrap(), "SELECT 7;");
    }

    #[test]
    fn prompt_contains_context_but_builder_has_no_secret_fields() {
        let ctx = PromptContext {
            engine: "SQLite",
            schema: "TABLE users (id INTEGER PK, name TEXT)",
            sql: "SELECT * FROM users",
            error: Some("SQLite error: no such column: nmae"),
            question: "Fix the typo",
            include_schema: true,
            include_sql: true,
            include_error: true,
            schema_max_chars: 12_000,
            extra_instructions: "",
        };
        let prompt = build_prompt(AiAction::Fix, &ctx);
        assert!(prompt.contains("Database engine: SQLite"));
        assert!(prompt.contains("TABLE users"));
        assert!(prompt.contains("SELECT * FROM users"));
        assert!(prompt.contains("no such column: nmae"));
        assert!(prompt.contains("```sql"));
        let prompt = build_prompt(
            AiAction::Ask,
            &PromptContext {
                question: "List the tables",
                sql: "",
                error: None,
                ..ctx
            },
        );
        assert!(prompt.contains("List the tables"));
    }

    #[test]
    fn prompt_respects_privacy_switches_and_extra_instructions() {
        let ctx = PromptContext {
            engine: "SQLite",
            schema: "TABLE secret_table (ssn TEXT)",
            sql: "SELECT ssn FROM secret_table",
            error: Some("SQLite error: near secret_table: syntax error"),
            question: "How do I group rows?",
            include_schema: false,
            include_sql: false,
            include_error: false,
            schema_max_chars: 12_000,
            extra_instructions: "Prefer explicit JOIN syntax.",
        };
        let prompt = build_prompt(AiAction::Ask, &ctx);
        assert!(!prompt.contains("secret_table"), "{prompt}");
        assert!(!prompt.contains("ssn"), "{prompt}");
        assert!(!prompt.contains("syntax error"), "{prompt}");
        assert!(prompt.contains("omitted by user settings"), "{prompt}");
        assert!(prompt.contains("Prefer explicit JOIN syntax."), "{prompt}");
        assert!(prompt.contains("Do not invent schema details"), "{prompt}");

        // Even when error switching is on, schema text is bounded by the setting.
        let ctx2 = PromptContext {
            schema: &"x".repeat(5000),
            schema_max_chars: 1000,
            include_schema: true,
            include_sql: true,
            include_error: true,
            extra_instructions: "",
            ..ctx
        };
        let prompt = build_prompt(AiAction::Ask, &ctx2);
        assert!(
            prompt.len() < 4000,
            "schema should be clipped to the configured limit"
        );
    }

    #[cfg(unix)]
    #[test]
    fn tool_detection_honours_explicit_executable_overrides() {
        let dir = tempfile::tempdir().unwrap();
        let fake = write_script(dir.path(), "my-opencode", "#!/bin/sh\nexit 0\n");
        let mut overrides = BTreeMap::new();
        overrides.insert("opencode".to_string(), fake.to_string_lossy().into_owned());
        overrides.insert(
            "claude".to_string(),
            "/definitely/missing/claude".to_string(),
        );
        let tools = detect_tools_with_overrides(&overrides);
        let opencode = tools.iter().find(|t| t.kind == ToolKind::Opencode).unwrap();
        assert_eq!(opencode.path.as_deref(), Some(fake.as_path()));
        let claude = tools.iter().find(|t| t.kind == ToolKind::Claude).unwrap();
        assert!(
            claude.path.is_none(),
            "invalid override must not fall back to PATH"
        );
    }

    #[test]
    fn command_specs_avoid_shell_and_hide_prompt_where_possible() {
        let spec = command_spec(ToolKind::Opencode, "SELECT 1", None);
        assert!(spec.stdin_prompt);
        assert_eq!(
            spec.args,
            vec![
                OsString::from("run"),
                OsString::from("--agent"),
                OsString::from("plan"),
                OsString::from("--format"),
                OsString::from("default")
            ]
        );
        let spec = command_spec(ToolKind::Claude, "SELECT 1", None);
        assert!(spec.stdin_prompt);
        assert!(spec.args.contains(&OsString::from("-p")));
        assert_eq!(
            spec.args.iter().rev().take(2).cloned().collect::<Vec<_>>(),
            vec![OsString::from(""), OsString::from("--tools")]
        );
        let spec = command_spec(ToolKind::Codex, "SELECT 1", None);
        assert!(!spec.stdin_prompt);
        assert_eq!(spec.args.last(), Some(&OsString::from("SELECT 1")));
        assert!(spec.args.contains(&OsString::from("read-only")));

        // Configured models are appended as a single `--model <value>` pair
        // for every tool, and the prompt/codex positional remains last.
        let spec = command_spec(
            ToolKind::Opencode,
            "SELECT 1",
            Some("anthropic/claude-sonnet-4-5"),
        );
        let pos = spec.args.iter().position(|a| a == "--model").unwrap();
        assert_eq!(
            spec.args[pos + 1],
            OsString::from("anthropic/claude-sonnet-4-5")
        );
        assert!(spec.args.contains(&OsString::from("--format")));
        assert!(spec.args.contains(&OsString::from("default")));
        assert!(spec.args.contains(&OsString::from("plan")));
        let spec = command_spec(ToolKind::Claude, "SELECT 1", Some("sonnet"));
        let pos = spec.args.iter().position(|a| a == "--model").unwrap();
        assert_eq!(spec.args[pos + 1], OsString::from("sonnet"));
        assert_eq!(
            spec.args.iter().rev().take(2).cloned().collect::<Vec<_>>(),
            vec![OsString::from(""), OsString::from("--tools")]
        );
        let spec = command_spec(ToolKind::Codex, "SELECT 1", Some("gpt-5-codex"));
        let pos = spec.args.iter().position(|a| a == "--model").unwrap();
        assert_eq!(spec.args[pos + 1], OsString::from("gpt-5-codex"));
        assert_eq!(spec.args.last(), Some(&OsString::from("SELECT 1")));
    }

    #[test]
    fn model_name_validation_rejects_unsafe_or_malformed_values() {
        assert_eq!(
            validate_model_name(" anthropic/claude-sonnet-4.5 ").unwrap(),
            "anthropic/claude-sonnet-4.5"
        );
        for ok in [
            "sonnet",
            "gpt-5-codex",
            "openrouter/openai/gpt-5",
            "llama3.2:latest",
            "model@2025-01",
        ] {
            assert!(validate_model_name(ok).is_ok(), "{ok}");
        }
        for bad in [
            "",
            "   ",
            "-p",
            "--dangerously-skip-permissions",
            "two words",
            "line\nbreak",
            "tab\there",
            "模型",
            &"x".repeat(MAX_MODEL_NAME_CHARS + 1),
        ] {
            assert!(validate_model_name(bad).is_err(), "{bad:?}");
        }
    }

    #[cfg(unix)]
    fn write_script(dir: &Path, name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(name);
        std::fs::write(&path, body).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn streams_fake_opencode_and_strips_ansi() {
        let dir = tempfile::tempdir().unwrap();
        let script = write_script(
            dir.path(),
            "opencode",
            "#!/bin/sh\ncat >/dev/null\nprintf '\\033[32mSELECT 1;\\033[0m\\n'\n",
        );
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (_cancel_tx, cancel_rx) = oneshot::channel();
        run_and_stream(
            AiRunRequest {
                tool: ToolKind::Opencode,
                program: script,
                prompt: "hello".into(),
                model: None,
                run_id: 7,
                timeout: Duration::from_secs(30),
            },
            cancel_rx,
            tx,
        )
        .await;
        let mut text = String::new();
        let mut done = None;
        while let Some(upd) = rx.recv().await {
            match upd {
                AiUpdate::Chunk { run_id, text: t } => {
                    assert_eq!(run_id, 7);
                    text.push_str(&t);
                }
                AiUpdate::Done { run_id, result } => {
                    assert_eq!(run_id, 7);
                    done = Some(result);
                }
            }
        }
        assert_eq!(text, "SELECT 1;\n");
        let done = done.unwrap();
        assert!(done.ok, "{:?}", done.error);
        assert_eq!(done.exit_code, Some(0));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn configured_model_is_passed_to_the_tool_process() {
        let dir = tempfile::tempdir().unwrap();
        let script = write_script(
            dir.path(),
            "claude",
            "#!/bin/sh\ncat >/dev/null\nprintf '%s\\n' \"$@\"\n",
        );
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (_cancel_tx, cancel_rx) = oneshot::channel();
        run_and_stream(
            AiRunRequest {
                tool: ToolKind::Claude,
                program: script,
                prompt: "hello".into(),
                model: Some("sonnet".into()),
                run_id: 12,
                timeout: Duration::from_secs(30),
            },
            cancel_rx,
            tx,
        )
        .await;
        let mut text = String::new();
        let mut done = None;
        while let Some(upd) = rx.recv().await {
            match upd {
                AiUpdate::Chunk { text: t, .. } => text.push_str(&t),
                AiUpdate::Done { result, .. } => done = Some(result),
            }
        }
        assert!(done.unwrap().ok);
        let lines: Vec<&str> = text.lines().collect();
        let pos = lines.iter().position(|l| *l == "--model").unwrap();
        assert_eq!(lines[pos + 1], "sonnet");
        assert!(lines.contains(&"-p"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn failing_tool_reports_stderr_and_kill_cleans_up() {
        let dir = tempfile::tempdir().unwrap();
        let script = write_script(
            dir.path(),
            "claude",
            "#!/bin/sh\necho 'auth failed: please login' >&2\nexit 3\n",
        );
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (_cancel_tx, cancel_rx) = oneshot::channel();
        run_and_stream(
            AiRunRequest {
                tool: ToolKind::Claude,
                program: script,
                prompt: "hello".into(),
                model: None,
                run_id: 1,
                timeout: Duration::from_secs(30),
            },
            cancel_rx,
            tx,
        )
        .await;
        let mut done = None;
        while let Some(upd) = rx.recv().await {
            if let AiUpdate::Done { result, .. } = upd {
                done = Some(result);
            }
        }
        let done = done.unwrap();
        assert!(!done.ok);
        assert_eq!(done.exit_code, Some(3), "error={:?}", done.error);
        assert!(done.error.unwrap().contains("auth failed"));

        // Cancellation path.
        let script = write_script(dir.path(), "slow", "#!/bin/sh\nsleep 5\necho late\n");
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (cancel_tx, cancel_rx) = oneshot::channel();
        let handle = tokio::spawn(run_and_stream(
            AiRunRequest {
                tool: ToolKind::Claude,
                program: script,
                prompt: "hello".into(),
                model: None,
                run_id: 2,
                timeout: Duration::from_secs(30),
            },
            cancel_rx,
            tx,
        ));
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        let _ = cancel_tx.send(());
        let _ = tokio::time::timeout(std::time::Duration::from_secs(3), handle)
            .await
            .unwrap();
        let mut done = None;
        while let Some(upd) = rx.recv().await {
            if let AiUpdate::Done { result, .. } = upd {
                done = Some(result);
            }
        }
        let done = done.unwrap();
        assert!(!done.ok);
        assert!(done.error.unwrap().contains("Cancelled"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn slow_tool_times_out_and_is_killed() {
        let dir = tempfile::tempdir().unwrap();
        let script = write_script(dir.path(), "slow", "#!/bin/sh\nsleep 5\necho late\n");
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (_cancel_tx, cancel_rx) = oneshot::channel();
        let started = std::time::Instant::now();
        run_and_stream(
            AiRunRequest {
                tool: ToolKind::Claude,
                program: script,
                prompt: "hello".into(),
                model: None,
                run_id: 9,
                timeout: Duration::from_millis(150),
            },
            cancel_rx,
            tx,
        )
        .await;
        assert!(started.elapsed() < Duration::from_secs(3));
        let mut done = None;
        while let Some(upd) = rx.recv().await {
            if let AiUpdate::Done { result, .. } = upd {
                done = Some(result);
            }
        }
        let done = done.unwrap();
        assert!(!done.ok);
        let err = done.error.unwrap();
        assert!(err.contains("Timed out"), "{err}");
    }

    #[tokio::test]
    async fn missing_program_is_reported_not_panicked() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (_cancel_tx, cancel_rx) = oneshot::channel();
        run_and_stream(
            AiRunRequest {
                tool: ToolKind::Codex,
                program: PathBuf::from("/definitely/not/a/real/codex-binary"),
                prompt: "hello".into(),
                model: None,
                run_id: 3,
                timeout: Duration::from_secs(30),
            },
            cancel_rx,
            tx,
        )
        .await;
        let mut done = None;
        while let Some(upd) = rx.recv().await {
            if let AiUpdate::Done { result, .. } = upd {
                done = Some(result);
            }
        }
        let done = done.unwrap();
        assert!(!done.ok);
        assert!(done.error.unwrap().contains("Could not start codex"));
    }

    #[test]
    fn detects_tools_returns_one_entry_per_known_tool() {
        let tools = detect_tools();
        assert_eq!(tools.len(), 3);
        assert_eq!(tools[0].kind, ToolKind::Opencode);
        assert_eq!(ToolKind::from_key("claude"), Some(ToolKind::Claude));
        assert_eq!(ToolKind::from_key("nope"), None);
    }
}
