//! Terminal UI: palette, shared drawing helpers, root layout, header, sidebar
//! and status bar. Workspace panels live in the sibling modules.

pub mod ai;
pub mod backups;
pub mod data;
pub mod grid;
pub mod overlays;
pub mod query;

use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Paragraph, Widget, Wrap};

use crate::app::{
    App, ConnStatus, Focus, Hit, HitZone, LayoutInfo, NavTab, Overlay, SidebarSection, SidebarTab,
};
use crate::editor::{Input, TextEditor};
use crate::text::{char_width, display_width, fit, format_count, wrap_text};

// ---------------------------------------------------------------------------
// Palette
// ---------------------------------------------------------------------------

pub const C_BG: Color = Color::Rgb(8, 12, 18);
pub const C_PANEL: Color = Color::Rgb(11, 17, 27);
pub const C_SIDEBAR: Color = Color::Rgb(10, 15, 23);
pub const C_SURFACE: Color = Color::Rgb(15, 22, 33);
pub const C_SURFACE_HI: Color = Color::Rgb(22, 32, 47);
pub const C_ELEVATED: Color = Color::Rgb(17, 26, 39);
pub const C_ROW_ALT: Color = Color::Rgb(12, 18, 28);
/// Faint full-row highlight under the active grid cursor row.
pub const C_ROW_SELECT: Color = Color::Rgb(17, 29, 48);
pub const C_SELECT: Color = Color::Rgb(24, 40, 62);
pub const C_SELECT_BRIGHT: Color = Color::Rgb(32, 60, 98);
pub const C_EDITOR_LINE: Color = Color::Rgb(15, 23, 36);
pub const C_BORDER: Color = Color::Rgb(34, 47, 65);
pub const C_BORDER_FOCUS: Color = Color::Rgb(88, 156, 255);
pub const C_ACCENT: Color = Color::Rgb(96, 165, 250);
pub const C_ACCENT_STRONG: Color = Color::Rgb(59, 130, 246);
pub const C_CYAN: Color = Color::Rgb(103, 232, 249);
pub const C_PURPLE: Color = Color::Rgb(192, 132, 252);
pub const C_GREEN: Color = Color::Rgb(74, 222, 128);
pub const C_AMBER: Color = Color::Rgb(251, 191, 36);
pub const C_ORANGE: Color = Color::Rgb(251, 146, 60);
pub const C_RED: Color = Color::Rgb(248, 113, 113);
pub const C_TEXT: Color = Color::Rgb(226, 232, 240);
pub const C_MUTED: Color = Color::Rgb(148, 163, 184);
pub const C_FAINT: Color = Color::Rgb(86, 102, 124);
pub const C_DARK: Color = Color::Rgb(7, 11, 17);
pub const C_ERROR_BG: Color = Color::Rgb(46, 18, 26);
pub const C_SUCCESS_BG: Color = Color::Rgb(15, 42, 32);
pub const C_WARN_BG: Color = Color::Rgb(48, 36, 14);

pub const SPINNER: [&str; 8] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧"];

pub fn spinner(app: &App) -> &'static str {
    SPINNER[(app.tick_count as usize) % SPINNER.len()]
}

pub fn bold() -> Modifier {
    Modifier::BOLD
}

pub fn italic() -> Modifier {
    Modifier::ITALIC
}

// ---------------------------------------------------------------------------
// Shared drawing helpers
// ---------------------------------------------------------------------------

/// A tiny widget that lets us draw directly into the buffer.
pub struct Painter<F>(pub F);

impl<F> Widget for Painter<F>
where
    F: FnOnce(&mut Buffer, Rect),
{
    fn render(self, area: Rect, buf: &mut Buffer) {
        (self.0)(buf, area)
    }
}

pub fn in_rect(r: Rect, x: u16, y: u16) -> bool {
    r.width > 0 && r.height > 0 && x >= r.x && x < r.x + r.width && y >= r.y && y < r.y + r.height
}

/// Write text clipped to `max_w` cells without adding an ellipsis.
pub fn put_raw(buf: &mut Buffer, x: u16, y: u16, max_w: u16, text: &str, style: Style) -> u16 {
    if max_w == 0 {
        return 0;
    }
    let area = buf.area;
    if y < area.y || y >= area.bottom() || x < area.x || x >= area.right() {
        return 0;
    }
    let w = max_w.min(area.right().saturating_sub(x));
    let (nx, _) = buf.set_stringn(x, y, text, w as usize, style);
    nx.saturating_sub(x)
}

/// Write text fitted to `max_w` cells, adding `…` when it does not fit.
pub fn put(buf: &mut Buffer, x: u16, y: u16, max_w: u16, text: &str, style: Style) -> u16 {
    if max_w == 0 {
        return 0;
    }
    let fitted = fit(text, max_w as usize);
    put_raw(buf, x, y, max_w, &fitted, style)
}

pub fn put_right(buf: &mut Buffer, x: u16, y: u16, width: u16, text: &str, style: Style) -> u16 {
    if width == 0 {
        return 0;
    }
    let fitted = fit(text, width as usize);
    let w = display_width(&fitted) as u16;
    let start = x + width.saturating_sub(w);
    put_raw(buf, start, y, w, &fitted, style);
    w
}

pub fn put_centered(buf: &mut Buffer, area: Rect, y: u16, text: &str, style: Style) -> u16 {
    if area.width == 0 || y < area.y || y >= area.bottom() {
        return 0;
    }
    let fitted = fit(text, area.width as usize);
    let w = display_width(&fitted) as u16;
    let x = area.x + area.width.saturating_sub(w) / 2;
    put_raw(buf, x, y, w, &fitted, style);
    w
}

pub fn fill_spaces(buf: &mut Buffer, rect: Rect, style: Style) {
    if rect.width == 0 || rect.height == 0 {
        return;
    }
    let spaces = " ".repeat(rect.width as usize);
    for y in rect.y..rect.bottom() {
        put_raw(buf, rect.x, y, rect.width, &spaces, style);
    }
}

pub fn set_bg(buf: &mut Buffer, rect: Rect, bg: Color) {
    if rect.width == 0 || rect.height == 0 {
        return;
    }
    buf.set_style(rect, Style::default().bg(bg));
}

/// Blend an RGB colour toward the app background. Used to dim the workspace
/// behind modal overlays so dialogs clearly sit in front.
fn dim_toward_bg(color: Color, keep_pct: u32) -> Color {
    match color {
        Color::Rgb(r, g, b) => {
            let mix = |v: u8, bg: u32| -> u8 {
                ((v as u32 * keep_pct + bg * (100 - keep_pct)) / 100) as u8
            };
            Color::Rgb(mix(r, 8), mix(g, 12), mix(b, 18))
        }
        other => other,
    }
}

