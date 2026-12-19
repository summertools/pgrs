//! Query workspace: action toolbar, SQL editor and result set viewer.

use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Widget};

use super::grid::{self, GridKind, GridSpec};
use super::{
    C_ACCENT, C_AMBER, C_BG, C_BORDER, C_CYAN, C_DARK, C_EDITOR_LINE, C_ERROR_BG, C_FAINT, C_GREEN,
    C_MUTED, C_ORANGE, C_PANEL, C_PURPLE, C_RED, C_SELECT, C_SELECT_BRIGHT, C_SURFACE_HI, C_TEXT,
    Painter, bold, empty_state, fill_spaces, italic, panel_block, pill, put, put_raw, spinner,
};
use crate::app::{App, ConnStatus, Focus, GridCursor, Hit, HitZone, LayoutInfo};
use crate::db::QueryError;
use crate::editor::{Pos, TextEditor};
use crate::sql::{HighlightSpan, TokenKind};
use crate::text::{char_width, display_width, fit, format_count, wrap_text};

// ---------------------------------------------------------------------------
// Workspace layout
// ---------------------------------------------------------------------------

pub fn draw_query(
    frame: &mut Frame,
    app: &mut App,
    area: Rect,
    hits: &mut Vec<HitZone>,
    layout: &mut LayoutInfo,
) {
    if area.height < 4 || area.width < 12 {
        return;
    }
    let [toolbar_area, rest] =
        Layout::vertical([Constraint::Length(1), Constraint::Min(3)]).areas(area);
    draw_toolbar(frame, app, toolbar_area, hits, layout);

    let total = rest.height;
    let editor_h = if total <= 9 {
        (total / 2).max(4)
    } else {
        ((total as u32 * 42 / 100) as u16).clamp(5, total - 4)
    };
    let [editor_area, results_area] =
        Layout::vertical([Constraint::Length(editor_h), Constraint::Min(4)]).areas(rest);
    draw_editor(frame, app, editor_area, layout);
    draw_results(frame, app, results_area, hits, layout);
}

