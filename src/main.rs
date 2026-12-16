use std::io::{self, IsTerminal, Write};
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use clap::Parser;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::cursor::Show;
use ratatui::crossterm::event::{
    self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyEventKind,
};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use tokio::sync::mpsc;

use pgrs::app::{App, AppEvent};
use pgrs::vault::{default_vault_path, expand_tilde};
use pgrs::{ui, vault};

/// pgrs — a secure, elegant terminal SQL client for PostgreSQL and SQLite.
#[derive(Parser, Debug)]
#[command(name = "pgrs", version, about, long_about = None)]
struct Cli {
    /// Path to the encrypted vault file (default: ~/.config/pgrs/vault.pgv)
    #[arg(long, value_name = "PATH")]
    vault: Option<PathBuf>,

    /// Disable mouse capture (native terminal selection works without Shift)
    #[arg(long)]
    no_mouse: bool,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    if !io::stdout().is_terminal() || !io::stdin().is_terminal() {
        anyhow::bail!(
            "pgrs is an interactive terminal UI. Run it directly in a terminal (not piped or in a non-TTY)."
        );
    }
    let vault_path = match cli.vault {
        Some(p) => {
            let expanded = expand_tilde(&p.to_string_lossy());
            if expanded.is_absolute() {
                expanded
            } else {
                std::env::current_dir()
                    .context("Could not determine the current directory")?
                    .join(expanded)
            }
        }
        None => default_vault_path(),
    };
    let no_mouse = cli.no_mouse;

    // Make panics restore the terminal before the default hook prints.
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore_terminal();
        default_hook(info);
    }));

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("Could not start async runtime")?;
    let result = runtime.block_on(run(vault_path, no_mouse));
    // Terminal cleanup already happened inside `run` (TerminalGuard). Bound
    // shutdown so a stuck blocking SQLite query cannot keep the process alive
    // after the user has confirmed quitting.
    runtime.shutdown_timeout(Duration::from_millis(700));
    result
}

struct TerminalGuard;

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        restore_terminal();
    }
}

const MOUSE_ENABLE: &[u8] = b"\x1b[?1000h\x1b[?1002h\x1b[?1006h";
const MOUSE_DISABLE: &[u8] = b"\x1b[?1006l\x1b[?1002l\x1b[?1000l";

fn restore_terminal() {
    let _ = disable_raw_mode();
    let mut out = io::stdout();
    let _ = execute!(out, DisableBracketedPaste, LeaveAlternateScreen, Show);
    let _ = out.write_all(MOUSE_DISABLE);
    let _ = out.flush();
}

fn write_osc52(text: &str) -> io::Result<()> {
    let encoded = B64.encode(text.as_bytes());
    let mut out = io::stdout().lock();
    out.write_all(b"\x1b]52;c;")?;
    out.write_all(encoded.as_bytes())?;
    out.write_all(b"\x07")?;
    out.flush()
}

fn tick_needs_redraw(app: &App, had_toast: bool, previous_minute: i64) -> bool {
    use pgrs::app::{ConnStatus, NavTab, Overlay};
    // Active animations / spinners.
    if app.query_running
        || app.ai.running
        || app.schema_loading
        || !app.running_jobs.is_empty()
        || matches!(app.conn_status, ConnStatus::Connecting)
    {
        return true;
    }
    if let Some(Overlay::ConnectionForm(form)) = &app.overlay {
        if form.testing.is_some() {
            return true;
        }
    }
    // A toast just expired; draw once to clear it from the status bar.
    if had_toast && app.toast.is_none() {
        return true;
    }
    // Relative "next run" labels change on minute boundaries.
    if app.nav == NavTab::Backups
        && app.is_unlocked()
        && app.now.div_euclid(60) != previous_minute
    {
        return true;
    }
    false
}

async fn run(vault_path: PathBuf, no_mouse: bool) -> Result<()> {
    // Best-effort check for an unreadable/odd vault before touching the terminal.
    if let Ok(meta) = std::fs::metadata(&vault_path) {
        if !meta.is_file() {
            anyhow::bail!(
                "Vault path exists but is not a regular file: {}",
                vault_path.display()
            );
        }
    }

    enable_raw_mode().context("Could not enable raw mode")?;
    let guard = TerminalGuard;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableBracketedPaste)
        .context("Could not enter the alternate screen")?;
    if !no_mouse {
        // Enable click + drag + SGR coordinates, but deliberately NOT any-event
        // motion tracking (1003): pgrs does not need hover events, and they
        // would flood the event loop (and force redraws) whenever the mouse moves.
        stdout
            .write_all(MOUSE_ENABLE)
            .and_then(|_| stdout.flush())
            .context("Could not enable mouse reporting")?;
    }
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend).context("Could not initialize terminal")?;
    terminal.clear()?;

    let (tx, mut rx) = mpsc::unbounded_channel::<AppEvent>();

    // Dedicated blocking reader thread: crossterm's `event::read` blocks, and
    // tokio's select can then wait on both input and background DB/AI events.
    let tx_input = tx.clone();
    let reader = std::thread::Builder::new()
        .name("pgrs-input".into())
        .spawn(move || {
            loop {
                match event::read() {
                    Ok(ev) => {
                        if let Event::Key(k) = &ev {
                            if k.kind == KeyEventKind::Release {
                                continue;
                            }
                        }
                        if tx_input.send(AppEvent::Term(ev)).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        })
        .context("Could not start input reader thread")?;

    let mut app = App::new(vault_path, tx, no_mouse);
    let mut ticker = tokio::time::interval(Duration::from_millis(120));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let mut redraw = true;
    loop {
        if redraw {
            terminal.draw(|frame| ui::draw(frame, &mut app))?;
            redraw = false;
            if let Some(text) = app.pending_clipboard.take() {
                if let Err(e) = write_osc52(&text) {
                    app.toast_error(format!("Clipboard write failed: {e}"));
                    redraw = true;
                }
            }
            if app.quit {
                break;
            }
        }

        // Tick only keeps clocks/spinners/scheduler fresh; idle frames without
        // animations are skipped entirely to keep CPU usage near zero.
        let (next_event, from_tick) = tokio::select! {
            biased;
            maybe = rx.recv() => match maybe {
                Some(ev) => (ev, false),
                None => break,
            },
            _ = ticker.tick() => (AppEvent::Tick, true),
        };
        let had_toast = app.toast.is_some();
        let prev_minute = app.now.div_euclid(60);
        app.handle_event(next_event);
        if app.quit {
            break;
        }
        if !from_tick || tick_needs_redraw(&app, had_toast, prev_minute) {
            redraw = true;
        }
    }

    drop(guard);
    drop(reader);
    Ok(())
}

// Keep the vault module referenced so future CLI subcommands can reuse path helpers.
#[allow(dead_code)]
fn _default_vault_name() -> &'static str {
    let _ = vault::VAULT_FORMAT;
    "vault.pgv"
}