/// Darken everything outside `keep` on the frame buffer (modal backdrop).
/// The `skip` rect (the status bar with overlay hints and toasts) stays bright
/// so feedback remains readable while a dialog is open.
pub fn dim_outside(buf: &mut Buffer, keep: Rect, skip: Rect) {
    let area = buf.area;
    for y in area.y..area.bottom() {
        for x in area.x..area.right() {
            if in_rect(keep, x, y) || in_rect(skip, x, y) {
                continue;
            }
            if let Some(cell) = buf.cell_mut((x, y)) {
                cell.fg = dim_toward_bg(cell.fg, 64);
                cell.bg = dim_toward_bg(cell.bg, 26);
            }
        }
    }
}

/// Render a pill button with one cell of horizontal padding. Returns its rect
/// when it fits before `max_x`.
pub fn pill(
    buf: &mut Buffer,
    x: u16,
    y: u16,
    max_x: u16,
    label: &str,
    text_style: Style,
    bg: Color,
) -> Option<Rect> {
    let w = display_width(label) as u16 + 2;
    if w == 0 || y >= buf.area.bottom() || x >= max_x || x.saturating_add(w) > max_x {
        return None;
    }
    let rect = Rect::new(x, y, w, 1);
    fill_spaces(buf, rect, Style::default().bg(bg));
    put_raw(buf, x + 1, y, w - 2, label, text_style.bg(bg));
    Some(rect)
}

/// Border block used for the main panels.
pub fn panel_block(
    left_title: Line<'static>,
    right_title: Option<Line<'static>>,
    focused: bool,
    bg: Color,
) -> Block<'static> {
    let mut block = Block::new()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(if focused { C_BORDER_FOCUS } else { C_BORDER }))
        .style(Style::default().bg(bg).fg(C_TEXT))
        .title_top(left_title);
    if let Some(right) = right_title {
        block = block.title_top(right.right_aligned());
    }
    block
}

/// Draw a single-line editable input. The cursor is rendered as a solid cell
/// when `focused`; long values scroll horizontally to keep the cursor visible.
pub fn draw_input(
    buf: &mut Buffer,
    rect: Rect,
    input: &Input,
    focused: bool,
    placeholder: &str,
    fg: Color,
    bg: Color,
) {
    if rect.width == 0 || rect.height == 0 {
        return;
    }
    fill_spaces(buf, rect, Style::default().bg(bg));
    let width = rect.width as usize;
    let text = input.display_text();
    let chars: Vec<char> = text.chars().collect();
    let base = Style::default().fg(fg).bg(bg);
    let placeholder_style = Style::default().fg(C_FAINT).bg(bg);
    let cursor_style = Style::default()
        .fg(C_DARK)
        .bg(C_ACCENT)
        .add_modifier(bold());
    if chars.is_empty() {
        if focused {
            put_raw(buf, rect.x, rect.y, 1, " ", cursor_style);
            if rect.width > 1 {
                let ph = fit(placeholder, (rect.width - 1) as usize);
                put_raw(
                    buf,
                    rect.x + 1,
                    rect.y,
                    rect.width - 1,
                    &ph,
                    placeholder_style,
                );
            }
        } else {
            put_raw(
                buf,
                rect.x,
                rect.y,
                rect.width,
                placeholder,
                placeholder_style,
            );
        }
        return;
    }
    let cursor_idx = input.cursor.min(chars.len());
    let cursor_cells: usize = chars[..cursor_idx].iter().map(|c| char_width(*c)).sum();
    let scroll_cells = if focused && cursor_cells >= width {
        cursor_cells + 1 - width
    } else {
        0
    };
    let mut cell_x = 0usize;
    for (idx, ch) in chars.iter().enumerate() {
        let cw = char_width(*ch);
        let start = cell_x;
        cell_x += cw;
        if cell_x <= scroll_cells || start < scroll_cells {
            continue;
        }
        let dx = (start - scroll_cells) as u16;
        if dx >= rect.width {
            break;
        }
        let style = if focused && idx == cursor_idx {
            cursor_style
        } else {
            base
        };
        let s = ch.to_string();
        put_raw(buf, rect.x + dx, rect.y, rect.width - dx, &s, style);
    }
    if focused && cursor_idx >= chars.len() && cursor_cells >= scroll_cells {
        let dx = (cursor_cells - scroll_cells) as u16;
        if dx < rect.width {
            put_raw(buf, rect.x + dx, rect.y, 1, " ", cursor_style);
        }
    }
}

/// Draw a labelled value line: dim label, then text. Returns the next y.
pub fn draw_kv(
    buf: &mut Buffer,
    x: u16,
    y: u16,
    w: u16,
    label: &str,
    value: &str,
    value_style: Style,
) -> u16 {
    if w == 0 {
        return y + 1;
    }
    let label = format!("{label:<12}");
    let lw = (display_width(&label) as u16).min(w);
    put_raw(buf, x, y, lw, &label, Style::default().fg(C_FAINT));
    if w > lw {
        put(buf, x + lw, y, w - lw, value, value_style);
    }
    y + 1
}

pub fn empty_state(
    buf: &mut Buffer,
    rect: Rect,
    icon: &str,
    icon_color: Color,
    title: &str,
    lines: &[String],
    hint: &str,
) {
    if rect.width < 4 || rect.height == 0 {
        return;
    }
    let inner_w = rect.width.saturating_sub(4) as usize;
    let mut content: Vec<Line<'static>> = Vec::new();
    content.push(Line::from(Span::styled(
        icon.to_string(),
        Style::default().fg(icon_color).add_modifier(bold()),
    )));
    content.push(Line::from(""));
    content.push(Line::from(Span::styled(
        title.to_string(),
        Style::default().fg(C_TEXT).add_modifier(bold()),
    )));
    for line in lines {
        for wrapped in wrap_text(line, inner_w) {
            content.push(Line::from(Span::styled(
                wrapped,
                Style::default().fg(C_MUTED),
            )));
        }
    }
    if !hint.is_empty() {
        let hint = fit(hint, inner_w);
        content.push(Line::from(""));
        content.push(Line::from(Span::styled(hint, Style::default().fg(C_FAINT))));
    }
    let content: Vec<Line<'static>> = content
        .into_iter()
        .map(|l| l.alignment(Alignment::Center))
        .collect();
    let h = content.len() as u16;
    if h == 0 {
        return;
    }
    let y = rect.y + rect.height.saturating_sub(h) / 2;
    let view_h = h.min(rect.bottom().saturating_sub(y));
    if view_h == 0 {
        return;
    }
    let para = Paragraph::new(content)
        .alignment(Alignment::Center)
        .wrap(Wrap { trim: false });
    Widget::render(
        para,
        Rect::new(rect.x + 1, y, rect.width.saturating_sub(2), view_h),
        buf,
    );
}