fn draw_toolbar(
    frame: &mut Frame,
    app: &App,
    area: Rect,
    hits: &mut Vec<HitZone>,
    layout: &mut LayoutInfo,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    layout.query_toolbar = Some(area);
    let running = app.query_running;
    let empty = app.editor.is_empty();
    let spin = spinner(app).to_string();
    frame.render_widget(
        Painter(|buf: &mut Buffer, area: Rect| {
            fill_spaces(buf, area, Style::default().bg(C_BG).fg(C_TEXT));
            let y = area.y;
            let end = area.right().saturating_sub(1);
            let mut x = area.x;
            // Run
            let run_label = if running {
                format!("{spin} Running…")
            } else {
                "▶ Run".to_string()
            };
            let (run_style, run_bg) = if running {
                (
                    Style::default().fg(C_AMBER).add_modifier(bold()),
                    super::C_WARN_BG,
                )
            } else {
                (Style::default().fg(C_DARK).add_modifier(bold()), C_ACCENT)
            };
            if let Some(rect) = pill(buf, x, y, end, &run_label, run_style, run_bg) {
                hits.push(HitZone {
                    rect,
                    hit: Hit::RunQuery,
                });
                x = rect.right() + 1;
            }
            // Save
            let save_style = if empty {
                Style::default().fg(C_FAINT)
            } else {
                Style::default().fg(C_TEXT)
            };
            if let Some(rect) = pill(buf, x, y, end, "Save", save_style, C_SURFACE_HI) {
                hits.push(HitZone {
                    rect,
                    hit: Hit::SaveSnippet,
                });
                x = rect.right() + 1;
            }
            // AI toggle is only offered in the toolbar when AI is enabled in Settings.
            if app.ai_enabled() {
                let (ai_style, ai_bg) = if app.ai.open {
                    (Style::default().fg(C_PURPLE).add_modifier(bold()), C_SELECT)
                } else {
                    (Style::default().fg(C_MUTED), C_SURFACE_HI)
                };
                if let Some(rect) = pill(buf, x, y, end, "✦ AI", ai_style, ai_bg) {
                    hits.push(HitZone {
                        rect,
                        hit: Hit::ToggleAi,
                    });
                    x = rect.right() + 1;
                }
            }
            // Clear
            let clear_style = if empty {
                Style::default().fg(C_FAINT)
            } else {
                Style::default().fg(C_TEXT)
            };
            if let Some(rect) = pill(buf, x, y, end, "Clear", clear_style, C_SURFACE_HI) {
                hits.push(HitZone {
                    rect,
                    hit: Hit::ClearEditor,
                });
                x = rect.right() + 1;
            }
            // Refresh schema
            if let Some(rect) = pill(
                buf,
                x,
                y,
                end,
                "⟳ Schema",
                Style::default().fg(C_MUTED),
                C_SURFACE_HI,
            ) {
                hits.push(HitZone {
                    rect,
                    hit: Hit::RefreshSchema,
                });
                x = rect.right() + 1;
            }
            // Right-side context hint: only draw it when a complete short
            // variant fits, so we never leave a dangling "…" at narrow widths.
            let remain = end.saturating_sub(x + 1) as usize;
            if remain >= 10 {
                let hint = if app.schema_loading {
                    format!("{} syncing schema…", spinner(app))
                } else if !app.ai_enabled() {
                    "F5 run · Ctrl+S save".to_string()
                } else if app.ai.open {
                    "F5 run · F2 AI · Ctrl+S".to_string()
                } else {
                    "F5 run · Ctrl+S · F2 AI".to_string()
                };
                let candidates = if app.ai_enabled() {
                    [hint.as_str(), "F5 run · F2 AI", "F5 run"]
                } else {
                    [hint.as_str(), "F5 run · Ctrl+S save", "F5 run"]
                };
                if let Some(chosen) = candidates
                    .iter()
                    .find(|c| !c.is_empty() && display_width(c) <= remain)
                    .copied()
                {
                    let w = display_width(chosen) as u16;
                    put_raw(
                        buf,
                        end.saturating_sub(w),
                        y,
                        w,
                        chosen,
                        Style::default().fg(C_FAINT).bg(C_BG),
                    );
                }
            }
        }),
        area,
    );
}

// ---------------------------------------------------------------------------
// Editor
// ---------------------------------------------------------------------------

fn pos_le(a: Pos, b: Pos) -> bool {
    a.row < b.row || (a.row == b.row && a.col <= b.col)
}

fn in_selection(row: usize, col: usize, bounds: Option<(Pos, Pos)>) -> bool {
    let Some((start, end)) = bounds else {
        return false;
    };
    let p = Pos { row, col };
    pos_le(start, p) && !pos_le(end, p)
}

struct SpanBuilder {
    spans: Vec<Span<'static>>,
    run: String,
    style: Option<Style>,
}

impl SpanBuilder {
    fn new(cap: usize) -> Self {
        Self {
            spans: Vec::with_capacity(cap),
            run: String::new(),
            style: None,
        }
    }

    fn flush(&mut self) {
        if let Some(style) = self.style.take()
            && !self.run.is_empty()
        {
            let text = std::mem::take(&mut self.run);
            self.spans.push(Span::styled(text, style));
        }
    }

    fn push(&mut self, ch: char, style: Style) {
        if self.style != Some(style) {
            self.flush();
            self.style = Some(style);
        }
        self.run.push(ch);
    }

    fn finish(mut self) -> Vec<Span<'static>> {
        self.flush();
        self.spans
    }
}

fn token_style(kind: TokenKind, bg: Color) -> Style {
    let base = Style::default().bg(bg);
    match kind {
        TokenKind::Keyword => base.fg(C_PURPLE).add_modifier(bold()),
        TokenKind::Function => base.fg(C_CYAN),
        TokenKind::String => base.fg(C_GREEN),
        TokenKind::Number => base.fg(C_ORANGE),
        TokenKind::Comment => base.fg(C_FAINT).add_modifier(italic()),
        TokenKind::Operator => base.fg(C_CYAN),
        TokenKind::Punctuation => base.fg(C_MUTED),
        TokenKind::QuotedIdent => base.fg(C_AMBER),
        TokenKind::Identifier | TokenKind::Whitespace => base.fg(C_TEXT),
    }
}

#[allow(clippy::too_many_arguments)]
fn build_editor_spans(
    line: &str,
    tokens: &[HighlightSpan],
    editor: &TextEditor,
    row_idx: usize,
    line_bg: Color,
    focused: bool,
    scroll_col: usize,
    text_width: usize,
    ai_enabled: bool,
) -> Vec<Span<'static>> {
    let chars: Vec<char> = line.chars().collect();
    let mut kinds = vec![TokenKind::Whitespace; chars.len()];
    for span in tokens {
        for kind in kinds
            .iter_mut()
            .take(span.end.min(chars.len()))
            .skip(span.start)
        {
            *kind = span.kind;
        }
    }
    let selection = editor.selection_bounds();
    let cursor_here = editor.row == row_idx;
    let cursor_style = Style::default()
        .fg(C_DARK)
        .bg(C_ACCENT)
        .add_modifier(bold());
    let mut sb = SpanBuilder::new(chars.len() + 2);
    let mut cell_x = 0usize;
    for (ci, ch) in chars.iter().enumerate() {
        let cw = char_width(*ch).max(1);
        let start = cell_x;
        cell_x += cw;
        if start < scroll_col || cell_x <= scroll_col {
            continue;
        }
        let dx = start - scroll_col;
        if dx >= text_width {
            break;
        }
        let mut st = token_style(kinds[ci], line_bg);
        if in_selection(row_idx, ci, selection) {
            st = st.bg(if focused { C_SELECT_BRIGHT } else { C_SELECT });
        }
        if focused && cursor_here && ci == editor.col {
            st = cursor_style;
        }
        sb.push(*ch, st);
    }
    if focused && cursor_here && editor.col >= chars.len() {
        let cx = editor.cursor_visual_col();
        if cx >= scroll_col && cx - scroll_col < text_width {
            sb.push(' ', cursor_style);
        }
    }
    if editor.is_empty() && row_idx == 0 {
        let hint: &str = if text_width >= 64 {
            " Write SQL here · F5 run · Ctrl+S save · Ctrl+P commands"
        } else if text_width >= 38 {
            if ai_enabled {
                " Write SQL · F5 run · Ctrl+S · F2 AI"
            } else {
                " Write SQL · F5 run · Ctrl+S save"
            }
        } else {
            " Write SQL · F5 run"
        };
        for ch in hint.chars() {
            sb.push(
                ch,
                Style::default()
                    .fg(C_FAINT)
                    .bg(line_bg)
                    .add_modifier(italic()),
            );
        }
    }
    sb.finish()
}