pub fn render_lines(buf: &mut Buffer, rect: Rect, lines: Vec<Line<'static>>) {
    if rect.width == 0 || rect.height == 0 || lines.is_empty() {
        return;
    }
    let para = Paragraph::new(lines).wrap(Wrap { trim: false });
    Widget::render(para, rect, buf);
}

// ---------------------------------------------------------------------------
// Root draw
// ---------------------------------------------------------------------------

pub fn draw(frame: &mut Frame, app: &mut App) {
    let area = frame.area();
    let mut hits: Vec<HitZone> = Vec::new();
    let mut layout = LayoutInfo::default();

    frame.render_widget(
        Painter(|buf: &mut Buffer, area: Rect| {
            let s = Style::default().bg(C_BG).fg(C_TEXT);
            fill_spaces(buf, area, s);
        }),
        area,
    );

    if area.width < 56 || area.height < 15 {
        draw_too_small(frame, area);
        app.hits.clear();
        app.layout = LayoutInfo::default();
        return;
    }

    if app.locked.is_some() {
        overlays::draw_locked(frame, app, area, &mut hits, &mut layout);
        app.hits = hits;
        app.layout = layout;
        return;
    }

    let [header_area, body_area, status_area] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(5),
        Constraint::Length(1),
    ])
    .areas(area);
    layout.header = header_area;
    layout.status = status_area;

    draw_header(frame, app, header_area, &mut hits);

    let side_w: u16 = if area.width >= 120 {
        28
    } else if area.width >= 96 {
        26
    } else {
        22
    };
    let ai_drawer_w: u16 = if area.width >= 128 { 42 } else { 40 };
    let ai_open = app.ai.open && app.ai_enabled();
    let ai_inline = ai_open && area.width >= side_w + 36 + ai_drawer_w + 2;

    if ai_inline {
        let [side_area, main_area, ai_area] = Layout::horizontal([
            Constraint::Length(side_w),
            Constraint::Min(24),
            Constraint::Length(ai_drawer_w),
        ])
        .areas(body_area);
        layout.sidebar = side_area;
        layout.main = main_area;
        draw_sidebar(frame, app, side_area, &mut hits, &mut layout);
        draw_main(frame, app, main_area, &mut hits, &mut layout);
        layout.ai = Some(ai_area);
        ai::draw_ai(frame, app, ai_area, &mut hits, &mut layout, false);
    } else {
        let [side_area, main_area] =
            Layout::horizontal([Constraint::Length(side_w), Constraint::Min(20)]).areas(body_area);
        layout.sidebar = side_area;
        layout.main = main_area;
        draw_sidebar(frame, app, side_area, &mut hits, &mut layout);
        draw_main(frame, app, main_area, &mut hits, &mut layout);
        if ai_open {
            // Overlay the drawer on the right side of the body for narrow terminals.
            let w = ai_drawer_w.min(body_area.width.saturating_sub(6)).max(28);
            let w = w.min(body_area.width);
            let ai_area = Rect::new(
                body_area.x + body_area.width.saturating_sub(w),
                body_area.y,
                w,
                body_area.height,
            );
            layout.ai = Some(ai_area);
            ai::draw_ai(frame, app, ai_area, &mut hits, &mut layout, true);
        }
    }

    draw_status(frame, app, status_area, &mut hits);

    if app.overlay.is_some() {
        overlays::draw_overlay(frame, app, area, &mut hits, &mut layout);
        // Dim the workspace behind every modal so the dialog reads as a clear
        // foreground layer without hiding context.
        if let Some(modal) = layout.modal {
            dim_outside(frame.buffer_mut(), modal, layout.status);
        }
    }

    app.hits = hits;
    app.layout = layout;
}

fn draw_too_small(frame: &mut Frame, area: Rect) {
    frame.render_widget(
        Painter(|buf: &mut Buffer, area: Rect| {
            fill_spaces(buf, area, Style::default().bg(C_BG).fg(C_TEXT));
            if area.height >= 3 {
                let y = area.y + area.height / 2;
                put_centered(
                    buf,
                    area,
                    y.saturating_sub(1),
                    "Terminal too small",
                    Style::default().fg(C_AMBER).add_modifier(bold()),
                );
                put_centered(
                    buf,
                    area,
                    y,
                    &format!(
                        "Need at least 56 × 15 — current size {} × {}",
                        area.width, area.height
                    ),
                    Style::default().fg(C_MUTED),
                );
            }
        }),
        area,
    );
}

fn draw_main(
    frame: &mut Frame,
    app: &mut App,
    area: Rect,
    hits: &mut Vec<HitZone>,
    layout: &mut LayoutInfo,
) {
    match app.nav {
        NavTab::Query => query::draw_query(frame, app, area, hits, layout),
        NavTab::Data => data::draw_data(frame, app, area, hits, layout),
        NavTab::Backups => backups::draw_backups(frame, app, area, hits, layout),
    }
}

// ---------------------------------------------------------------------------
// Header
// ---------------------------------------------------------------------------