fn draw_editor(frame: &mut Frame, app: &mut App, area: Rect, layout: &mut LayoutInfo) {
    layout.editor_panel = Some(area);
    layout.editor_gutter = None;
    if area.width < 6 || area.height < 3 {
        layout.editor_text = None;
        return;
    }
    let focused = app.focus == Focus::Editor;
    let kind_label = app
        .active_conn
        .as_deref()
        .and_then(|id| app.data.connection(id))
        .map(|c| c.kind.label())
        .unwrap_or("No database");
    let left = Line::from(vec![
        Span::styled(
            " SQL Editor ",
            Style::default().fg(C_TEXT).add_modifier(bold()),
        ),
        Span::styled(format!("· {kind_label} "), Style::default().fg(C_FAINT)),
    ]);
    let pos_color = if focused { C_ACCENT } else { C_MUTED };
    let right = Line::from(vec![
        Span::styled(" Ln ", Style::default().fg(C_FAINT)),
        Span::styled(
            format!("{}", app.editor.row + 1),
            Style::default().fg(pos_color).add_modifier(bold()),
        ),
        Span::styled(", Col ", Style::default().fg(C_FAINT)),
        Span::styled(
            format!("{} ", app.editor.col + 1),
            Style::default().fg(pos_color).add_modifier(bold()),
        ),
    ]);
    let block = panel_block(left, Some(right), focused, C_PANEL);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        layout.editor_text = None;
        return;
    }
    let digits = app.editor.lines.len().max(1).to_string().len().max(2) as u16;
    let gutter = digits + 2;
    if inner.width <= gutter + 2 {
        layout.editor_text = None;
        return;
    }
    layout.editor_gutter = Some(Rect::new(inner.x, inner.y, gutter, inner.height));
    let text_w = inner.width - gutter;
    let visible_rows = inner.height as usize;
    app.editor.page_rows = visible_rows;
    app.editor.ensure_visible(visible_rows, text_w as usize);
    let scroll_row = app.editor.scroll_row;
    let scroll_col = app.editor.scroll_col;
    let highlights = crate::sql::highlight_lines(&app.editor.lines);

    frame.render_widget(
        Painter(|buf: &mut Buffer, _area: Rect| {
            let editor = &app.editor;
            for r in 0..visible_rows {
                let row_idx = scroll_row + r;
                let y = inner.y + r as u16;
                if row_idx >= editor.lines.len() {
                    break;
                }
                let current = row_idx == editor.row;
                let line_bg = if current && focused {
                    C_EDITOR_LINE
                } else {
                    C_PANEL
                };
                if line_bg != C_PANEL {
                    super::set_bg(buf, Rect::new(inner.x, y, inner.width, 1), line_bg);
                }
                // line number + separator
                let num = (row_idx + 1).to_string();
                let num_style = if current {
                    Style::default()
                        .fg(C_ACCENT)
                        .bg(line_bg)
                        .add_modifier(bold())
                } else {
                    Style::default().fg(C_FAINT).bg(line_bg)
                };
                super::put_right(buf, inner.x, y, digits, &num, num_style);
                put_raw(
                    buf,
                    inner.x + digits,
                    y,
                    1,
                    "│",
                    Style::default().fg(C_BORDER).bg(line_bg),
                );
                let tokens = highlights.get(row_idx).map(|v| v.as_slice()).unwrap_or(&[]);
                let spans = build_editor_spans(
                    &editor.lines[row_idx],
                    tokens,
                    editor,
                    row_idx,
                    line_bg,
                    focused,
                    scroll_col,
                    text_w as usize,
                    app.ai_enabled(),
                );
                if !spans.is_empty() {
                    let line = Line::from(spans);
                    let rect = Rect::new(inner.x + gutter, y, text_w, 1);
                    Widget::render(Paragraph::new(line), rect, buf);
                }
            }
        }),
        inner,
    );
    layout.editor_text = Some(Rect::new(inner.x + gutter, inner.y, text_w, inner.height));
}

// ---------------------------------------------------------------------------
// Results
// ---------------------------------------------------------------------------

fn format_query_error(err: &QueryError) -> String {
    let mut out = String::new();
    if let Some(idx) = err.statement_index {
        out.push_str(&format!("Statement {}: ", idx + 1));
    }
    out.push_str(err.message.trim());
    if let Some(stmt) = &err.statement {
        out.push_str(&format!("\nSQL: {stmt}"));
    }
    out
}

fn draw_results(
    frame: &mut Frame,
    app: &mut App,
    area: Rect,
    hits: &mut Vec<HitZone>,
    layout: &mut LayoutInfo,
) {
    layout.results = Some(area);
    if area.width < 8 || area.height < 3 {
        return;
    }
    let focused = app.focus == Focus::Results;
    let mut title_spans: Vec<Span<'static>> = vec![Span::styled(
        " Results ",
        Style::default().fg(C_TEXT).add_modifier(bold()),
    )];
    let mut right_text = String::new();
    if let Some(outcome) = &app.outcome {
        if !outcome.results.is_empty() {
            let n = outcome.results.len();
            title_spans.push(Span::styled(
                format!(
                    "· {} result{} · {} ",
                    n,
                    if n == 1 { "" } else { "s" },
                    crate::text::format_duration_ms(outcome.elapsed_ms)
                ),
                Style::default().fg(C_FAINT),
            ));
            let active = app.active_result.min(n - 1);
            if let Some(res) = outcome.results.get(active) {
                if res.truncated {
                    title_spans.push(Span::styled(
                        "· truncated ",
                        Style::default().fg(C_AMBER).add_modifier(bold()),
                    ));
                }
                right_text = if res.is_tabular() {
                    let rows = res.rows.len();
                    format!(
                        " {} {} × {} {} ",
                        format_count(rows as u64),
                        if rows == 1 { "row" } else { "rows" },
                        res.columns.len(),
                        if res.columns.len() == 1 {
                            "col"
                        } else {
                            "cols"
                        }
                    )
                } else {
                    match res.rows_affected {
                        Some(0) => " statement executed ".to_string(),
                        Some(n) => format!(" {} rows affected ", format_count(n)),
                        None => " done ".to_string(),
                    }
                };
            }
            if outcome.error.is_some() {
                // Earlier statements in the script succeeded; surface the
                // partial failure in the title as well as the footer.
                title_spans.push(Span::styled(
                    "· error ",
                    Style::default().fg(C_AMBER).add_modifier(bold()),
                ));
            }
        } else if outcome.error.is_some() {
            title_spans.push(Span::styled(
                "· failed ",
                Style::default().fg(C_RED).add_modifier(bold()),
            ));
            right_text = " error ".to_string();
        }
    } else if !app.query_running {
        title_spans.push(Span::styled("· idle ", Style::default().fg(C_FAINT)));
    }
    if app.query_running {
        title_spans.push(Span::styled(
            format!("{} running… ", spinner(app)),
            Style::default().fg(C_AMBER).add_modifier(bold()),
        ));
    }
    let right = if right_text.is_empty() {
        None
    } else {
        Some(Line::from(Span::styled(
            right_text,
            Style::default().fg(C_FAINT),
        )))
    };
    let block = panel_block(Line::from(title_spans), right, focused, C_PANEL);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    frame.render_widget(
        Painter(|buf: &mut Buffer, _area: Rect| {
            draw_results_inner(buf, app, inner, hits);
        }),
        inner,
    );
}