fn draw_header(frame: &mut Frame, app: &mut App, area: Rect, hits: &mut Vec<HitZone>) {
    let spinner_now = spinner(app).to_string();
    frame.render_widget(
        Painter(|buf: &mut Buffer, area: Rect| {
            if area.width == 0 || area.height == 0 {
                return;
            }
            let y = area.y;
            fill_spaces(buf, area, Style::default().bg(C_SURFACE).fg(C_TEXT));
            put_raw(
                buf,
                area.x,
                y,
                area.width.min(6),
                " pgrs ",
                Style::default()
                    .bg(C_ACCENT_STRONG)
                    .fg(Color::Rgb(255, 255, 255))
                    .add_modifier(bold()),
            );
            let mut x = area.x + 7;
            let tabs = [
                ("Query", NavTab::Query),
                ("Data", NavTab::Data),
                ("Backups", NavTab::Backups),
            ];
            for (label, tab) in tabs {
                let active = app.nav == tab;
                let style = if active {
                    Style::default().fg(C_ACCENT).add_modifier(bold())
                } else {
                    Style::default().fg(C_MUTED)
                };
                let bg = if active { C_SELECT } else { C_SURFACE };
                if let Some(rect) =
                    pill(buf, x, y, area.right().saturating_sub(18), label, style, bg)
                {
                    hits.push(HitZone {
                        rect,
                        hit: Hit::Nav(tab),
                    });
                    x = rect.right();
                } else {
                    break;
                }
            }
            let tabs_end = x;
            let mut right = area.right().saturating_sub(1);

            // Vault chip (rightmost)
            if right > tabs_end + 10 {
                let label = "◆ Vault";
                if let Some(rect) = pill(
                    buf,
                    right.saturating_sub(9),
                    y,
                    area.right(),
                    label,
                    Style::default().fg(C_GREEN),
                    C_SURFACE_HI,
                ) {
                    hits.push(HitZone {
                        rect,
                        hit: Hit::HeaderVault,
                    });
                    right = rect.x.saturating_sub(1);
                }
            }
            // AI chip: shows "AI off" while disabled; clicking it opens Settings.
            let ai_label = if app.ai_enabled() {
                "✦ AI"
            } else {
                "✦ AI off"
            };
            let ai_w = display_width(ai_label) as u16 + 2;
            if right > tabs_end + ai_w + 1 {
                let (style, bg) = if !app.ai_enabled() {
                    (Style::default().fg(C_FAINT), C_SURFACE_HI)
                } else if app.ai.open {
                    (Style::default().fg(C_PURPLE).add_modifier(bold()), C_SELECT)
                } else {
                    (Style::default().fg(C_MUTED), C_SURFACE_HI)
                };
                if let Some(rect) = pill(
                    buf,
                    right.saturating_sub(ai_w),
                    y,
                    area.right(),
                    ai_label,
                    style,
                    bg,
                ) {
                    hits.push(HitZone {
                        rect,
                        hit: Hit::HeaderAi,
                    });
                    right = rect.x.saturating_sub(1);
                }
            }
            // Connection pill fills the remaining gap after the tabs.
            let conn_x = tabs_end;
            if right > conn_x + 6 {
                let avail = right + 1 - conn_x;
                let pill_w = avail.min(34);
                let conn = app
                    .active_conn
                    .as_deref()
                    .and_then(|id| app.data.connection(id));
                let (dot, dot_color, bg, label) = match (conn, &app.conn_status) {
                    (Some(c), ConnStatus::Ready) => (
                        "●".to_string(),
                        C_GREEN,
                        C_SELECT,
                        format!("{} · {}", c.name, c.kind.short()),
                    ),
                    (Some(c), ConnStatus::Connecting) => (
                        spinner_now.clone(),
                        C_AMBER,
                        C_SURFACE_HI,
                        format!("{} · connecting", c.name),
                    ),
                    (Some(c), ConnStatus::Failed(_)) => (
                        "●".to_string(),
                        C_RED,
                        Color::Rgb(48, 20, 28),
                        format!("{} · failed", c.name),
                    ),
                    (Some(c), ConnStatus::Disconnected) => {
                        ("○".to_string(), C_FAINT, C_SURFACE_HI, c.name.clone())
                    }
                    (None, _) => (
                        "○".to_string(),
                        C_FAINT,
                        C_SURFACE_HI,
                        "No connection".to_string(),
                    ),
                };
                let rect = Rect::new(conn_x, y, pill_w, 1);
                fill_spaces(buf, rect, Style::default().bg(bg));
                // dot (spinners can be 1 cell; clamp to 1)
                put_raw(
                    buf,
                    conn_x,
                    y,
                    1,
                    &dot.chars().next().unwrap_or('●').to_string(),
                    Style::default().fg(dot_color).bg(bg),
                );
                let text_x = conn_x + 2;
                let text_w = pill_w.saturating_sub(3);
                put_raw(
                    buf,
                    text_x,
                    y,
                    text_w,
                    &fit(&label, text_w as usize),
                    Style::default().fg(C_TEXT).bg(bg),
                );
                hits.push(HitZone {
                    rect,
                    hit: Hit::HeaderConnection,
                });
            }
        }),
        area,
    );
}

// ---------------------------------------------------------------------------
// Sidebar
// ---------------------------------------------------------------------------

fn draw_sidebar(
    frame: &mut Frame,
    app: &mut App,
    area: Rect,
    hits: &mut Vec<HitZone>,
    layout: &mut LayoutInfo,
) {
    if area.width < 8 || area.height == 0 {
        return;
    }
    let content_w = area.width.saturating_sub(1);
    let focused = app.focus == Focus::Sidebar;
    let now_tick = app.tick_count;
    let conn_len = app.data.connections.len();
    let mut new_conn_rects: Vec<Rect> = Vec::new();
    let mut sidebar_conn_rect: Option<Rect> = None;
    let mut lower_rect: Option<Rect> = None;

    frame.render_widget(
        Painter(|buf: &mut Buffer, area: Rect| {
            fill_spaces(buf, area, Style::default().bg(C_SIDEBAR).fg(C_TEXT));
            // right divider
            for y in area.y..area.bottom() {
                put_raw(
                    buf,
                    area.right().saturating_sub(1),
                    y,
                    1,
                    "│",
                    Style::default().fg(C_BORDER).bg(C_SIDEBAR),
                );
            }
            let x = area.x;
            let mut y = area.y;
            // --- CONNECTIONS header -------------------------------------
            put_raw(
                buf,
                x + 1,
                y,
                content_w.saturating_sub(4),
                "CONNECTIONS",
                Style::default()
                    .fg(C_FAINT)
                    .bg(C_SIDEBAR)
                    .add_modifier(bold()),
            );
            if content_w >= 6 {
                // 3-cell-wide target so the small "+" is easy to hit with a mouse.
                let plus_hit = Rect::new(x + content_w.saturating_sub(3), y, 3, 1);
                put_raw(
                    buf,
                    x + content_w.saturating_sub(2),
                    y,
                    1,
                    "+",
                    Style::default()
                        .fg(C_ACCENT)
                        .bg(C_SIDEBAR)
                        .add_modifier(bold()),
                );
                hits.push(HitZone {
                    rect: plus_hit,
                    hit: Hit::NewConnection,
                });
                new_conn_rects.push(plus_hit);
            }
            y += 1;

            if conn_len == 0 {
                if y < area.bottom() {
                    put_raw(
                        buf,
                        x + 1,
                        y,
                        content_w.saturating_sub(2),
                        "No connections yet",
                        Style::default().fg(C_MUTED).bg(C_SIDEBAR),
                    );
                    y += 1;
                }
                if y < area.bottom() {
                    let rect = Rect::new(x + 1, y, content_w.saturating_sub(2).min(20), 1);
                    fill_spaces(buf, rect, Style::default().bg(C_SELECT));
                    put_raw(
                        buf,
                        rect.x + 1,
                        y,
                        rect.width.saturating_sub(2),
                        "+ Add connection",
                        Style::default()
                            .fg(C_ACCENT)
                            .bg(C_SELECT)
                            .add_modifier(bold()),
                    );
                    hits.push(HitZone {
                        rect: Rect::new(x, y, content_w, 1),
                        hit: Hit::NewConnection,
                    });
                    new_conn_rects.push(rect);
                    y += 1;
                }
            } else {
                let view = conn_len.min(5);
                let sel = app.sidebar_conn_sel.min(conn_len - 1);
                let max_scroll = conn_len.saturating_sub(view);
                if sel < app.sidebar_conn_scroll {
                    app.sidebar_conn_scroll = sel;
                }
                if sel >= app.sidebar_conn_scroll + view {
                    app.sidebar_conn_scroll = sel + 1 - view;
                }
                app.sidebar_conn_scroll = app.sidebar_conn_scroll.min(max_scroll);
                let scroll = app.sidebar_conn_scroll;
                let list_top = y;
                for r in 0..view {
                    if y >= area.bottom() {
                        break;
                    }
                    let idx = scroll + r;
                    if idx >= conn_len {
                        break;
                    }
                    let conn = &app.data.connections[idx];
                    let active = app.active_conn.as_deref() == Some(conn.id.as_str());
                    let selected =
                        focused && app.sidebar_section == SidebarSection::Connections && idx == sel;
                    let bg = if selected {
                        C_SELECT_BRIGHT
                    } else if active {
                        C_ELEVATED
                    } else {
                        C_SIDEBAR
                    };
                    let row = Rect::new(x, y, content_w, 1);
                    fill_spaces(buf, row, Style::default().bg(bg));
                    // left accent bar
                    if active {
                        put_raw(buf, x, y, 1, "▌", Style::default().fg(C_ACCENT).bg(bg));
                    }
                    // status dot
                    let (dot, dot_color) = if active {
                        match &app.conn_status {
                            ConnStatus::Ready => ("●", C_GREEN),
                            ConnStatus::Connecting => {
                                (SPINNER[(now_tick as usize) % SPINNER.len()], C_AMBER)
                            }
                            ConnStatus::Failed(_) => ("●", C_RED),
                            ConnStatus::Disconnected => ("○", C_FAINT),
                        }
                    } else {
                        ("○", C_FAINT)
                    };
                    put_raw(
                        buf,
                        x + 1,
                        y,
                        1,
                        &dot.chars().next().unwrap_or('○').to_string(),
                        Style::default().fg(dot_color).bg(bg),
                    );
                    let badge = conn.kind.short();
                    let show_badge = content_w >= 24;
                    let badge_w = if show_badge {
                        display_width(badge) as u16
                    } else {
                        0
                    };
                    let name_x = x + 3;
                    let name_w = if show_badge {
                        content_w.saturating_sub(3 + badge_w + 2)
                    } else {
                        content_w.saturating_sub(4)
                    };
                    let name_style = if active || selected {
                        Style::default().fg(C_TEXT).bg(bg).add_modifier(bold())
                    } else {
                        Style::default().fg(C_MUTED).bg(bg)
                    };
                    put_raw(
                        buf,
                        name_x,
                        y,
                        name_w,
                        &fit(&conn.name, name_w as usize),
                        name_style,
                    );
                    if show_badge && content_w > badge_w + 4 {
                        put_right(
                            buf,
                            x + content_w.saturating_sub(badge_w + 1),
                            y,
                            badge_w,
                            badge,
                            Style::default().fg(C_FAINT).bg(bg),
                        );
                    }
                    hits.push(HitZone {
                        rect: row,
                        hit: Hit::Connection(conn.id.clone()),
                    });
                    y += 1;
                }
                sidebar_conn_rect = Some(Rect::new(x, list_top, content_w, y - list_top));
                if y < area.bottom() {
                    y += 1; // gap after connections
                }
            }

            // --- Lower tabs ---------------------------------------------
            if y < area.bottom() {
                // The whole lower section (tabs + list) belongs to the lower
                // sidebar area, so clicks and wheel events on the tabs row are
                // routed to Objects / Saved as well.
                lower_rect = Some(Rect::new(x, y, content_w, area.bottom().saturating_sub(y)));
                let obj_count = app.schema.as_ref().map(|s| s.tables.len()).unwrap_or(0);
                let saved_count = app.data.snippets.len();
                // Counts only appear when both tabs still fit on one row.
                let obj_counted = format!(" Objects {obj_count} ");
                let saved_counted = format!(" Saved {saved_count} ");
                let totals_fit = display_width(&obj_counted) + display_width(&saved_counted) + 4
                    <= content_w as usize;
                let obj_plain = " Objects ";
                let saved_plain = " Saved ";
                let obj_label = if totals_fit && obj_count > 0 {
                    obj_counted.as_str()
                } else {
                    obj_plain
                };
                let saved_label = if totals_fit && saved_count > 0 {
                    saved_counted.as_str()
                } else {
                    saved_plain
                };
                let tabs = [
                    (obj_label, SidebarTab::Objects),
                    (saved_label, SidebarTab::Saved),
                ];
                let mut tx = x + 1;
                for (label, tab) in tabs {
                    let active = app.sidebar_tab == tab;
                    let style = if active {
                        Style::default().fg(C_ACCENT).add_modifier(bold())
                    } else {
                        Style::default().fg(C_MUTED)
                    };
                    let bg = if active { C_SELECT } else { C_SIDEBAR };
                    if let Some(rect) = pill(buf, tx, y, x + content_w, label, style, bg) {
                        hits.push(HitZone {
                            rect,
                            hit: Hit::SidebarTab(tab),
                        });
                        tx = rect.right();
                    } else {
                        break;
                    }
                }
                y += 1;

                // --- Lower list -----------------------------------------
                let list_top = y;
                let list_h = area.bottom().saturating_sub(list_top);
                if list_h > 0 {
                    match app.sidebar_tab {
                        SidebarTab::Objects => {
                            draw_objects_list(
                                buf, app, x, list_top, list_h, content_w, focused, now_tick, hits,
                            );
                        }
                        SidebarTab::Saved => {
                            draw_saved_list(
                                buf, app, x, list_top, list_h, content_w, focused, hits,
                            );
                        }
                    }
                }
            }
        }),
        area,
    );

    layout.sidebar_conn = sidebar_conn_rect;
    layout.sidebar_lower = lower_rect;
    let _ = new_conn_rects;
}