fn draw_results_inner(buf: &mut Buffer, app: &mut App, inner: Rect, hits: &mut Vec<HitZone>) {
    if app.query_running && app.outcome.is_none() {
        let spin = spinner(app).to_string();
        empty_state(buf, inner, &spin, C_ACCENT, "Running query…", &[], "");
        return;
    }
    if app.outcome.is_none() {
        draw_query_empty_state(buf, inner, app);
        return;
    }

    // Split error and results without holding a mutable borrow across calls.
    let result_len = app.outcome.as_ref().map(|o| o.results.len()).unwrap_or(0);
    if result_len == 0 {
        let (err_msg, elapsed) = match app.outcome.as_ref() {
            Some(o) => (o.error.as_ref().map(format_query_error), o.elapsed_ms),
            None => (None, 0),
        };
        if let Some(msg) = err_msg {
            fill_spaces(buf, inner, Style::default().bg(C_ERROR_BG));
            let guidance = if app.ai_enabled() {
                "Press F2 and choose Fix to ask the AI assistant for a corrected query, or edit the SQL and press F5."
            } else {
                "Edit the SQL in the editor above and press F5 to run again. Ctrl+P lists every command."
            };
            let lines = vec![msg, guidance.to_string()];
            empty_state(buf, inner, "✕", C_RED, "Query failed", &lines, "");
        } else {
            empty_state(
                buf,
                inner,
                "·",
                C_FAINT,
                "Nothing to execute",
                &["The script contained no executable statements.".to_string()],
                "",
            );
        }
        let _ = elapsed;
        return;
    }

    let mut content = inner;
    if result_len > 1 {
        let active = app.active_result.min(result_len - 1);
        let tab_rect = Rect::new(content.x, content.y, content.width, 1);
        draw_result_tabs(buf, tab_rect, app, active, hits);
        content.y += 1;
        content.height = content.height.saturating_sub(1);
    }

    // Error footer for partially successful multi-statement scripts.
    let (footer_lines, footer_truncated) = match app.outcome.as_ref().and_then(|o| o.error.as_ref())
    {
        Some(err) if content.height > 1 => {
            let msg = format_query_error(err);
            let wrapped = wrap_text(&msg, content.width.saturating_sub(4).max(1) as usize);
            let max_lines = 4usize.min(content.height.saturating_sub(1) as usize).max(1);
            let truncated = wrapped.len() > max_lines;
            let lines: Vec<String> = wrapped.into_iter().take(max_lines).collect();
            (lines, truncated)
        }
        _ => (Vec::new(), false),
    };
    let footer_h = footer_lines.len().min(u16::MAX as usize) as u16;
    if footer_h > 0 {
        content.height = content.height.saturating_sub(footer_h);
    }
    let active = app.active_result.min(result_len - 1);
    if content.height > 0 {
        let tabular = app
            .outcome
            .as_ref()
            .and_then(|o| o.results.get(active))
            .map(|r| r.is_tabular())
            .unwrap_or(false);
        if !tabular {
            let (affected_txt, preview, elapsed, truncated) =
                match app.outcome.as_ref().and_then(|o| o.results.get(active)) {
                    Some(res) => (
                        match res.rows_affected {
                            Some(0) => "Statement executed successfully".to_string(),
                            Some(n) => format!(
                                "{} row{} affected",
                                format_count(n),
                                if n == 1 { "" } else { "s" }
                            ),
                            None => "Statement completed".to_string(),
                        },
                        res.statement_preview.clone(),
                        app.outcome.as_ref().map(|o| o.elapsed_ms).unwrap_or(0),
                        res.truncated,
                    ),
                    None => (String::new(), String::new(), 0, false),
                };
            let _ = truncated;
            draw_command_result(buf, content, &affected_txt, &preview, elapsed);
        } else if let Some(outcome) = app.outcome.as_ref() {
            let res_columns = &outcome.results[active].columns;
            let res_rows = &outcome.results[active].rows;
            let empty_message = "0 rows returned";
            if app.result_cursors.len() < result_len {
                app.result_cursors.resize(result_len, GridCursor::default());
            }
            let focused = app.focus == Focus::Results;
            let cursor = &mut app.result_cursors[active];
            let info = grid::draw_grid(
                buf,
                content,
                GridSpec {
                    columns: res_columns,
                    rows: res_rows,
                    cursor,
                    focused,
                    sort: None,
                    start_row_number: 1,
                    empty_message,
                    kind: GridKind::Result { tab: active },
                },
                hits,
            );
            app.results_page_rows = info.viewport_rows.max(1);
        }
    }
    if footer_h > 0 {
        let footer_rect = Rect::new(inner.x, inner.bottom() - footer_h, inner.width, footer_h);
        draw_error_footer(buf, footer_rect, &footer_lines, footer_truncated);
    }
}

fn draw_query_empty_state(buf: &mut Buffer, inner: Rect, app: &App) {
    match &app.conn_status {
        ConnStatus::Connecting => {
            let spin = spinner(app).to_string();
            empty_state(
                buf,
                inner,
                &spin,
                C_AMBER,
                "Connecting to database…",
                &["Establishing the session and loading its schema.".to_string()],
                "",
            );
        }
        ConnStatus::Failed(msg) => {
            fill_spaces(buf, inner, Style::default().bg(C_ERROR_BG));
            let lines = vec![
                fit(msg.lines().next().unwrap_or(msg.as_str()), 160),
                "Click the connection again in the sidebar to retry, or edit it with e after F4."
                    .to_string(),
            ];
            empty_state(buf, inner, "✕", C_RED, "Connection failed", &lines, "");
        }
        _ => {
            if app.session.is_some() {
                let footer = if app.ai_enabled() {
                    "F2 AI assistant · Ctrl+P commands · F1 shortcuts"
                } else {
                    "Ctrl+P commands · F1 shortcuts"
                };
                empty_state(
                    buf,
                    inner,
                    "▤",
                    C_ACCENT,
                    "Ready to query",
                    &[
                        "Write SQL in the editor above, then press F5 or click ▶ Run.".to_string(),
                        "Select a cell and press Enter for full row details; y copies it."
                            .to_string(),
                        "Nothing leaves this machine unless you explicitly run an AI action."
                            .to_string(),
                    ],
                    footer,
                );
            } else {
                empty_state(
                    buf,
                    inner,
                    "◈",
                    C_ACCENT,
                    "No database connected",
                    &[
                        "Pick a connection in the left sidebar, or press Ctrl+P → Connect."
                            .to_string(),
                        "Saved SQL is available in the sidebar's Saved tab.".to_string(),
                    ],
                    "Ctrl+P commands · F4 sidebar · F1 help",
                );
            }
        }
    }
}