#[allow(clippy::too_many_arguments)]
fn draw_objects_list(
    buf: &mut Buffer,
    app: &mut App,
    x: u16,
    top: u16,
    height: u16,
    width: u16,
    focused: bool,
    tick: u64,
    hits: &mut Vec<HitZone>,
) {
    if app.active_conn.is_none() {
        let msg = if matches!(app.conn_status, ConnStatus::Connecting) {
            format!("{} Connecting…", SPINNER[(tick as usize) % SPINNER.len()])
        } else {
            "No connection selected".to_string()
        };
        put_raw(
            buf,
            x + 1,
            top,
            width.saturating_sub(2),
            &fit(&msg, width.saturating_sub(2) as usize),
            Style::default().fg(C_MUTED).bg(C_SIDEBAR),
        );
        return;
    }
    if app.schema.is_none() {
        let (msg, color) = if app.schema_loading {
            (
                format!(
                    "{} Loading schema…",
                    SPINNER[(tick as usize) % SPINNER.len()]
                ),
                C_MUTED,
            )
        } else if let ConnStatus::Failed(_) = &app.conn_status {
            ("Connection failed".to_string(), C_RED)
        } else {
            ("Schema not loaded".to_string(), C_MUTED)
        };
        put_raw(
            buf,
            x + 1,
            top,
            width.saturating_sub(2),
            &fit(&msg, width.saturating_sub(2) as usize),
            Style::default().fg(color).bg(C_SIDEBAR),
        );
        return;
    }
    let Some(schema) = app.schema.as_ref() else {
        return;
    };
    if schema.tables.is_empty() {
        put_raw(
            buf,
            x + 1,
            top,
            width.saturating_sub(2),
            "No tables or views",
            Style::default().fg(C_MUTED).bg(C_SIDEBAR),
        );
        return;
    }
    let len = schema.tables.len();
    let view = height as usize;
    let sel = app.sidebar_obj_sel.min(len - 1);
    if sel < app.sidebar_obj_scroll {
        app.sidebar_obj_scroll = sel;
    }
    if sel >= app.sidebar_obj_scroll + view {
        app.sidebar_obj_scroll = sel + 1 - view;
    }
    app.sidebar_obj_scroll = app.sidebar_obj_scroll.min(len.saturating_sub(view));
    let scroll = app.sidebar_obj_scroll;
    for (r, y) in (0..view).zip(top..top + height) {
        let idx = scroll + r;
        if idx >= len {
            break;
        }
        let table = &schema.tables[idx];
        let selected = idx == sel;
        let focused_row = focused && app.sidebar_section == SidebarSection::Lower;
        let bg = if selected && focused_row {
            C_SELECT_BRIGHT
        } else if selected {
            C_ELEVATED
        } else {
            C_SIDEBAR
        };
        let row = Rect::new(x, y, width, 1);
        fill_spaces(buf, row, Style::default().bg(bg));
        let (icon, color) = match table.kind {
            crate::db::TableKind::Table => ("▦", C_ACCENT),
            crate::db::TableKind::View => ("◇", C_PURPLE),
        };
        put_raw(buf, x + 1, y, 1, icon, Style::default().fg(color).bg(bg));
        // Right-aligned column count gives a quick sense of table shape.
        let count_label = table.columns.len().to_string();
        let show_count = width >= 18 && !table.columns.is_empty();
        let badge_w = if show_count {
            display_width(&count_label) as u16
        } else {
            0
        };
        let name_w = width.saturating_sub(4 + if show_count { badge_w + 1 } else { 0 });
        if show_count {
            put_right(
                buf,
                x,
                y,
                width.saturating_sub(1),
                &count_label,
                Style::default()
                    .fg(if selected { C_MUTED } else { C_FAINT })
                    .bg(bg),
            );
        }
        put_raw(
            buf,
            x + 3,
            y,
            name_w,
            &fit(&table.display_name(), name_w as usize),
            Style::default()
                .fg(if selected { C_TEXT } else { C_MUTED })
                .bg(bg)
                .add_modifier(if selected { bold() } else { Modifier::empty() }),
        );
        hits.push(HitZone {
            rect: row,
            hit: Hit::Table(table.key()),
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_saved_list(
    buf: &mut Buffer,
    app: &mut App,
    x: u16,
    top: u16,
    height: u16,
    width: u16,
    focused: bool,
    hits: &mut Vec<HitZone>,
) {
    let len = app.data.snippets.len();
    if len == 0 {
        put_raw(
            buf,
            x + 1,
            top,
            width.saturating_sub(2),
            "No saved snippets",
            Style::default().fg(C_MUTED).bg(C_SIDEBAR),
        );
        if height > 1 {
            put_raw(
                buf,
                x + 1,
                top + 1,
                width.saturating_sub(2),
                "Ctrl+S saves SQL",
                Style::default().fg(C_FAINT).bg(C_SIDEBAR),
            );
        }
        return;
    }
    let view = height as usize;
    let sel = app.sidebar_saved_sel.min(len - 1);
    if sel < app.sidebar_saved_scroll {
        app.sidebar_saved_scroll = sel;
    }
    if sel >= app.sidebar_saved_scroll + view {
        app.sidebar_saved_scroll = sel + 1 - view;
    }
    app.sidebar_saved_scroll = app.sidebar_saved_scroll.min(len.saturating_sub(view));
    let scroll = app.sidebar_saved_scroll;
    for (r, y) in (0..view).zip(top..top + height) {
        let idx = scroll + r;
        if idx >= len {
            break;
        }
        let snippet = &app.data.snippets[idx];
        let selected = idx == sel;
        let focused_row = focused && app.sidebar_section == SidebarSection::Lower;
        let bg = if selected && focused_row {
            C_SELECT_BRIGHT
        } else if selected {
            C_ELEVATED
        } else {
            C_SIDEBAR
        };
        let row = Rect::new(x, y, width, 1);
        fill_spaces(buf, row, Style::default().bg(bg));
        put_raw(buf, x + 1, y, 1, "◆", Style::default().fg(C_PURPLE).bg(bg));
        let name_w = width.saturating_sub(3);
        put_raw(
            buf,
            x + 3,
            y,
            name_w,
            &fit(&snippet.name, name_w as usize),
            Style::default()
                .fg(if selected { C_TEXT } else { C_MUTED })
                .bg(bg)
                .add_modifier(if selected { bold() } else { Modifier::empty() }),
        );
        hits.push(HitZone {
            rect: row,
            hit: Hit::Snippet(snippet.id.clone()),
        });
    }
}

// ---------------------------------------------------------------------------
// Status bar
// ---------------------------------------------------------------------------

/// Number of characters currently selected in the editor (newlines count as
/// one character, matching what Ctrl+C would copy) without allocating.
fn editor_selection_chars(editor: &TextEditor) -> usize {
    let Some((start, end)) = editor.selection_bounds() else {
        return 0;
    };
    if start.row == end.row {
        let len = editor
            .lines
            .get(start.row)
            .map(|line| line.chars().count())
            .unwrap_or(0);
        let a = start.col.min(len);
        let b = end.col.min(len);
        return b.saturating_sub(a);
    }
    let mut chars = 0usize;
    if let Some(first) = editor.lines.get(start.row) {
        chars += first.chars().count().saturating_sub(start.col);
    }
    for line in editor.lines.iter().take(end.row).skip(start.row + 1) {
        chars += 1 + line.chars().count();
    }
    chars += 1; // newline before the last (partial) line
    if let Some(last) = editor.lines.get(end.row) {
        chars += end.col.min(last.chars().count());
    }
    chars
}

fn status_right(app: &App) -> String {
    if let Some(overlay) = &app.overlay {
        return match overlay {
            Overlay::ConnectionForm(f) => {
                let (idx, total) = f.active_position();
                format!("Field {}/{} · {}", idx + 1, total, f.active_field().label())
            }
            Overlay::BackupForm(f) => {
                let (idx, total) = f.active_position();
                format!("Field {}/{} · {}", idx + 1, total, f.active_field().label())
            }
            Overlay::Settings(f) => {
                let (idx, total) = f.active_position();
                format!("Field {}/{} · {}", idx + 1, total, f.active_field().label())
            }
            Overlay::SnippetForm(f) => format!(
                "{} · {} chars",
                if f.editing_id.is_some() {
                    "Update snippet"
                } else {
                    "New snippet"
                },
                f.sql.chars().count()
            ),
            Overlay::Confirm(d) => {
                if d.confirm_selected {
                    format!("{} selected", d.confirm_label)
                } else {
                    "Cancel selected".to_string()
                }
            }
            Overlay::Message(d) => if d.is_error { "Error" } else { "Notice" }.to_string(),
            Overlay::Palette(p) => format!("{} of {} matches", p.filtered.len(), p.items.len()),
            Overlay::Help(h) => {
                let pct = (h.scroll.min(h.max_scroll) * 100).checked_div(h.max_scroll);
                match pct {
                    Some(pct) => format!("{pct}% scrolled"),
                    None => "All shortcuts visible".to_string(),
                }
            }
            Overlay::Record(m) => {
                let kind = match m.selected_cell() {
                    Some(cell) if !cell.is_null() => match cell.kind {
                        crate::db::CellKind::Number => "number",
                        crate::db::CellKind::Blob => "blob",
                        _ => "text",
                    },
                    _ => "NULL",
                };
                format!(
                    "Field {}/{} · {kind}",
                    m.selected + 1,
                    m.columns.len().max(1)
                )
            }
            Overlay::History(h) => format!("{} of {} queries", h.filtered.len(), h.items.len()),
            Overlay::Context(m) => format!(
                "{} action{}",
                m.items.len(),
                if m.items.len() == 1 { "" } else { "s" }
            ),
        };
    }
    if app.locked.is_some() {
        return String::new();
    }
    match app.focus {
        Focus::Editor => {
            let base = format!("Ln {}, Col {}", app.editor.row + 1, app.editor.col + 1);
            let selected = editor_selection_chars(&app.editor);
            if selected > 0 {
                return format!("{base} · Sel {selected}");
            }
            let lines = app.editor.lines.len();
            if lines > 1 {
                format!("{base} · {lines} lines")
            } else {
                base
            }
        }
        Focus::Results => {
            let mut out = "Results".to_string();
            if let Some(outcome) = &app.outcome {
                let active = app
                    .active_result
                    .min(outcome.results.len().saturating_sub(1));
                if let Some(res) = outcome.results.get(active)
                    && res.is_tabular()
                    && !res.rows.is_empty()
                {
                    let cur = app
                        .result_cursors
                        .get(app.active_result)
                        .copied()
                        .unwrap_or_default();
                    let col = res.columns.get(cur.col).map(|s| s.as_str()).unwrap_or("?");
                    out = format!(
                        "Row {}/{} · Col {}/{} {}",
                        cur.row + 1,
                        format_count(res.rows.len() as u64),
                        cur.col + 1,
                        res.columns.len(),
                        fit(col, 18)
                    );
                }
                if outcome.error.is_some() {
                    out.push_str(" · error");
                }
            }
            out
        }
        Focus::DataGrid | Focus::DataFilter => {
            if let Some(tab) = app.data_tabs.get(app.active_data_tab) {
                let total_pages = tab.total_pages();
                let page_txt = format!("Page {}/{}", tab.page + 1, total_pages);
                let mut out = if tab.rows.is_empty() {
                    format!("{page_txt} · 0 rows")
                } else {
                    format!("{page_txt} · Row {}/{}", tab.cursor.row + 1, tab.rows.len())
                };
                if !tab.filter_applied.trim().is_empty() {
                    out.push_str(" · filtered");
                }
                if let Some((col, desc)) = &tab.sort {
                    out.push_str(&format!(
                        " · sort {} {}",
                        fit(col, 14),
                        if *desc { "▼" } else { "▲" }
                    ));
                }
                out
            } else {
                "No table open".into()
            }
        }
        Focus::DataEdit => {
            if let (Some(edit), Some(tab)) =
                (&app.cell_edit, app.data_tabs.get(app.active_data_tab))
            {
                let col = tab.columns.get(edit.col).map(|s| s.as_str()).unwrap_or("?");
                let row = tab.page * tab.page_size as u64 + edit.row as u64 + 1;
                format!(
                    "Editing {col} · Row {row}{}",
                    if edit.set_null { " · NULL" } else { "" }
                )
            } else {
                "Editing cell".into()
            }
        }
        Focus::Backups => {
            let total = app.data.backup_jobs.len();
            if app.running_jobs.is_empty() {
                format!("{total} backup job(s)")
            } else {
                format!("{total} backup job(s) · {} running", app.running_jobs.len())
            }
        }
        Focus::Sidebar => "Sidebar · F4 / Esc to leave".into(),
        Focus::AiPrompt => "Enter send · F3 insert SQL · Esc close AI".into(),
    }
}

fn hint_pairs(app: &App) -> Vec<(&'static str, &'static str)> {
    if let Some(overlay) = &app.overlay {
        return match overlay {
            crate::app::Overlay::ConnectionForm(_) => vec![
                ("Tab", "next field"),
                ("←/→", "change"),
                ("Ctrl+T", "test"),
                ("Ctrl+S", "save"),
                ("Esc", "cancel"),
            ],
            crate::app::Overlay::BackupForm(_) => vec![
                ("Tab", "next field"),
                ("←/→", "change"),
                ("Ctrl+S", "save"),
                ("Esc", "cancel"),
            ],
            crate::app::Overlay::SnippetForm(_) => {
                vec![("Enter", "save"), ("Esc", "cancel")]
            }
            crate::app::Overlay::Settings(_) => vec![
                ("Tab/↑↓", "field"),
                ("←→/Space", "toggle/change"),
                ("Enter", "next/save"),
                ("Esc", "cancel"),
            ],
            crate::app::Overlay::Confirm(_) => {
                vec![("←/→", "choose"), ("y", "confirm"), ("n/Esc", "cancel")]
            }
            crate::app::Overlay::Message(_) => vec![("Enter", "close")],
            crate::app::Overlay::Palette(_) => {
                vec![("↑↓", "select"), ("Enter", "run"), ("Esc", "close")]
            }
            crate::app::Overlay::Help(_) => vec![("↑↓", "scroll"), ("Esc", "close")],
            crate::app::Overlay::Record(_) => {
                vec![
                    ("↑↓", "field"),
                    ("y", "copy cell"),
                    ("Y", "copy row"),
                    ("Esc", "close"),
                ]
            }
            crate::app::Overlay::History(_) => {
                vec![
                    ("type", "filter"),
                    ("↑↓", "select"),
                    ("Enter", "load into editor"),
                    ("Esc", "close"),
                ]
            }
            crate::app::Overlay::Context(_) => {
                vec![("↑↓", "select"), ("Enter", "run"), ("Esc", "close")]
            }
        };
    }
    match app.focus {
        Focus::Editor => vec![
            ("F5", "run"),
            ("Ctrl+S", "save"),
            ("Ctrl+L", "clear"),
            ("F2", "AI"),
            ("F4", "sidebar"),
            ("Ctrl+P", "commands"),
            ("F1", "help"),
        ],
        Focus::Results => vec![
            ("↑↓←→", "cells"),
            ("Enter", "detail"),
            ("y/Y", "copy cell/row"),
            ("[ ]", "result tabs"),
            ("type", "edit SQL"),
            ("Esc", "editor"),
        ],
        Focus::DataGrid if app.data_tabs.is_empty() => vec![
            ("F4", "objects"),
            ("Alt+1", "query"),
            ("Alt+3", "backups"),
            ("F2", "AI"),
            ("Ctrl+P", "commands"),
        ],
        Focus::DataGrid => vec![
            ("↑↓←→", "cells"),
            ("Enter/e", "edit cell"),
            ("f", "filter"),
            ("s", "sort"),
            ("[ ]", "page"),
            ("y/Y", "copy"),
            ("o", "detail"),
            ("r", "reload"),
            ("Esc", "editor"),
        ],
        Focus::DataFilter => vec![("Enter", "apply filter"), ("Esc", "cancel")],
        Focus::DataEdit => vec![
            ("Enter", "save"),
            ("Esc", "cancel"),
            ("F8", "NULL"),
            ("Ctrl+U", "clear draft"),
        ],
        Focus::Backups => vec![
            ("n", "new"),
            ("e", "edit"),
            ("r", "run now"),
            ("p", "pause/resume"),
            ("d", "delete"),
            ("F1", "help"),
        ],
        Focus::Sidebar => match app.sidebar_section {
            SidebarSection::Connections => vec![
                ("↑↓", "select"),
                ("Enter", "connect"),
                ("a", "new"),
                ("e", "edit"),
                ("d", "delete"),
                ("x", "disconnect"),
                ("Tab", "objects/saved"),
            ],
            SidebarSection::Lower => match app.sidebar_tab {
                SidebarTab::Objects => {
                    vec![
                        ("↑↓", "select"),
                        ("Enter", "browse"),
                        ("←/→", "objects/saved"),
                        ("Tab", "connections"),
                        ("Esc", "back"),
                    ]
                }
                SidebarTab::Saved => {
                    vec![
                        ("↑↓", "select"),
                        ("Enter", "load SQL"),
                        ("d", "delete"),
                        ("←/→", "objects/saved"),
                        ("Esc", "back"),
                    ]
                }
            },
        },
        Focus::AiPrompt => vec![
            ("Enter", "send"),
            ("F3", "insert SQL"),
            ("↑↓", "scroll"),
            ("F2", "close AI"),
        ],
    }
}

fn draw_status(frame: &mut Frame, app: &mut App, area: Rect, hits: &mut Vec<HitZone>) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let _ = hits;
    frame.render_widget(
        Painter(|buf: &mut Buffer, area: Rect| {
            let y = area.y;
            fill_spaces(buf, area, Style::default().bg(C_SURFACE).fg(C_TEXT));
            // accent line along the top edge of the bar
            put_raw(
                buf,
                area.x,
                y,
                1,
                "▌",
                Style::default().fg(C_ACCENT).bg(C_SURFACE),
            );
            let right = status_right(app);
            let right_max = area
                .width
                .saturating_sub(12)
                .min(display_width(&right) as u16);
            let right_shown = fit(&right, right_max as usize);
            let right_w = display_width(&right_shown) as u16;
            put_raw(
                buf,
                area.x + area.width.saturating_sub(right_w + 1),
                y,
                right_w,
                &right_shown,
                Style::default().fg(C_FAINT).bg(C_SURFACE),
            );
            let left_x = area.x + 2;
            let left_w = area.width.saturating_sub(right_w + 5);
            if left_w == 0 {
                return;
            }
            if let Some(toast) = &app.toast {
                let (icon, color, bg) = match toast.kind {
                    crate::app::ToastKind::Info => ("●", C_CYAN, C_SURFACE_HI),
                    crate::app::ToastKind::Success => ("✓", C_GREEN, C_SUCCESS_BG),
                    crate::app::ToastKind::Warn => ("!", C_AMBER, C_WARN_BG),
                    crate::app::ToastKind::Error => ("✕", C_RED, C_ERROR_BG),
                };
                put_raw(
                    buf,
                    left_x,
                    y,
                    left_w,
                    &format!(
                        " {icon} {} ",
                        fit(&toast.text, left_w.saturating_sub(5) as usize)
                    ),
                    Style::default().fg(color).bg(bg).add_modifier(bold()),
                );
                return;
            }
            // Key hints: only draw complete key/label pairs that fit so the bar
            // never ends in a clipped half-word or dangling ellipsis.
            let pairs = hint_pairs(app);
            let mut x = left_x;
            let end = left_x + left_w;
            for (key, label) in pairs {
                let key_label = format!(" {key} ");
                let kw = display_width(&key_label) as u16;
                let lw = display_width(label) as u16;
                if x + kw + 1 + lw > end {
                    break;
                }
                put_raw(
                    buf,
                    x,
                    y,
                    kw,
                    &key_label,
                    Style::default()
                        .fg(C_ACCENT)
                        .bg(C_SURFACE_HI)
                        .add_modifier(bold()),
                );
                x += kw + 1;
                put_raw(
                    buf,
                    x,
                    y,
                    lw,
                    label,
                    Style::default().fg(C_MUTED).bg(C_SURFACE),
                );
                x += lw + 2;
            }
        }),
        area,
    );
}