fn draw_result_tabs(
    buf: &mut Buffer,
    rect: Rect,
    app: &App,
    active: usize,
    hits: &mut Vec<HitZone>,
) {
    let Some(outcome) = app.outcome.as_ref() else {
        return;
    };
    let mut x = rect.x;
    let end = rect.right();
    for (i, res) in outcome.results.iter().enumerate() {
        if x >= end {
            break;
        }
        let tag = if res.is_tabular() {
            let rows = res.rows.len();
            format!(
                "{} · {} {}",
                i + 1,
                format_count(rows as u64),
                if rows == 1 { "row" } else { "rows" }
            )
        } else {
            match res.rows_affected {
                Some(0) => format!("{} · OK", i + 1),
                Some(n) => format!("{} · {} affected", i + 1, format_count(n)),
                None => format!("{} · done", i + 1),
            }
        };
        let label = fit(&tag, 22);
        let is_active = i == active;
        let style = if is_active {
            Style::default().fg(C_ACCENT).add_modifier(bold())
        } else {
            Style::default().fg(C_MUTED)
        };
        let bg = if is_active { C_SELECT } else { C_SURFACE_HI };
        if let Some(r) = pill(buf, x, rect.y, end, &label, style, bg) {
            hits.push(HitZone {
                rect: r,
                hit: Hit::ResultTab(i),
            });
            x = r.right() + 1;
        } else {
            break;
        }
    }
}

fn draw_error_footer(buf: &mut Buffer, rect: Rect, lines: &[String], truncated: bool) {
    fill_spaces(buf, rect, Style::default().bg(C_ERROR_BG));
    for (i, line) in lines.iter().enumerate() {
        let y = rect.y + i as u16;
        if y >= rect.bottom() {
            break;
        }
        let prefix = if i == 0 { " ✕ " } else { "   " };
        put_raw(
            buf,
            rect.x,
            y,
            3,
            prefix,
            Style::default()
                .fg(C_RED)
                .bg(C_ERROR_BG)
                .add_modifier(bold()),
        );
        let mut text = line.clone();
        if i + 1 == lines.len() && truncated {
            text.push('…');
        }
        put(
            buf,
            rect.x + 3,
            y,
            rect.width.saturating_sub(4),
            &text,
            Style::default()
                .fg(Color::Rgb(254, 202, 202))
                .bg(C_ERROR_BG),
        );
    }
}

fn draw_command_result(
    buf: &mut Buffer,
    area: Rect,
    affected: &str,
    preview: &str,
    elapsed_ms: u64,
) {
    if area.width < 8 || area.height == 0 {
        return;
    }
    let lines: Vec<Line<'static>> = vec![
        Line::from(Span::styled(
            "✓  Query OK",
            Style::default().fg(C_GREEN).add_modifier(bold()),
        )),
        Line::from(""),
        Line::from(Span::styled(
            affected.to_string(),
            Style::default().fg(C_TEXT).add_modifier(bold()),
        )),
        Line::from(Span::styled(
            crate::text::format_duration_ms(elapsed_ms).to_string(),
            Style::default().fg(C_FAINT),
        )),
        Line::from(""),
        Line::from(Span::styled(
            format!("› {}", fit(preview, area.width.saturating_sub(6) as usize)),
            Style::default().fg(C_MUTED).add_modifier(italic()),
        )),
    ];
    let h = lines.len() as u16;
    let y0 = area.y + area.height.saturating_sub(h) / 2;
    let para = Paragraph::new(lines).alignment(Alignment::Center);
    Widget::render(
        para,
        Rect::new(area.x, y0, area.width, h.min(area.height)),
        buf,
    );
}
