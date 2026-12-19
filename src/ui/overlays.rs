//! Modal overlays: lock screen, forms, command palette, help, record viewer,
//! history and context menus.

use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Paragraph, Widget, Wrap};

use super::{
    C_ACCENT, C_ACCENT_STRONG, C_AMBER, C_BG, C_BORDER, C_BORDER_FOCUS, C_CYAN, C_DARK, C_ERROR_BG,
    C_FAINT, C_GREEN, C_MUTED, C_PANEL, C_PURPLE, C_RED, C_SELECT, C_SELECT_BRIGHT, C_SURFACE,
    C_SURFACE_HI, C_TEXT, Painter, bold, draw_input, fill_spaces, italic, pill, put, put_centered,
    put_raw, put_right, spinner,
};
use crate::ai;
use crate::app::{App, Hit, HitZone, LayoutInfo, LockedUi, Overlay};
use crate::db::CellKind;
use crate::forms::{
    BackupField, ConnField, ContextItem, PAGE_SIZE_OPTIONS, SETTINGS_FIELDS, ScheduleKind,
    SettingsField,
};
use crate::text::{display_width, fit, wrap_text};
use crate::vault::{BackupFormat, DbKind, SslMode};

const INPUT_BG: Color = Color::Rgb(7, 11, 18);
const WHITE: Color = Color::Rgb(248, 250, 252);

fn centered_rect(area: Rect, w: u16, h: u16) -> Rect {
    let w = w.min(area.width);
    let h = h.min(area.height);
    Rect::new(
        area.x + area.width.saturating_sub(w) / 2,
        area.y + area.height.saturating_sub(h) / 2,
        w,
        h,
    )
}

fn clear_modal(buf: &mut Buffer, rect: Rect, bg: Color) {
    fill_spaces(buf, rect, Style::default().bg(bg).fg(C_TEXT));
}

fn modal_block(
    left: Line<'static>,
    right: Option<Line<'static>>,
    border: Color,
    bg: Color,
) -> Block<'static> {
    let mut b = Block::new()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(border))
        .style(Style::default().bg(bg).fg(C_TEXT))
        .title_top(left);
    if let Some(r) = right {
        b = b.title_top(r.right_aligned());
    }
    b
}

fn strength_color(score: u8) -> Color {
    match score {
        0 | 1 => C_RED,
        2 => C_AMBER,
        3 => C_GREEN,
        _ => C_CYAN,
    }
}

fn render_paragraph(buf: &mut Buffer, para: Paragraph<'_>, area: Rect) {
    Widget::render(para, area, buf);
}

// ---------------------------------------------------------------------------
// Locked screen (vault setup / unlock)
// ---------------------------------------------------------------------------

pub fn draw_locked(
    frame: &mut Frame,
    app: &mut App,
    area: Rect,
    hits: &mut Vec<HitZone>,
    layout: &mut LayoutInfo,
) {
    let vault_display = app.vault_path.display().to_string();
    let setup = matches!(app.locked, Some(LockedUi::Setup { .. }));

    // Ambient top strip.
    frame.render_widget(
        Painter(|buf: &mut Buffer, area: Rect| {
            if area.height >= 1 {
                put_raw(
                    buf,
                    area.x + 1,
                    area.y,
                    6,
                    " pgrs ",
                    Style::default()
                        .bg(C_ACCENT_STRONG)
                        .fg(WHITE)
                        .add_modifier(bold()),
                );
                let tag = "private terminal SQL studio";
                if area.width > 30 {
                    put_raw(
                        buf,
                        area.x + 8,
                        area.y,
                        area.width.saturating_sub(22),
                        tag,
                        Style::default().fg(C_FAINT).bg(C_BG),
                    );
                }
                let hint = "Ctrl+Q quit ";
                let hw = display_width(hint) as u16;
                put_raw(
                    buf,
                    area.right().saturating_sub(hw),
                    area.y,
                    hw,
                    hint,
                    Style::default().fg(C_FAINT).bg(C_BG),
                );
            }
        }),
        area,
    );

    let card_w = if area.width >= 84 {
        66
    } else {
        area.width.saturating_sub(4).min(62)
    }
    .max(44);
    let desired_h = if setup { 15 } else { 12 };
    let card_h = desired_h.min(area.height.saturating_sub(2)).max(8);
    let rect = centered_rect(area, card_w, card_h);
    layout.modal = Some(rect);

    let title_left = Line::from(vec![Span::styled(
        if setup {
            " ◆ Create vault "
        } else {
            " ◆ Unlock vault "
        },
        Style::default().fg(C_ACCENT).add_modifier(bold()),
    )]);
    let title_right = Some(Line::from(Span::styled(
        " encrypted locally ",
        Style::default().fg(C_FAINT),
    )));
    let block = modal_block(title_left, title_right, C_BORDER_FOCUS, C_SURFACE);
    let inner = block.inner(rect);
    frame.render_widget(
        Painter(move |buf: &mut Buffer, r: Rect| clear_modal(buf, r, C_SURFACE)),
        rect,
    );
    frame.render_widget(block, rect);
    if inner.width < 24 || inner.height < 4 {
        return;
    }

    frame.render_widget(
        Painter(|buf: &mut Buffer, inner: Rect| {
            let Some(locked) = app.locked.as_mut() else {
                return;
            };
            let x = inner.x + 2;
            let w = inner.width.saturating_sub(4);
            let bottom = inner.bottom();
            let mut y = inner.y;
            let label_style = Style::default().fg(C_FAINT).add_modifier(bold());

            match locked {
                LockedUi::Setup {
                    pw,
                    confirm,
                    active,
                    error,
                } => {
                    if y < bottom {
                        put(
                            buf,
                            x,
                            y,
                            w,
                            "Create your encrypted vault",
                            Style::default().fg(C_TEXT).add_modifier(bold()),
                        );
                        y += 1;
                    }
                    if inner.height >= 12 {
                        let subtitle = "Connections, passwords, saved SQL, history and backup jobs are encrypted at rest with a key derived from your master password.";
                        for line in wrap_text(subtitle, w as usize).into_iter().take(2) {
                            if y < bottom {
                                put_raw(buf, x, y, w, &line, Style::default().fg(C_MUTED).bg(C_SURFACE));
                                y += 1;
                            }
                        }
                    }
                    if y < bottom && inner.height >= 11 {
                        put(
                            buf,
                            x,
                            y,
                            w,
                            &format!("Vault  {vault_display}"),
                            Style::default().fg(C_FAINT).bg(C_SURFACE),
                        );
                        y += 1;
                    }
                    if y < bottom && inner.height >= 14 {
                        y += 1;
                    }

                    // Master password label + live strength meter.
                    if y < bottom {
                        put_raw(buf, x, y, 20.min(w), "MASTER PASSWORD", label_style.bg(C_SURFACE));
                        if w > 28 {
                            let (score, label) = crate::vault::password_strength(&pw.value);
                            let bars = format!(
                                "{}{}",
                                "▰".repeat(score as usize),
                                "▱".repeat(5usize.saturating_sub(score as usize))
                            );
                            let meter = format!("{label} {bars}");
                            put_right(
                                buf,
                                x,
                                y,
                                w,
                                &meter,
                                Style::default().fg(strength_color(score)).bg(C_SURFACE),
                            );
                        }
                        y += 1;
                    }
                    if y < bottom {
                        let rect = Rect::new(x, y, w, 1);
                        draw_input(
                            buf,
                            rect,
                            pw,
                            *active == 0,
                            "At least 8 characters",
                            C_TEXT,
                            INPUT_BG,
                        );
                        hits.push(HitZone {
                            rect,
                            hit: Hit::LockField(0),
                        });
                        y += 1;
                    }
                    if y < bottom {
                        put_raw(buf, x, y, w, "CONFIRM PASSWORD", label_style.bg(C_SURFACE));
                        y += 1;
                    }
                    if y < bottom {
                        let rect = Rect::new(x, y, w, 1);
                        draw_input(
                            buf,
                            rect,
                            confirm,
                            *active == 1,
                            "Repeat your master password",
                            C_TEXT,
                            INPUT_BG,
                        );
                        hits.push(HitZone {
                            rect,
                            hit: Hit::LockField(1),
                        });
                        y += 1;
                    }
                    if y < bottom {
                        if let Some(err) = error {
                            put(
                                buf,
                                x,
                                y,
                                w,
                                &format!("✕ {err}"),
                                Style::default().fg(C_RED).bg(C_SURFACE).add_modifier(bold()),
                            );
                        } else {
                            put(
                                buf,
                                x,
                                y,
                                w,
                                "No recovery phrase — store it in a password manager.",
                                Style::default().fg(C_FAINT).bg(C_SURFACE),
                            );
                        }
                        y += 1;
                    }
                    let btn_y = inner.bottom().saturating_sub(2).max(y);
                    if btn_y < bottom {
                        let label = "Create encrypted vault";
                        let bw = display_width(label) as u16 + 2;
                        let bx = x + w.saturating_sub(bw) / 2;
                        if let Some(r) = pill(
                            buf,
                            bx,
                            btn_y,
                            x + w,
                            label,
                            Style::default().fg(C_DARK).add_modifier(bold()),
                            C_ACCENT,
                        ) {
                            hits.push(HitZone {
                                rect: r,
                                hit: Hit::LockSubmit,
                            });
                        }
                    }
                    if btn_y + 1 < bottom {
                        put_centered(
                            buf,
                            Rect::new(x, btn_y + 1, w, 1),
                            btn_y + 1,
                            "Tab field · Enter next / create · Ctrl+Q quit",
                            Style::default().fg(C_FAINT).bg(C_SURFACE),
                        );
                    }
                }
                LockedUi::Unlock { pw, error } => {
                    if y < bottom {
                        put(
                            buf,
                            x,
                            y,
                            w,
                            "Welcome back",
                            Style::default().fg(C_TEXT).add_modifier(bold()),
                        );
                        y += 1;
                    }
                    if y < bottom && inner.height >= 9 {
                        let subtitle = format!("Enter your master password to decrypt {vault_display}");
                        for line in wrap_text(&subtitle, w as usize).into_iter().take(2) {
                            if y < bottom {
                                put_raw(buf, x, y, w, &line, Style::default().fg(C_MUTED).bg(C_SURFACE));
                                y += 1;
                            }
                        }
                        if y < bottom {
                            y += 1;
                        }
                    }
                    if y < bottom {
                        put_raw(buf, x, y, w, "MASTER PASSWORD", label_style.bg(C_SURFACE));
                        y += 1;
                    }
                    if y < bottom {
                        let rect = Rect::new(x, y, w, 1);
                        draw_input(
                            buf,
                            rect,
                            pw,
                            true,
                            "Master password",
                            C_TEXT,
                            INPUT_BG,
                        );
                        hits.push(HitZone {
                            rect,
                            hit: Hit::LockField(0),
                        });
                        y += 1;
                    }
                    if y < bottom {
                        if let Some(err) = error {
                            put(
                                buf,
                                x,
                                y,
                                w,
                                &format!("✕ {err}"),
                                Style::default().fg(C_RED).bg(C_SURFACE).add_modifier(bold()),
                            );
                        } else if y + 2 < bottom {
                            put(
                                buf,
                                x,
                                y,
                                w,
                                "Argon2id + XChaCha20-Poly1305 · local only.",
                                Style::default().fg(C_FAINT).bg(C_SURFACE),
                            );
                        }
                        y += 1;
                    }
                    let btn_y = inner.bottom().saturating_sub(2).max(y);
                    if btn_y < bottom {
                        let label = "Unlock vault";
                        let bw = display_width(label) as u16 + 2;
                        let bx = x + w.saturating_sub(bw) / 2;
                        if let Some(r) = pill(
                            buf,
                            bx,
                            btn_y,
                            x + w,
                            label,
                            Style::default().fg(C_DARK).add_modifier(bold()),
                            C_ACCENT,
                        ) {
                            hits.push(HitZone {
                                rect: r,
                                hit: Hit::LockSubmit,
                            });
                        }
                    }
                    if btn_y + 1 < bottom {
                        put_centered(
                            buf,
                            Rect::new(x, btn_y + 1, w, 1),
                            btn_y + 1,
                            "Enter unlock · Ctrl+Q quit",
                            Style::default().fg(C_FAINT).bg(C_SURFACE),
                        );
                    }
                }
            }
        }),
        inner,
    );
}

// ---------------------------------------------------------------------------
// Overlay dispatcher
// ---------------------------------------------------------------------------

pub fn draw_overlay(
    frame: &mut Frame,
    app: &mut App,
    area: Rect,
    hits: &mut Vec<HitZone>,
    layout: &mut LayoutInfo,
) {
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
    let kind = match app.overlay.as_ref() {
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
        Kind::Conn => draw_connection_form(frame, app, area, hits, layout),
        Kind::Snippet => draw_snippet_form(frame, app, area, hits, layout),
        Kind::Backup => draw_backup_form(frame, app, area, hits, layout),
        Kind::Settings => draw_settings_form(frame, app, area, hits, layout),
        Kind::Confirm => draw_confirm(frame, app, area, hits, layout),
        Kind::Message => draw_message(frame, app, area, hits, layout),
        Kind::Palette => draw_palette(frame, app, area, hits, layout),
        Kind::Help => draw_help(frame, app, area, layout),
        Kind::Record => draw_record(frame, app, area, hits, layout),
        Kind::History => draw_history(frame, app, area, hits, layout),
        Kind::Context => draw_context(frame, app, area, hits, layout),
    }
}

// ---------------------------------------------------------------------------
// Confirm / message dialogs
// ---------------------------------------------------------------------------

fn draw_confirm(
    frame: &mut Frame,
    app: &mut App,
    area: Rect,
    hits: &mut Vec<HitZone>,
    layout: &mut LayoutInfo,
) {
    let Some(Overlay::Confirm(d)) = app.overlay.as_ref() else {
        return;
    };
    let title = d.title.clone();
    let message = d.message.clone();
    let confirm_label = d.confirm_label.clone();
    let danger = d.danger;
    let confirm_selected = d.confirm_selected;
    let w = 62u16.min(area.width.saturating_sub(4)).max(40);
    let msg_lines = wrap_text(&message, w.saturating_sub(6) as usize);
    let h = (msg_lines.len() as u16 + 8)
        .min(area.height.saturating_sub(2))
        .max(8);
    let rect = centered_rect(area, w, h);
    layout.modal = Some(rect);
    let border = if danger { C_RED } else { C_BORDER_FOCUS };
    let block = modal_block(
        Line::from(vec![
            Span::styled(" ! ", Style::default().fg(border).add_modifier(bold())),
            Span::styled(title, Style::default().fg(C_TEXT).add_modifier(bold())),
            Span::raw(" "),
        ]),
        Some(Line::from(Span::styled(
            " y confirm · n cancel ",
            Style::default().fg(C_FAINT),
        ))),
        border,
        C_SURFACE,
    );
    let inner = block.inner(rect);
    frame.render_widget(
        Painter(move |buf: &mut Buffer, r: Rect| clear_modal(buf, r, C_SURFACE)),
        rect,
    );
    frame.render_widget(block, rect);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let lines: Vec<Line<'static>> = msg_lines.iter().map(|l| Line::from(l.clone())).collect();
    frame.render_widget(
        Painter(|buf: &mut Buffer, inner: Rect| {
            let text_rect = Rect::new(
                inner.x + 2,
                inner.y + 1,
                inner.width.saturating_sub(4),
                inner.height.saturating_sub(4),
            );
            if text_rect.height > 0 {
                render_paragraph(
                    buf,
                    Paragraph::new(lines)
                        .style(Style::default().fg(C_TEXT).bg(C_SURFACE))
                        .wrap(Wrap { trim: false }),
                    text_rect,
                );
            }
            let btn_y = inner.bottom().saturating_sub(2);
            let cancel_style = if !confirm_selected {
                Style::default().fg(C_ACCENT).add_modifier(bold())
            } else {
                Style::default().fg(C_MUTED)
            };
            let cancel_bg = if !confirm_selected {
                C_SELECT
            } else {
                C_SURFACE_HI
            };
            let confirm_style = if confirm_selected {
                Style::default().fg(C_DARK).add_modifier(bold())
            } else {
                Style::default().fg(C_MUTED)
            };
            let confirm_bg = if confirm_selected {
                if danger { C_RED } else { C_ACCENT }
            } else if danger {
                C_ERROR_BG
            } else {
                C_SURFACE_HI
            };
            let cw = display_width(&confirm_label) as u16 + 2;
            let xw = 8u16; // " Cancel " pill width = 8
            let total = xw + 2 + cw;
            let bx = inner.x + inner.width.saturating_sub(total) / 2;
            if let Some(r) = pill(
                buf,
                bx,
                btn_y,
                inner.right(),
                "Cancel",
                cancel_style,
                cancel_bg,
            ) {
                hits.push(HitZone {
                    rect: r,
                    hit: Hit::ConfirmNo,
                });
                if let Some(r2) = pill(
                    buf,
                    bx + xw + 2,
                    btn_y,
                    inner.right(),
                    &confirm_label,
                    confirm_style,
                    confirm_bg,
                ) {
                    hits.push(HitZone {
                        rect: r2,
                        hit: Hit::ConfirmYes,
                    });
                }
            }
        }),
        inner,
    );
}

fn draw_message(
    frame: &mut Frame,
    app: &mut App,
    area: Rect,
    hits: &mut Vec<HitZone>,
    layout: &mut LayoutInfo,
) {
    let Some(Overlay::Message(d)) = app.overlay.as_ref() else {
        return;
    };
    let title = d.title.clone();
    let message = d.message.clone();
    let is_error = d.is_error;
    let w = 68u16.min(area.width.saturating_sub(4)).max(44);
    let msg_lines = wrap_text(&message, w.saturating_sub(6) as usize);
    let shown_lines = msg_lines
        .len()
        .min(area.height.saturating_sub(10).max(3) as usize);
    let h = (shown_lines as u16 + 7)
        .min(area.height.saturating_sub(2))
        .max(8);
    let rect = centered_rect(area, w, h);
    layout.modal = Some(rect);
    let border = if is_error { C_RED } else { C_BORDER_FOCUS };
    let block = modal_block(
        Line::from(vec![
            Span::styled(
                if is_error { " ✕ " } else { " i " },
                Style::default().fg(border).add_modifier(bold()),
            ),
            Span::styled(title, Style::default().fg(C_TEXT).add_modifier(bold())),
            Span::raw(" "),
        ]),
        None,
        border,
        C_SURFACE,
    );
    let inner = block.inner(rect);
    frame.render_widget(
        Painter(move |buf: &mut Buffer, r: Rect| clear_modal(buf, r, C_SURFACE)),
        rect,
    );
    frame.render_widget(block, rect);
    if inner.width == 0 || inner.height < 3 {
        return;
    }
    let mut lines: Vec<Line<'static>> = Vec::new();
    for (i, line) in msg_lines.iter().take(shown_lines).enumerate() {
        let mut text = line.clone();
        if i + 1 == shown_lines && msg_lines.len() > shown_lines {
            text.push('…');
        }
        lines.push(Line::from(Span::styled(
            text,
            Style::default().fg(C_TEXT).bg(C_SURFACE),
        )));
    }
    frame.render_widget(
        Painter(|buf: &mut Buffer, inner: Rect| {
            let text_rect = Rect::new(
                inner.x + 2,
                inner.y + 1,
                inner.width.saturating_sub(4),
                inner.height.saturating_sub(4),
            );
            if text_rect.height > 0 {
                render_paragraph(
                    buf,
                    Paragraph::new(lines)
                        .style(Style::default().fg(C_TEXT).bg(C_SURFACE))
                        .wrap(Wrap { trim: false }),
                    text_rect,
                );
            }
            let label = "OK";
            let bw = display_width(label) as u16 + 2;
            let bx = inner.x + inner.width.saturating_sub(bw) / 2;
            let by = inner.bottom().saturating_sub(1);
            if let Some(r) = pill(
                buf,
                bx,
                by,
                inner.right(),
                label,
                Style::default().fg(C_DARK).add_modifier(bold()),
                C_ACCENT,
            ) {
                hits.push(HitZone {
                    rect: r,
                    hit: Hit::MessageOk,
                });
            }
        }),
        inner,
    );
}

// ---------------------------------------------------------------------------
// Command palette
// ---------------------------------------------------------------------------

fn draw_palette(
    frame: &mut Frame,
    app: &mut App,
    area: Rect,
    hits: &mut Vec<HitZone>,
    layout: &mut LayoutInfo,
) {
    let w = area.width.saturating_sub(4).clamp(44, 76);
    let h = area.height.saturating_sub(4).clamp(11, 21);
    let rect = centered_rect(area, w, h);
    layout.modal = Some(rect);
    let block = modal_block(
        Line::from(Span::styled(
            " ⌘ Commands ",
            Style::default().fg(C_ACCENT).add_modifier(bold()),
        )),
        Some(Line::from(Span::styled(
            " Ctrl+P · Esc close ",
            Style::default().fg(C_FAINT),
        ))),
        C_BORDER_FOCUS,
        C_SURFACE,
    );
    let inner = block.inner(rect);
    frame.render_widget(
        Painter(move |buf: &mut Buffer, r: Rect| clear_modal(buf, r, C_SURFACE)),
        rect,
    );
    frame.render_widget(block, rect);
    if inner.width < 20 || inner.height < 5 {
        return;
    }
    frame.render_widget(
        Painter(|buf: &mut Buffer, inner: Rect| {
            let Some(Overlay::Palette(p)) = app.overlay.as_mut() else {
                return;
            };
            let x = inner.x + 1;
            let w = inner.width.saturating_sub(2);
            let y = inner.y;
            // search input
            put_raw(
                buf,
                x,
                y,
                1,
                "›",
                Style::default()
                    .fg(C_ACCENT)
                    .bg(C_SURFACE)
                    .add_modifier(bold()),
            );
            let input_rect = Rect::new(x + 2, y, w.saturating_sub(2), 1);
            draw_input(
                buf,
                input_rect,
                &p.input,
                true,
                "Type a command, table, snippet, or connection…",
                C_TEXT,
                INPUT_BG,
            );
            hits.push(HitZone {
                rect: Rect::new(x, y, w, 1),
                hit: Hit::PaletteItem(usize::MAX), // never used; clicks on input are ignored by handler
            });
            if y + 1 < inner.bottom() {
                put_raw(
                    buf,
                    inner.x,
                    y + 1,
                    inner.width,
                    &"─".repeat(inner.width as usize),
                    Style::default().fg(C_BORDER).bg(C_SURFACE),
                );
            }
            let list_y = y + 2;
            let footer_y = inner.bottom().saturating_sub(1);
            let list_h = footer_y.saturating_sub(list_y) as usize;
            if list_h == 0 {
                return;
            }
            let len = p.filtered.len();
            if len == 0 {
                put_centered(
                    buf,
                    Rect::new(inner.x, list_y, inner.width, list_h as u16),
                    list_y + (list_h as u16) / 2,
                    "No matching commands",
                    Style::default().fg(C_FAINT).bg(C_SURFACE),
                );
            } else {
                p.selected = p.selected.min(len - 1);
                if p.selected < p.scroll {
                    p.scroll = p.selected;
                }
                if p.selected >= p.scroll + list_h {
                    p.scroll = p.selected + 1 - list_h;
                }
                p.scroll = p.scroll.min(len.saturating_sub(list_h));
                for r in 0..list_h {
                    let fidx = p.scroll + r;
                    if fidx >= len {
                        break;
                    }
                    let item = &p.items[p.filtered[fidx]];
                    let ry = list_y + r as u16;
                    let selected = fidx == p.selected;
                    let bg = if selected { C_SELECT_BRIGHT } else { C_SURFACE };
                    let row = Rect::new(inner.x, ry, inner.width, 1);
                    fill_spaces(buf, row, Style::default().bg(bg));
                    if selected {
                        put_raw(
                            buf,
                            inner.x,
                            ry,
                            1,
                            "▌",
                            Style::default().fg(C_ACCENT).bg(bg).add_modifier(bold()),
                        );
                    }
                    // Category column: 11 content cells + gap, so
                    // "CONNECTIONS" never gets truncated with an ellipsis.
                    let cat = item.category.to_uppercase();
                    put_raw(
                        buf,
                        inner.x + 2,
                        ry,
                        12,
                        &fit(&cat, 11),
                        Style::default()
                            .fg(if selected { C_CYAN } else { C_FAINT })
                            .bg(bg)
                            .add_modifier(if selected { bold() } else { Modifier::empty() }),
                    );
                    let hint = fit(&item.hint, 30);
                    let hint_w = display_width(&hint) as u16;
                    let show_hint = hint_w > 0 && inner.width > 44 + hint_w;
                    let label_x = inner.x + 14;
                    let label_w = inner
                        .width
                        .saturating_sub(15 + if show_hint { hint_w + 1 } else { 0 });
                    put(
                        buf,
                        label_x,
                        ry,
                        label_w,
                        &item.label,
                        Style::default()
                            .fg(if selected { WHITE } else { C_TEXT })
                            .bg(bg)
                            .add_modifier(if selected { bold() } else { Modifier::empty() }),
                    );
                    if show_hint {
                        put_right(
                            buf,
                            inner.x,
                            ry,
                            inner.width.saturating_sub(1),
                            &hint,
                            Style::default()
                                .fg(if selected { C_MUTED } else { C_FAINT })
                                .bg(bg),
                        );
                    }
                    hits.push(HitZone {
                        rect: row,
                        hit: Hit::PaletteItem(fidx),
                    });
                }
            }
            let footer = format!(
                "{} of {} · ↑↓ navigate · Enter run · Esc close · type to filter",
                len,
                p.items.len()
            );
            put_centered(
                buf,
                Rect::new(inner.x, footer_y, inner.width, 1),
                footer_y,
                &footer,
                Style::default().fg(C_FAINT).bg(C_SURFACE),
            );
        }),
        inner,
    );
}

// ---------------------------------------------------------------------------
// Help
// ---------------------------------------------------------------------------

fn help_lines() -> Vec<Line<'static>> {
    let section = |title: &str| {
        Line::from(Span::styled(
            title.to_string(),
            Style::default().fg(C_ACCENT).add_modifier(bold()),
        ))
    };
    let item = |key: &str, desc: &str| {
        Line::from(vec![
            Span::styled(
                format!("  {key:<18}"),
                Style::default().fg(C_CYAN).add_modifier(bold()),
            ),
            Span::styled(desc.to_string(), Style::default().fg(C_TEXT)),
        ])
    };
    let note = |text: &str| {
        Line::from(Span::styled(
            format!("  {text}"),
            Style::default().fg(C_MUTED),
        ))
    };
    vec![
        section("GLOBAL"),
        item(
            "Ctrl+P",
            "Command palette: every action, table, snippet and connection",
        ),
        item(
            "Cmd+, / Ctrl+, / F9",
            "Settings: AI assistant (off by default), model, context, tool paths, data page size",
        ),
        item("F1", "This help"),
        item(
            "F2",
            "Toggle AI assistant (when disabled, opens Settings instead)",
        ),
        item(
            "F3",
            "Insert the SQL block from the last AI response into the editor",
        ),
        item("F4", "Focus the sidebar (Esc returns)"),
        item(
            "Alt+1/2/3",
            "Switch workspace: Query / Data / Backups (Ctrl+1/2/3 is also accepted)",
        ),
        item("Ctrl+S", "Save the editor's SQL as a snippet"),
        item(
            "Ctrl+L",
            "Clear the SQL editor (in Editor focus; undo with Ctrl+Z)",
        ),
        item("F6", "Refresh schema (and reload the active table page)"),
        item(
            "Ctrl+Q / Ctrl+C",
            "Quit (asks first if a query, AI call or backup is running)",
        ),
        item(
            "Ctrl+P → Query history",
            "Search past queries (SQL, connection, summary); Enter loads one into the editor",
        ),
        Line::from(""),
        section("SQL EDITOR"),
        item(
            "F5 / Ctrl+Enter",
            "Run all SQL in the editor (F5 is the most portable)",
        ),
        item("Ctrl+L", "Clear the whole editor in one undoable step"),
        item(
            "Enter",
            "New line with auto-indent; Tab inserts 2 spaces; Shift+Tab outdents",
        ),
        item(
            "Ctrl+Z / Ctrl+Y",
            "Undo / redo (Ctrl+Z also restores replaced snippets or AI SQL)",
        ),
        item(
            "Ctrl+A / Ctrl+E",
            "Start / end of line (Home toggles indent)",
        ),
        item("Ctrl+U / Ctrl+K", "Delete to line start / line end"),
        item(
            "Ctrl+W",
            "Delete previous word; Ctrl+Left/Right move by word",
        ),
        item(
            "Mouse drag",
            "Select text; Ctrl+C copies selection via OSC 52",
        ),
        item("Esc", "Move focus to the results grid"),
        Line::from(""),
        section("RESULTS GRID"),
        item(
            "Arrows / PgUp PgDn",
            "Move between cells and rows; Home/End jump to first/last column",
        ),
        item("Ctrl+Home / Ctrl+End", "Jump to first / last cell"),
        item("Enter", "Open row detail (full values, selectable fields)"),
        item(
            "y / Y",
            "Copy selected cell / selected row (TSV) via OSC 52",
        ),
        item(
            "[ / ]",
            "Switch between result sets in a multi-statement script",
        ),
        item(
            "type any text",
            "Jump straight back to editing SQL without pressing Esc",
        ),
        item(
            "Mouse",
            "Click a cell to select; double-click for row detail; wheel scrolls rows",
        ),
        Line::from(""),
        section("DATA BROWSER"),
        item(
            "F4 then Enter",
            "Objects tab: browse the selected table or view",
        ),
        item(
            "Arrows / hjkl",
            "Move cell cursor; PgUp/PgDn jump a viewport; g/G first/last row",
        ),
        item(
            "Enter / e / dbl-click",
            "Edit the selected cell inline (tables with a primary key only)",
        ),
        item(
            "In edit bar",
            "Enter saves · Esc cancels · F8 toggles NULL · Ctrl+U clears draft · click Save/Cancel/NULL",
        ),
        item(
            "o",
            "Open read-only row detail with all fields; y copies cell; Y copies row as TSV",
        ),
        item(
            "f or /",
            "Edit the WHERE filter; Enter or Tab applies, Esc cancels",
        ),
        item("s", "Cycle sort on the selected column (asc → desc → none)"),
        item(
            "Click header",
            "Same sort cycle; click toolbar Prev/Next/Refresh/Filter/Clear",
        ),
        item(
            "[ / ]",
            "Previous / next page (respects the Data page size in Settings)",
        ),
        item(
            "Ctrl+← / Ctrl+→",
            "Switch data tabs; Ctrl+W closes the active tab",
        ),
        item("r", "Reload current page; Esc returns to the SQL editor"),
        note(
            "Inline edits are UPDATE statements matched by every primary-key column from the loaded row. Views, tables without a primary key and BLOB cells are read-only. Edits are never written until Enter/Save; failures reopen the draft so you can fix it.",
        ),
        Line::from(""),
        section("SIDEBAR"),
        item(
            "F4",
            "Focus connections; Tab switches between Connections and Objects/Saved",
        ),
        item(
            "Connections",
            "↑↓ select · Enter connect · a new · e edit · d delete · x disconnect",
        ),
        note(
            "New SQLite connection: an existing file opens directly. If the file does not exist, Save asks a second time before creating a new empty database (existing files are never overwritten).",
        ),
        item(
            "Objects/Saved",
            "↑↓ select · ←/→ switch tabs · Enter browse or load SQL",
        ),
        item(
            "Saved snippets",
            "Enter replaces editor SQL (Ctrl+Z undoes) · d deletes · Ctrl+S saves",
        ),
        item(
            "Right-click",
            "Context menu for connections, snippets, tables, jobs and data tabs",
        ),
        Line::from(""),
        section("BACKUPS"),
        item("n", "New backup job (needs at least one connection)"),
        item("e / Enter", "Edit selected job; ↑↓ select a job"),
        item("r", "Run selected job now (even when paused or manual)"),
        item("p / Space", "Pause or resume the selected job's schedule"),
        item(
            "d / Delete",
            "Delete selected job (existing archive files are never deleted)",
        ),
        note(
            "Schedules run while pgrs is open and catch up once after a missed run. Archives are written atomically with 0600 permissions; retention only removes archives created by that job matching its exact prefix.",
        ),
        note(
            "SQLite snapshots use the online backup API plus integrity_check; SQL dumps replay in sqlite3. PostgreSQL backups use pg_dump (install client tools or set PGRS_PG_DUMP).",
        ),
        Line::from(""),
        section("AI ASSISTANT (OFF BY DEFAULT)"),
        item(
            "Cmd+, / Ctrl+, / F9",
            "Settings: enable AI, choose tool and model, binary override, context switches, limits, timeout",
        ),
        item(
            "F2",
            "Open/close the drawer once enabled; tools are detected on PATH: opencode, claude, codex",
        ),
        item(
            "Enter",
            "Send your Ask prompt; Explain / Optimize / Fix use the editor SQL",
        ),
        item(
            "F3",
            "Insert SQL: replace editor SQL with the last fenced SQL block (undoable)",
        ),
        item("Stop", "Cancel the running local CLI process"),
        item(
            "↑↓ PgUp PgDn",
            "Scroll the response while the prompt is focused; wheel also scrolls output",
        ),
        note(
            "The assistant launches nothing until enabled in Settings. Schema, current SQL and last-error context can each be switched off; binary paths and model names can be overridden per tool; requests time out after the configured 10–600 seconds.",
        ),
        note(
            "Only enabled context sections are placed in the prompt (never passwords or row data). Each call runs in a temporary directory with DB credential env vars removed.",
        ),
        Line::from(""),
        section("MOUSE & CLIPBOARD"),
        item(
            "Clicks",
            "Header chips, sidebar rows & tabs, toolbar pills, cells, tabs — clicking a panel background or title focuses that region",
        ),
        item(
            "Double-click",
            "Editor text selects a word (triple-click selects the line); result/data cell opens detail/edit; backup job edits; history row loads",
        ),
        item(
            "Wheel",
            "Scrolls lists, grids, the SQL editor (next key snaps back to the cursor), dialogs and the AI response",
        ),
        item(
            "Drag editor",
            "Select text; Shift-click extends the selection; clicking the gutter moves the cursor to that line",
        ),
        note(
            "Clicking anywhere outside an inline cell editor or an unapplied filter draft cancels it in the same click and performs the new action.",
        ),
        note(
            "Copying uses OSC 52 (terminal clipboard). If your terminal or tmux blocks OSC 52, hold Shift while dragging to use native terminal selection.",
        ),
        Line::from(""),
        section("SECURITY NOTES"),
        note(
            "Vault file ~/.config/pgrs/vault.pgv is encrypted with XChaCha20-Poly1305; the key comes from Argon2id (64 MiB, 3 passes). The file is 0600 and writes are atomic.",
        ),
        note(
            "Connection passwords are stored only inside the encrypted payload. They are masked in forms and never sent to AI tools. Lock the vault from the header chip, Ctrl+P, or quit.",
        ),
        note(
            "No database statement is ever executed implicitly: inline cell edits are saved only when you confirm them, and everything else happens when you run SQL.",
        ),
    ]
}

fn draw_help(frame: &mut Frame, app: &mut App, area: Rect, layout: &mut LayoutInfo) {
    let w = area.width.saturating_sub(4).clamp(46, 78);
    let h = area.height.saturating_sub(2).clamp(10, 23);
    let rect = centered_rect(area, w, h);
    layout.modal = Some(rect);
    let block = modal_block(
        Line::from(Span::styled(
            " ? Help & Shortcuts ",
            Style::default().fg(C_ACCENT).add_modifier(bold()),
        )),
        Some(Line::from(Span::styled(
            " ↑↓/PgUp PgDn scroll · Esc close ",
            Style::default().fg(C_FAINT),
        ))),
        C_BORDER_FOCUS,
        C_SURFACE,
    );
    let inner = block.inner(rect);
    frame.render_widget(
        Painter(move |buf: &mut Buffer, r: Rect| clear_modal(buf, r, C_SURFACE)),
        rect,
    );
    frame.render_widget(block, rect);
    if inner.width < 20 || inner.height < 2 {
        return;
    }
    let lines = help_lines();
    frame.render_widget(
        Painter(|buf: &mut Buffer, inner: Rect| {
            let Some(Overlay::Help(h)) = app.overlay.as_mut() else {
                return;
            };
            let text_rect = Rect::new(
                inner.x + 1,
                inner.y,
                inner.width.saturating_sub(2),
                inner.height,
            );
            let width = text_rect.width.max(1) as usize;
            let wrapped: Vec<Line<'static>> = lines
                .iter()
                .flat_map(|line| {
                    let flat: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
                    if display_width(&flat) <= width {
                        return vec![line.clone()];
                    }
                    // Help item lines are [key column (20 cells), description].
                    // Wrap descriptions with a hanging indent and keep both
                    // colours instead of flattening the whole line.
                    if line.spans.len() >= 2 && display_width(line.spans[0].content.as_ref()) == 20
                    {
                        let key = line.spans[0].clone();
                        let desc: String =
                            line.spans[1..].iter().map(|s| s.content.as_ref()).collect();
                        let desc_style = line.spans[1].style;
                        let desc_width = width.saturating_sub(21).max(8);
                        let parts = wrap_text(&desc, desc_width);
                        let mut out = Vec::new();
                        for (i, part) in parts.into_iter().enumerate() {
                            if i == 0 {
                                out.push(Line::from(vec![
                                    Span::styled(key.content.to_string(), key.style),
                                    Span::styled(part, desc_style),
                                ]));
                            } else {
                                out.push(Line::from(Span::styled(
                                    format!("{}{}", " ".repeat(20), part),
                                    desc_style,
                                )));
                            }
                        }
                        return out;
                    }
                    let style = line.spans.first().map(|s| s.style).unwrap_or_default();
                    let lead = if flat.starts_with("  ") { "  " } else { "" };
                    let lead_w = if lead.is_empty() { 0 } else { 2 };
                    let body = flat.strip_prefix(lead).unwrap_or(&flat);
                    wrap_text(body, width.saturating_sub(lead_w).max(8))
                        .into_iter()
                        .map(|part| Line::from(Span::styled(format!("{lead}{part}"), style)))
                        .collect()
                })
                .collect();
            let total = wrapped.len();
            h.max_scroll = total.saturating_sub(text_rect.height as usize);
            h.scroll = h.scroll.min(h.max_scroll);
            let para = Paragraph::new(wrapped)
                .style(Style::default().bg(C_SURFACE).fg(C_TEXT))
                .scroll((h.scroll.min(u16::MAX as usize) as u16, 0));
            render_paragraph(buf, para, text_rect);
            // scroll indicator
            if h.max_scroll > 0 {
                let pct = h.scroll as f64 / h.max_scroll as f64;
                let yy = inner.y + (pct * (inner.height.saturating_sub(1)) as f64) as u16;
                put_raw(
                    buf,
                    inner.right().saturating_sub(1),
                    yy.min(inner.bottom().saturating_sub(1)),
                    1,
                    "█",
                    Style::default().fg(C_ACCENT).bg(C_SURFACE),
                );
            }
        }),
        inner,
    );
}

// ---------------------------------------------------------------------------
// Record detail
// ---------------------------------------------------------------------------

struct RecordFieldRender {
    col_idx: usize,
    header: Line<'static>,
    value_lines: Vec<Line<'static>>,
    height: usize,
}

fn draw_record(
    frame: &mut Frame,
    app: &mut App,
    area: Rect,
    hits: &mut Vec<HitZone>,
    layout: &mut LayoutInfo,
) {
    let w = area.width.saturating_sub(4).clamp(42, 74);
    let h = area.height.saturating_sub(2).clamp(9, 22);
    let rect = centered_rect(area, w, h);
    layout.modal = Some(rect);
    let Some(Overlay::Record(m)) = app.overlay.as_ref() else {
        return;
    };
    let title = m.title.clone();
    let block = modal_block(
        Line::from(vec![
            Span::styled(
                " Record ",
                Style::default().fg(C_ACCENT).add_modifier(bold()),
            ),
            Span::styled(format!("· {title} "), Style::default().fg(C_MUTED)),
        ]),
        Some(Line::from(Span::styled(
            " y copy · Y row · Esc close ",
            Style::default().fg(C_FAINT),
        ))),
        C_BORDER_FOCUS,
        C_SURFACE,
    );
    let inner = block.inner(rect);
    frame.render_widget(
        Painter(move |buf: &mut Buffer, r: Rect| clear_modal(buf, r, C_SURFACE)),
        rect,
    );
    frame.render_widget(block, rect);
    if inner.width < 16 || inner.height < 2 {
        return;
    }
    let value_w = inner.width.saturating_sub(4) as usize;
    frame.render_widget(
        Painter(|buf: &mut Buffer, inner: Rect| {
            let Some(Overlay::Record(m)) = app.overlay.as_mut() else {
                return;
            };
            // Build wrapped field blocks (display-clipped at 6000 chars).
            let mut fields: Vec<RecordFieldRender> = Vec::with_capacity(m.columns.len());
            for (ci, name) in m.columns.iter().enumerate() {
                let cell = m.cells.get(ci);
                let (kind, raw) = match cell {
                    Some(c) => (c.kind, c.text.clone()),
                    None => (CellKind::Null, String::new()),
                };
                let is_null = cell.map(|c| c.is_null()).unwrap_or(true);
                let clipped: String = if raw.chars().count() > 6000 {
                    let mut s: String = raw.chars().take(6000).collect();
                    s.push_str("\n… (truncated for display — press y to copy the full value)");
                    s
                } else {
                    raw
                };
                let mut value_lines: Vec<Line<'static>> = Vec::new();
                let text_style = match kind {
                    CellKind::Null => Style::default()
                        .fg(C_FAINT)
                        .bg(C_SURFACE)
                        .add_modifier(italic()),
                    CellKind::Number => Style::default().fg(C_CYAN).bg(C_SURFACE),
                    CellKind::Blob => Style::default().fg(C_PURPLE).bg(C_SURFACE),
                    CellKind::Text => Style::default().fg(C_TEXT).bg(C_SURFACE),
                };
                if is_null {
                    value_lines.push(Line::from(Span::styled("  NULL", text_style)));
                } else {
                    for line in clipped.split('\n') {
                        let wrapped = wrap_text(line, value_w.max(8));
                        for part in wrapped {
                            value_lines
                                .push(Line::from(Span::styled(format!("  {part}"), text_style)));
                        }
                        if value_lines.len() > 400 {
                            value_lines.truncate(400);
                            break;
                        }
                    }
                }
                let selected = ci == m.selected;
                let mut header_spans = vec![Span::styled(
                    if selected { "▸ " } else { "  " },
                    Style::default()
                        .fg(if selected { C_ACCENT } else { C_FAINT })
                        .bg(if selected { C_SELECT } else { C_SURFACE })
                        .add_modifier(bold()),
                )];
                header_spans.push(Span::styled(
                    name.clone(),
                    Style::default()
                        .fg(if selected { WHITE } else { C_TEXT })
                        .bg(if selected { C_SELECT } else { C_SURFACE })
                        .add_modifier(bold()),
                ));
                header_spans.push(Span::styled(
                    format!("  {}", record_kind_label(kind, is_null)),
                    Style::default()
                        .fg(C_FAINT)
                        .bg(if selected { C_SELECT } else { C_SURFACE }),
                ));
                let height = 1 + value_lines.len() + 1; // header + values + gap
                fields.push(RecordFieldRender {
                    col_idx: ci,
                    header: Line::from(header_spans),
                    value_lines,
                    height,
                });
            }
            // Flatten with indices and keep the selected field visible.
            let mut total_lines = 0usize;
            let mut selected_start = 0usize;
            let mut offsets: Vec<(usize, usize)> = Vec::with_capacity(fields.len());
            for f in &fields {
                offsets.push((total_lines, f.height));
                if f.col_idx == m.selected {
                    selected_start = total_lines;
                }
                total_lines += f.height;
            }
            m.field_offsets = offsets;
            let view_h = inner.height as usize;
            m.max_scroll = total_lines.saturating_sub(view_h);
            let selected_h = fields
                .iter()
                .find(|f| f.col_idx == m.selected)
                .map(|f| f.height)
                .unwrap_or(1);
            if selected_start < m.scroll {
                m.scroll = selected_start;
            }
            if selected_start + selected_h > m.scroll + view_h {
                m.scroll = selected_start + selected_h - view_h;
            }
            m.scroll = m.scroll.min(m.max_scroll);
            let scroll = m.scroll;
            let mut line_no = 0usize;
            for f in &fields {
                let block_start = line_no;
                // header
                let hy = inner.y as i32 + block_start as i32 - scroll as i32;
                if hy >= inner.y as i32 && hy < inner.bottom() as i32 {
                    let y = hy as u16;
                    let sel = f.col_idx == m.selected;
                    hits.push(HitZone {
                        rect: Rect::new(inner.x, y, inner.width, 1),
                        hit: Hit::RecordField(f.col_idx),
                    });
                    let line = f.header.clone();
                    Widget::render(
                        Paragraph::new(line),
                        Rect::new(inner.x, y, inner.width, 1),
                        buf,
                    );
                    let _ = sel;
                }
                line_no += 1;
                for vline in &f.value_lines {
                    let vy = inner.y as i32 + line_no as i32 - scroll as i32;
                    if vy >= inner.y as i32 && vy < inner.bottom() as i32 {
                        let y = vy as u16;
                        Widget::render(
                            Paragraph::new(vline.clone()),
                            Rect::new(inner.x, y, inner.width, 1),
                            buf,
                        );
                    }
                    line_no += 1;
                }
                line_no += 1; // gap
            }
        }),
        inner,
    );
}

fn record_kind_label(kind: CellKind, is_null: bool) -> &'static str {
    if is_null {
        "NULL"
    } else {
        match kind {
            CellKind::Number => "number",
            CellKind::Blob => "blob",
            CellKind::Text => "text",
            CellKind::Null => "NULL",
        }
    }
}

// ---------------------------------------------------------------------------
// Query history
// ---------------------------------------------------------------------------

fn draw_history(
    frame: &mut Frame,
    app: &mut App,
    area: Rect,
    hits: &mut Vec<HitZone>,
    layout: &mut LayoutInfo,
) {
    let w = area.width.saturating_sub(4).clamp(46, 82);
    let h = area.height.saturating_sub(4).clamp(12, 22);
    let rect = centered_rect(area, w, h);
    layout.modal = Some(rect);
    let (stored, visible) = match app.overlay.as_ref() {
        Some(Overlay::History(h)) => (h.items.len(), h.filtered.len()),
        _ => (0, 0),
    };
    let block = modal_block(
        Line::from(vec![
            Span::styled(
                " ↺ Query History ",
                Style::default().fg(C_ACCENT).add_modifier(bold()),
            ),
            Span::styled(
                format!("· {visible} of {stored} · newest first "),
                Style::default().fg(C_FAINT),
            ),
        ]),
        Some(Line::from(Span::styled(
            " Esc close · Enter load into editor ",
            Style::default().fg(C_FAINT),
        ))),
        C_BORDER_FOCUS,
        C_SURFACE,
    );
    let inner = block.inner(rect);
    frame.render_widget(
        Painter(move |buf: &mut Buffer, r: Rect| clear_modal(buf, r, C_SURFACE)),
        rect,
    );
    frame.render_widget(block, rect);
    if inner.width < 20 || inner.height < 6 {
        return;
    }
    frame.render_widget(
        Painter(|buf: &mut Buffer, inner: Rect| {
            let Some(Overlay::History(hist)) = app.overlay.as_mut() else {
                return;
            };
            // Search row: typing narrows the list; arrows still navigate.
            let search_y = inner.y;
            put_raw(
                buf,
                inner.x + 1,
                search_y,
                1,
                "›",
                Style::default()
                    .fg(C_ACCENT)
                    .bg(C_SURFACE)
                    .add_modifier(bold()),
            );
            let search_rect = Rect::new(inner.x + 3, search_y, inner.width.saturating_sub(4), 1);
            draw_input(
                buf,
                search_rect,
                &hist.filter,
                true,
                "Filter history — SQL, connection, summary…",
                C_TEXT,
                INPUT_BG,
            );
            let divider_y = search_y + 1;
            put_raw(
                buf,
                inner.x,
                divider_y,
                inner.width,
                &"─".repeat(inner.width as usize),
                Style::default().fg(C_BORDER).bg(C_SURFACE),
            );
            let list_y = search_y + 2;
            let footer_y = inner.bottom().saturating_sub(1);
            let list_h = footer_y.saturating_sub(list_y) as usize;
            if list_h == 0 {
                return;
            }
            let len = hist.filtered.len();
            if len == 0 {
                let msg = if hist.items.is_empty() {
                    "No queries yet — run something with F5."
                } else {
                    "No history entries match this filter."
                };
                put_centered(
                    buf,
                    Rect::new(inner.x, list_y, inner.width, list_h as u16),
                    list_y + (list_h as u16) / 2,
                    msg,
                    Style::default().fg(C_FAINT).bg(C_SURFACE),
                );
            } else {
                let sel = hist.selected.min(len - 1);
                if sel < hist.scroll {
                    hist.scroll = sel;
                }
                if sel >= hist.scroll + list_h {
                    hist.scroll = sel + 1 - list_h;
                }
                hist.scroll = hist.scroll.min(len.saturating_sub(list_h));
                let scroll = hist.scroll;
                for r in 0..list_h {
                    let fidx = scroll + r;
                    if fidx >= len {
                        break;
                    }
                    let entry = &hist.items[hist.filtered[fidx]];
                    let y = list_y + r as u16;
                    let selected = fidx == sel;
                    let bg = if selected { C_SELECT_BRIGHT } else { C_SURFACE };
                    let row = Rect::new(inner.x, y, inner.width, 1);
                    fill_spaces(buf, row, Style::default().bg(bg));
                    if selected {
                        put_raw(
                            buf,
                            inner.x,
                            y,
                            1,
                            "▌",
                            Style::default().fg(C_ACCENT).bg(bg).add_modifier(bold()),
                        );
                    }
                    let time = crate::backup::format_local_ts(entry.ts, "%m-%d %H:%M");
                    put_raw(
                        buf,
                        inner.x + 1,
                        y,
                        11,
                        &time,
                        Style::default().fg(C_FAINT).bg(bg),
                    );
                    put_raw(
                        buf,
                        inner.x + 13,
                        y,
                        1,
                        if entry.ok { "✓" } else { "✕" },
                        Style::default()
                            .fg(if entry.ok { C_GREEN } else { C_RED })
                            .bg(bg)
                            .add_modifier(bold()),
                    );
                    put_raw(
                        buf,
                        inner.x + 15,
                        y,
                        6,
                        entry.kind.short(),
                        Style::default().fg(C_PURPLE).bg(bg),
                    );
                    let conn = fit(&entry.connection, 13);
                    let conn_w = display_width(&conn) as u16;
                    put_raw(
                        buf,
                        inner.x + 22,
                        y,
                        conn_w,
                        &conn,
                        Style::default().fg(C_MUTED).bg(bg),
                    );
                    let sql_x = 23 + conn_w;
                    let sql_w = inner.width.saturating_sub(sql_x + 1);
                    put(
                        buf,
                        inner.x + sql_x,
                        y,
                        sql_w,
                        &crate::sql::compact_preview(&entry.sql, 160),
                        Style::default()
                            .fg(if selected { WHITE } else { C_TEXT })
                            .bg(bg)
                            .add_modifier(if selected { bold() } else { Modifier::empty() }),
                    );
                    hits.push(HitZone {
                        rect: row,
                        hit: Hit::HistoryItem(fidx),
                    });
                }
            }
            put_centered(
                buf,
                Rect::new(inner.x, footer_y, inner.width, 1),
                footer_y,
                "↑↓ select · Enter load · history is stored inside the encrypted vault",
                Style::default().fg(C_FAINT).bg(C_SURFACE),
            );
        }),
        inner,
    );
}

// ---------------------------------------------------------------------------
// Context menu
// ---------------------------------------------------------------------------

fn draw_context(
    frame: &mut Frame,
    app: &mut App,
    area: Rect,
    hits: &mut Vec<HitZone>,
    layout: &mut LayoutInfo,
) {
    let Some(Overlay::Context(menu)) = app.overlay.as_ref() else {
        return;
    };
    let items: Vec<ContextItem> = menu.items.clone();
    let anchor_x = menu.x;
    let anchor_y = menu.y;
    let selected = menu.selected.min(items.len().saturating_sub(1));
    if items.is_empty() {
        return;
    }
    let label_w = items
        .iter()
        .map(|i| display_width(&i.label))
        .max()
        .unwrap_or(10)
        .min(34);
    let hint_w = items
        .iter()
        .map(|i| display_width(&i.hint))
        .max()
        .unwrap_or(0)
        .min(12);
    let w = ((label_w + hint_w + 7) as u16).clamp(22, area.width.saturating_sub(2).max(22));
    let h = (items.len() as u16 + 2).min(area.height.saturating_sub(1));
    let x = anchor_x.min(area.right().saturating_sub(w)).max(area.x);
    let y = if anchor_y + h <= area.bottom() {
        anchor_y
    } else {
        anchor_y.saturating_sub(h).max(area.y)
    };
    let rect = Rect::new(x, y, w, h);
    layout.modal = Some(rect);
    let block = modal_block(
        Line::from(Span::styled(
            " Actions ",
            Style::default().fg(C_FAINT).add_modifier(bold()),
        )),
        None,
        C_BORDER,
        C_SURFACE,
    );
    let inner = block.inner(rect);
    frame.render_widget(
        Painter(move |buf: &mut Buffer, r: Rect| clear_modal(buf, r, C_SURFACE)),
        rect,
    );
    frame.render_widget(block, rect);
    if inner.width < 8 || inner.height == 0 {
        return;
    }
    frame.render_widget(
        Painter(|buf: &mut Buffer, inner: Rect| {
            for (i, item) in items.iter().enumerate() {
                let y = inner.y + i as u16;
                if y >= inner.bottom() {
                    break;
                }
                let sel = i == selected && item.enabled;
                let bg = if sel { C_SELECT_BRIGHT } else { C_SURFACE };
                let row = Rect::new(inner.x, y, inner.width, 1);
                fill_spaces(buf, row, Style::default().bg(bg));
                let hw = if item.hint.is_empty() {
                    0
                } else {
                    display_width(&item.hint) as u16
                };
                let label_w = inner.width.saturating_sub(hw + 2);
                put(
                    buf,
                    inner.x + 1,
                    y,
                    label_w,
                    &item.label,
                    Style::default()
                        .fg(if !item.enabled {
                            C_FAINT
                        } else if sel {
                            WHITE
                        } else {
                            C_TEXT
                        })
                        .bg(bg)
                        .add_modifier(if sel { bold() } else { Modifier::empty() }),
                );
                if hw > 0 {
                    put_right(
                        buf,
                        inner.x,
                        y,
                        inner.width.saturating_sub(1),
                        &item.hint,
                        Style::default().fg(C_FAINT).bg(bg),
                    );
                }
                if item.enabled {
                    hits.push(HitZone {
                        rect: row,
                        hit: Hit::ContextItem(i),
                    });
                }
            }
        }),
        inner,
    );
}

// ---------------------------------------------------------------------------
// Settings (AI assistant + data browser)
// ---------------------------------------------------------------------------

fn draw_settings_form(
    frame: &mut Frame,
    app: &mut App,
    area: Rect,
    hits: &mut Vec<HitZone>,
    layout: &mut LayoutInfo,
) {
    let overrides = match app.overlay.as_ref() {
        Some(Overlay::Settings(f)) => f.effective_overrides(),
        _ => return,
    };
    let tools = ai::detect_tools_with_overrides(&overrides);
    let w = area.width.saturating_sub(4).clamp(54, 74);
    let need_inner = SETTINGS_FIELDS.len() as u16 + 3;
    let h = (need_inner + 2).min(area.height.saturating_sub(2)).max(12);
    let rect = centered_rect(area, w, h);
    layout.modal = Some(rect);
    let block = modal_block(
        Line::from(vec![
            Span::styled(
                " ⚙ Settings ",
                Style::default().fg(C_ACCENT).add_modifier(bold()),
            ),
            Span::styled(
                "· stored in the encrypted vault ",
                Style::default().fg(C_FAINT),
            ),
        ]),
        Some(Line::from(Span::styled(
            " Esc cancel · Ctrl+S save ",
            Style::default().fg(C_FAINT),
        ))),
        C_BORDER_FOCUS,
        C_SURFACE,
    );
    let inner = block.inner(rect);
    frame.render_widget(
        Painter(move |buf: &mut Buffer, r: Rect| clear_modal(buf, r, C_SURFACE)),
        rect,
    );
    frame.render_widget(block, rect);
    if inner.width < 34 || inner.height < 6 {
        return;
    }
    frame.render_widget(
        Painter(|buf: &mut Buffer, inner: Rect| {
            let Some(Overlay::Settings(f)) = app.overlay.as_mut() else {
                return;
            };
            let x = inner.x + 2;
            let cw = inner.width.saturating_sub(4);
            let label_w: u16 = 22;
            let cx = x + label_w;
            let ctrl_w = cw.saturating_sub(label_w);
            let feedback_y = inner.bottom().saturating_sub(3);
            let dim_ai = !f.ai_enabled;
            // At very small terminal heights, scroll the field window so the
            // active field always stays visible instead of being clipped.
            let visible_rows = feedback_y.saturating_sub(inner.y) as usize;
            let total_fields = SETTINGS_FIELDS.len();
            let first_field = if visible_rows == 0 {
                0
            } else if f.active >= visible_rows {
                (f.active + 1 - visible_rows).min(total_fields.saturating_sub(visible_rows))
            } else {
                0
            };
            for (slot, (idx, field)) in SETTINGS_FIELDS
                .iter()
                .copied()
                .enumerate()
                .skip(first_field)
                .take(visible_rows)
                .enumerate()
            {
                let y = inner.y + slot as u16;
                let active = f.active == idx;
                hits.push(HitZone {
                    rect: Rect::new(x, y, cw, 1),
                    hit: Hit::FormField(idx),
                });
                let label_style = if active {
                    Style::default()
                        .fg(C_ACCENT)
                        .bg(C_SURFACE)
                        .add_modifier(bold())
                } else if dim_ai && field != SettingsField::Enabled {
                    Style::default().fg(C_FAINT).bg(C_SURFACE)
                } else {
                    Style::default().fg(C_MUTED).bg(C_SURFACE)
                };
                put_raw(
                    buf,
                    x,
                    y,
                    label_w.saturating_sub(1),
                    &format!("{} {}", if active { "▸" } else { " " }, field.label()),
                    label_style,
                );
                match field {
                    SettingsField::Enabled => {
                        let (label, style, bg) = if f.ai_enabled {
                            (
                                "Enabled",
                                Style::default().fg(C_GREEN).add_modifier(bold()),
                                super::C_SUCCESS_BG,
                            )
                        } else {
                            (
                                "Disabled",
                                Style::default().fg(C_MUTED).add_modifier(bold()),
                                C_SURFACE_HI,
                            )
                        };
                        if let Some(r) = pill(buf, cx, y, x + cw, label, style, bg) {
                            hits.push(HitZone {
                                rect: r,
                                hit: Hit::SettingsToggle(idx),
                            });
                            let next_x = r.right() + 1;
                            if next_x + 10 < x + cw {
                                let note = if f.ai_enabled {
                                    "default is off"
                                } else {
                                    "default: off"
                                };
                                put_raw(
                                    buf,
                                    next_x,
                                    y,
                                    x + cw - next_x,
                                    note,
                                    Style::default().fg(C_FAINT).bg(C_SURFACE),
                                );
                            }
                        }
                    }
                    SettingsField::Tool => {
                        let mut px = cx;
                        for tool in &tools {
                            let selected = f.tool == tool.kind;
                            let avail = tool.available();
                            let label =
                                format!("{} {}", if avail { "●" } else { "○" }, tool.kind.name());
                            let (style, bg) = if selected {
                                (
                                    Style::default()
                                        .fg(if avail { C_PURPLE } else { C_AMBER })
                                        .add_modifier(bold()),
                                    C_SELECT,
                                )
                            } else if avail {
                                (Style::default().fg(C_TEXT), C_SURFACE_HI)
                            } else {
                                (Style::default().fg(C_FAINT), C_SURFACE_HI)
                            };
                            if let Some(r) = pill(buf, px, y, x + cw, &label, style, bg) {
                                hits.push(HitZone {
                                    rect: r,
                                    hit: Hit::SettingsTool(tool.kind),
                                });
                                px = r.right();
                            } else {
                                break;
                            }
                        }
                    }
                    SettingsField::Model => {
                        let rect = Rect::new(cx, y, ctrl_w, 1);
                        let placeholder = match f.tool {
                            ai::ToolKind::Opencode => "provider/model (blank = tool default)",
                            ai::ToolKind::Claude => "alias or model name (blank = default)",
                            ai::ToolKind::Codex => "model id (blank = tool default)",
                        };
                        draw_input(
                            buf,
                            rect,
                            &f.model_override,
                            active,
                            placeholder,
                            C_TEXT,
                            INPUT_BG,
                        );
                    }
                    SettingsField::BinaryOverride => {
                        let rect = Rect::new(cx, y, ctrl_w, 1);
                        draw_input(
                            buf,
                            rect,
                            &f.binary_override,
                            active,
                            "auto-detect on PATH (optional)",
                            C_TEXT,
                            INPUT_BG,
                        );
                    }
                    SettingsField::IncludeSchema
                    | SettingsField::IncludeSql
                    | SettingsField::IncludeError => {
                        let on = match field {
                            SettingsField::IncludeSchema => f.include_schema,
                            SettingsField::IncludeSql => f.include_sql,
                            _ => f.include_last_error,
                        };
                        let (label, style, bg) = if on {
                            (
                                "Included",
                                Style::default().fg(C_GREEN).add_modifier(bold()),
                                super::C_SUCCESS_BG,
                            )
                        } else {
                            (
                                "Omitted",
                                Style::default().fg(C_AMBER).add_modifier(bold()),
                                super::C_WARN_BG,
                            )
                        };
                        if let Some(r) = pill(buf, cx, y, x + cw, label, style, bg) {
                            hits.push(HitZone {
                                rect: r,
                                hit: Hit::SettingsToggle(idx),
                            });
                            let next_x = r.right() + 1;
                            if next_x + 12 < x + cw {
                                let note = match field {
                                    SettingsField::IncludeSchema => "tables, views, columns",
                                    SettingsField::IncludeSql => "current editor SQL",
                                    _ => "last failed query error",
                                };
                                put_raw(
                                    buf,
                                    next_x,
                                    y,
                                    x + cw - next_x,
                                    note,
                                    Style::default().fg(C_FAINT).bg(C_SURFACE),
                                );
                            }
                        }
                    }
                    SettingsField::SchemaMax => {
                        let rect = Rect::new(cx, y, 10, 1);
                        draw_input(
                            buf,
                            rect,
                            &f.schema_max_chars,
                            active,
                            "12000",
                            C_TEXT,
                            INPUT_BG,
                        );
                        let sx = cx + 12;
                        if sx + 4 < x + cw {
                            put_raw(
                                buf,
                                sx,
                                y,
                                x + cw - sx,
                                "max schema chars (1000–100000)",
                                Style::default().fg(C_FAINT).bg(C_SURFACE),
                            );
                        }
                    }
                    SettingsField::Timeout => {
                        let rect = Rect::new(cx, y, 6, 1);
                        draw_input(
                            buf,
                            rect,
                            &f.timeout_seconds,
                            active,
                            "120",
                            C_TEXT,
                            INPUT_BG,
                        );
                        let sx = cx + 8;
                        if sx + 4 < x + cw {
                            put_raw(
                                buf,
                                sx,
                                y,
                                x + cw - sx,
                                "seconds before abort (10–600)",
                                Style::default().fg(C_FAINT).bg(C_SURFACE),
                            );
                        }
                    }
                    SettingsField::Extra => {
                        let rect = Rect::new(cx, y, ctrl_w, 1);
                        draw_input(
                            buf,
                            rect,
                            &f.extra_instructions,
                            active,
                            "optional style/dialect hints (max 500 chars)",
                            C_TEXT,
                            INPUT_BG,
                        );
                    }
                    SettingsField::PageSize => {
                        let mut px = cx;
                        for (pi, size) in PAGE_SIZE_OPTIONS.iter().enumerate() {
                            let selected = f.page_idx == pi;
                            let (style, bg) = if selected {
                                (Style::default().fg(C_ACCENT).add_modifier(bold()), C_SELECT)
                            } else {
                                (Style::default().fg(C_MUTED), C_SURFACE_HI)
                            };
                            if let Some(r) = pill(buf, px, y, x + cw, &size.to_string(), style, bg)
                            {
                                hits.push(HitZone {
                                    rect: r,
                                    hit: Hit::SettingsPage(pi),
                                });
                                px = r.right();
                            } else {
                                break;
                            }
                        }
                        if px + 12 < x + cw {
                            put_raw(
                                buf,
                                px + 1,
                                y,
                                x + cw - px - 1,
                                "rows per page",
                                Style::default().fg(C_FAINT).bg(C_SURFACE),
                            );
                        }
                    }
                }
            }

            // Feedback row: validation error, otherwise live tool status.
            if let Some(err) = &f.error {
                put(
                    buf,
                    x,
                    feedback_y,
                    cw,
                    &format!("✕ {err}"),
                    Style::default()
                        .fg(C_RED)
                        .bg(C_SURFACE)
                        .add_modifier(bold()),
                );
            } else {
                let tool = tools.iter().find(|t| t.kind == f.tool);
                let (msg, color) = match tool.and_then(|t| t.path.as_ref()) {
                    Some(path) => (format!("{} · {}", f.tool.name(), path.display()), C_GREEN),
                    None => (
                        format!(
                            "{} · not available — install it on PATH or set a binary override",
                            f.tool.name()
                        ),
                        C_AMBER,
                    ),
                };
                put(
                    buf,
                    x,
                    feedback_y,
                    cw,
                    &msg,
                    Style::default().fg(color).bg(C_SURFACE),
                );
            }

            let btn_y = inner.bottom().saturating_sub(2);
            let mut bx = x;
            if let Some(r) = pill(
                buf,
                bx,
                btn_y,
                x + cw,
                "Save settings",
                Style::default().fg(C_DARK).add_modifier(bold()),
                C_ACCENT,
            ) {
                hits.push(HitZone {
                    rect: r,
                    hit: Hit::FormSave,
                });
                bx = r.right() + 1;
            }
            if let Some(r) = pill(
                buf,
                bx,
                btn_y,
                x + cw,
                "Cancel",
                Style::default().fg(C_MUTED),
                C_SURFACE_HI,
            ) {
                hits.push(HitZone {
                    rect: r,
                    hit: Hit::FormCancel,
                });
            }
            put_centered(
                buf,
                Rect::new(x, inner.bottom() - 1, cw, 1),
                inner.bottom() - 1,
                "Tab field · ←→ change · Enter next/save · Ctrl+S save",
                Style::default().fg(C_FAINT).bg(C_SURFACE),
            );
        }),
        inner,
    );
}

fn conn_label(field: ConnField) -> &'static str {
    field.label()
}

fn conn_placeholder(field: ConnField) -> &'static str {
    match field {
        ConnField::Name => "e.g. Local analytics",
        ConnField::Path => "~/data/app.sqlite",
        ConnField::Host => "localhost",
        ConnField::Port => "5432",
        ConnField::Database => "app_production",
        ConnField::User => "postgres",
        ConnField::Password => "password (optional — stored encrypted)",
        ConnField::Kind | ConnField::Ssl => "",
    }
}

fn draw_connection_form(
    frame: &mut Frame,
    app: &mut App,
    area: Rect,
    hits: &mut Vec<HitZone>,
    layout: &mut LayoutInfo,
) {
    let (title, field_count) = match app.overlay.as_ref() {
        Some(Overlay::ConnectionForm(f)) => (f.title().to_string(), f.visible_fields().len()),
        _ => return,
    };
    let w = area.width.saturating_sub(4).clamp(48, 66);
    let need_inner = (field_count as u16) * 2 + 3;
    let h = (need_inner + 2).min(area.height.saturating_sub(2)).max(10);
    let rect = centered_rect(area, w, h);
    layout.modal = Some(rect);
    let spin = spinner(app).to_string();
    let block = modal_block(
        Line::from(vec![
            Span::styled(" ◈ ", Style::default().fg(C_ACCENT).add_modifier(bold())),
            Span::styled(title, Style::default().fg(C_TEXT).add_modifier(bold())),
            Span::raw(" "),
        ]),
        Some(Line::from(Span::styled(
            " Esc cancel · Ctrl+S save ",
            Style::default().fg(C_FAINT),
        ))),
        C_BORDER_FOCUS,
        C_SURFACE,
    );
    let inner = block.inner(rect);
    frame.render_widget(
        Painter(move |buf: &mut Buffer, r: Rect| clear_modal(buf, r, C_SURFACE)),
        rect,
    );
    frame.render_widget(block, rect);
    if inner.width < 24 || inner.height < 5 {
        return;
    }
    frame.render_widget(
        Painter(|buf: &mut Buffer, inner: Rect| {
            let Some(Overlay::ConnectionForm(f)) = app.overlay.as_mut() else {
                return;
            };
            let visible = f.visible_fields();
            let x = inner.x + 2;
            let cw = inner.width.saturating_sub(4);
            let feedback_y = inner.bottom().saturating_sub(3);
            let mut y = inner.y;
            for (idx, field) in visible.iter().copied().enumerate() {
                if y + 1 >= feedback_y {
                    break;
                }
                let active = f.active == idx;
                // Clicking the field label focuses it.
                hits.push(HitZone {
                    rect: Rect::new(x, y, cw, 2),
                    hit: Hit::FormField(idx),
                });
                let label = conn_label(field);
                let label_style = if active {
                    Style::default().fg(C_ACCENT).bg(C_SURFACE).add_modifier(bold())
                } else {
                    Style::default().fg(C_FAINT).bg(C_SURFACE)
                };
                put_raw(buf, x, y, cw, &format!("{}{label}", if active { "▸ " } else { "  " }), label_style);

                let value_y = y + 1;
                match field {
                    ConnField::Kind => {
                        let mut px = x;
                        for (kind, label) in [(DbKind::Sqlite, "SQLite"), (DbKind::Postgres, "PostgreSQL")] {
                            let selected = f.kind == kind;
                            let (style, bg) = if selected {
                                (Style::default().fg(C_ACCENT).add_modifier(bold()), C_SELECT)
                            } else {
                                (Style::default().fg(C_MUTED), C_SURFACE_HI)
                            };
                            if let Some(r) = pill(buf, px, value_y, x + cw, label, style, bg) {
                                hits.push(HitZone {
                                    rect: r,
                                    hit: Hit::FormConnKind(kind),
                                });
                                px = r.right();
                            } else {
                                break;
                            }
                        }
                    }
                    ConnField::Ssl => {
                        let mut px = x;
                        for mode in SslMode::ALL {
                            let selected = f.ssl == mode;
                            let (style, bg) = if selected {
                                (Style::default().fg(C_ACCENT).add_modifier(bold()), C_SELECT)
                            } else {
                                (Style::default().fg(C_MUTED), C_SURFACE_HI)
                            };
                            if let Some(r) = pill(buf, px, value_y, x + cw, mode.label(), style, bg) {
                                hits.push(HitZone {
                                    rect: r,
                                    hit: Hit::FormConnSsl(mode),
                                });
                                px = r.right();
                            } else {
                                break;
                            }
                        }
                    }
                    _ => {
                        if let Some(input) = f.field_input(field) {
                            let rect = Rect::new(x, value_y, cw, 1);
                            draw_input(
                                buf,
                                rect,
                                input,
                                active,
                                conn_placeholder(field),
                                C_TEXT,
                                INPUT_BG,
                            );
                        }
                    }
                }
                y += 2;
            }

            // Feedback line
            if let Some(err) = &f.error {
                let msg: String = err.split_whitespace().collect::<Vec<_>>().join(" ");
                put(
                    buf,
                    x,
                    feedback_y,
                    cw,
                    &format!("✕ {msg}"),
                    Style::default().fg(C_RED).bg(C_SURFACE).add_modifier(bold()),
                );
            } else if f.testing.is_some() {
                put(
                    buf,
                    x,
                    feedback_y,
                    cw,
                    &format!("{spin} Testing connection…"),
                    Style::default().fg(C_AMBER).bg(C_SURFACE),
                );
            } else {
                match &f.test_result {
                    Some(Ok(msg)) => {
                        let msg: String = msg.split_whitespace().collect::<Vec<_>>().join(" ");
                        put(
                            buf,
                            x,
                            feedback_y,
                            cw,
                            &format!("✓ {msg}"),
                            Style::default().fg(C_GREEN).bg(C_SURFACE),
                        );
                    }
                    Some(Err(msg)) => {
                        let msg: String = msg.split_whitespace().collect::<Vec<_>>().join(" ");
                        put(
                            buf,
                            x,
                            feedback_y,
                            cw,
                            &format!("✕ {msg}"),
                            Style::default().fg(C_RED).bg(C_SURFACE),
                        );
                    }
                    None => {
                        let hint = if f.kind == DbKind::Sqlite {
                            "SQLite: existing file, opened read-write (falls back to read-only)."
                        } else {
                            "Passwords are stored only inside the encrypted vault; TLS verifies certificates."
                        };
                        put(
                            buf,
                            x,
                            feedback_y,
                            cw,
                            hint,
                            Style::default().fg(C_FAINT).bg(C_SURFACE),
                        );
                    }
                }
            }

            // Buttons
            let btn_y = inner.bottom().saturating_sub(2);
            let mut bx = x;
            let test_label = if f.testing.is_some() {
                format!("{spin} Testing…")
            } else {
                "Test connection".to_string()
            };
            let test_style = Style::default().fg(C_TEXT);
            if let Some(r) = pill(buf, bx, btn_y, x + cw, &test_label, test_style, C_SURFACE_HI) {
                hits.push(HitZone { rect: r, hit: Hit::FormTest });
                bx = r.right() + 1;
            }
            if let Some(r) = pill(
                buf,
                bx,
                btn_y,
                x + cw,
                "Save",
                Style::default().fg(C_DARK).add_modifier(bold()),
                C_ACCENT,
            ) {
                hits.push(HitZone { rect: r, hit: Hit::FormSave });
                bx = r.right() + 1;
            }
            if let Some(r) = pill(
                buf,
                bx,
                btn_y,
                x + cw,
                "Cancel",
                Style::default().fg(C_MUTED),
                C_SURFACE_HI,
            ) {
                hits.push(HitZone { rect: r, hit: Hit::FormCancel });
            }
            put_centered(
                buf,
                Rect::new(x, inner.bottom() - 1, cw, 1),
                inner.bottom() - 1,
                "Tab/↑↓ field · ←→ change options · Enter next/save · Ctrl+T test · Ctrl+S save",
                Style::default().fg(C_FAINT).bg(C_SURFACE),
            );
        }),
        inner,
    );
}

// ---------------------------------------------------------------------------
// Snippet form
// ---------------------------------------------------------------------------

fn draw_snippet_form(
    frame: &mut Frame,
    app: &mut App,
    area: Rect,
    hits: &mut Vec<HitZone>,
    layout: &mut LayoutInfo,
) {
    let (editing, sql_lines) = match app.overlay.as_ref() {
        Some(Overlay::SnippetForm(f)) => (f.editing_id.is_some(), f.sql.lines().take(4).count()),
        _ => return,
    };
    let preview_n = sql_lines.clamp(1, 4) as u16;
    let w = area.width.saturating_sub(4).clamp(44, 60);
    let inner_need = 7 + preview_n;
    let h = (inner_need + 2).min(area.height.saturating_sub(2)).max(9);
    let rect = centered_rect(area, w, h);
    layout.modal = Some(rect);
    let block = modal_block(
        Line::from(vec![Span::styled(
            if editing {
                " ◆ Update snippet "
            } else {
                " ◆ Save snippet "
            },
            Style::default().fg(C_ACCENT).add_modifier(bold()),
        )]),
        Some(Line::from(Span::styled(
            " Esc cancel ",
            Style::default().fg(C_FAINT),
        ))),
        C_BORDER_FOCUS,
        C_SURFACE,
    );
    let inner = block.inner(rect);
    frame.render_widget(
        Painter(move |buf: &mut Buffer, r: Rect| clear_modal(buf, r, C_SURFACE)),
        rect,
    );
    frame.render_widget(block, rect);
    if inner.width < 22 || inner.height < 6 {
        return;
    }
    frame.render_widget(
        Painter(|buf: &mut Buffer, inner: Rect| {
            let Some(Overlay::SnippetForm(f)) = app.overlay.as_mut() else {
                return;
            };
            let x = inner.x + 2;
            let cw = inner.width.saturating_sub(4);
            let mut y = inner.y;
            put_raw(
                buf,
                x,
                y,
                cw,
                "  NAME",
                Style::default()
                    .fg(C_ACCENT)
                    .bg(C_SURFACE)
                    .add_modifier(bold()),
            );
            y += 1;
            let input_rect = Rect::new(x, y, cw, 1);
            draw_input(
                buf,
                input_rect,
                &f.name,
                true,
                "e.g. Weekly active users",
                C_TEXT,
                INPUT_BG,
            );
            y += 1;
            y += 1; // spacer
            put_raw(
                buf,
                x,
                y,
                cw,
                "  SQL TO SAVE",
                Style::default()
                    .fg(C_FAINT)
                    .bg(C_SURFACE)
                    .add_modifier(bold()),
            );
            y += 1;
            let feedback_y = inner.bottom().saturating_sub(3);
            let preview_h = feedback_y.saturating_sub(y);
            if preview_h > 0 {
                fill_spaces(
                    buf,
                    Rect::new(x, y, cw, preview_h),
                    Style::default().bg(C_PANEL),
                );
                for (li, line) in f.sql.lines().take(preview_h as usize).enumerate() {
                    let shown = fit(&line.replace('\t', "  "), cw.saturating_sub(2) as usize);
                    put_raw(
                        buf,
                        x + 1,
                        y + li as u16,
                        cw.saturating_sub(2),
                        &shown,
                        Style::default().fg(C_MUTED).bg(C_PANEL),
                    );
                }
            }
            if let Some(err) = &f.error {
                put(
                    buf,
                    x,
                    feedback_y,
                    cw,
                    &format!("✕ {err}"),
                    Style::default()
                        .fg(C_RED)
                        .bg(C_SURFACE)
                        .add_modifier(bold()),
                );
            } else {
                put(
                    buf,
                    x,
                    feedback_y,
                    cw,
                    "Reusing an existing snippet name updates that snippet in place.",
                    Style::default().fg(C_FAINT).bg(C_SURFACE),
                );
            }
            let btn_y = inner.bottom().saturating_sub(2);
            let mut bx = x;
            let label = if f.editing_id.is_some() {
                "Update"
            } else {
                "Save"
            };
            if let Some(r) = pill(
                buf,
                bx,
                btn_y,
                x + cw,
                label,
                Style::default().fg(C_DARK).add_modifier(bold()),
                C_ACCENT,
            ) {
                hits.push(HitZone {
                    rect: r,
                    hit: Hit::FormSave,
                });
                bx = r.right() + 1;
            }
            if let Some(r) = pill(
                buf,
                bx,
                btn_y,
                x + cw,
                "Cancel",
                Style::default().fg(C_MUTED),
                C_SURFACE_HI,
            ) {
                hits.push(HitZone {
                    rect: r,
                    hit: Hit::FormCancel,
                });
            }
            put_centered(
                buf,
                Rect::new(x, inner.bottom() - 1, cw, 1),
                inner.bottom() - 1,
                "Enter save · Esc cancel · snippets live in the encrypted vault",
                Style::default().fg(C_FAINT).bg(C_SURFACE),
            );
        }),
        inner,
    );
}

// ---------------------------------------------------------------------------
// Backup job form
// ---------------------------------------------------------------------------

fn backup_label(field: BackupField) -> &'static str {
    field.label()
}

fn draw_backup_form(
    frame: &mut Frame,
    app: &mut App,
    area: Rect,
    hits: &mut Vec<HitZone>,
    layout: &mut LayoutInfo,
) {
    let (title, field_count) = match app.overlay.as_ref() {
        Some(Overlay::BackupForm(f)) => (f.title().to_string(), f.visible_fields().len()),
        _ => return,
    };
    let w = area.width.saturating_sub(4).clamp(50, 68);
    let need_inner = field_count as u16 + 3;
    let h = (need_inner + 2).min(area.height.saturating_sub(2)).max(10);
    let rect = centered_rect(area, w, h);
    layout.modal = Some(rect);
    let hint = match app.overlay.as_ref() {
        Some(Overlay::BackupForm(f)) => {
            let kind = f
                .selected_connection()
                .and_then(|(id, _)| app.data.connection(id))
                .map(|c| c.kind);
            match kind {
                Some(DbKind::Postgres) => {
                    "PostgreSQL archives use pg_dump (set PGRS_PG_DUMP if it is not on PATH)."
                }
                _ => "SQLite snapshots use the online backup API; SQL dumps replay in sqlite3.",
            }
        }
        _ => "",
    };
    let block = modal_block(
        Line::from(vec![
            Span::styled(" ▣ ", Style::default().fg(C_ACCENT).add_modifier(bold())),
            Span::styled(title, Style::default().fg(C_TEXT).add_modifier(bold())),
            Span::raw(" "),
        ]),
        Some(Line::from(Span::styled(
            " Esc cancel · Ctrl+S save ",
            Style::default().fg(C_FAINT),
        ))),
        C_BORDER_FOCUS,
        C_SURFACE,
    );
    let inner = block.inner(rect);
    frame.render_widget(
        Painter(move |buf: &mut Buffer, r: Rect| clear_modal(buf, r, C_SURFACE)),
        rect,
    );
    frame.render_widget(block, rect);
    if inner.width < 30 || inner.height < 5 {
        return;
    }
    frame.render_widget(
        Painter(|buf: &mut Buffer, inner: Rect| {
            let Some(Overlay::BackupForm(f)) = app.overlay.as_mut() else {
                return;
            };
            let visible = f.visible_fields();
            let x = inner.x + 2;
            let cw = inner.width.saturating_sub(4);
            let label_w: u16 = 16;
            let cx = x + label_w;
            let ctrl_w = cw.saturating_sub(label_w);
            let feedback_y = inner.bottom().saturating_sub(3);
            for (idx, field) in visible.iter().copied().enumerate() {
                let y = inner.y + idx as u16;
                if y >= feedback_y {
                    break;
                }
                let active = f.active == idx;
                hits.push(HitZone {
                    rect: Rect::new(x, y, cw, 1),
                    hit: Hit::FormField(idx),
                });
                let label = backup_label(field);
                let label_style = if active {
                    Style::default().fg(C_ACCENT).bg(C_SURFACE).add_modifier(bold())
                } else {
                    Style::default().fg(C_FAINT).bg(C_SURFACE)
                };
                put_raw(
                    buf,
                    x,
                    y,
                    label_w.saturating_sub(1),
                    &format!("{} {label}", if active { "▸" } else { " " }),
                    label_style,
                );
                match field {
                    BackupField::Name => {
                        let rect = Rect::new(cx, y, ctrl_w, 1);
                        draw_input(
                            buf,
                            rect,
                            &f.name,
                            active,
                            "e.g. Nightly backup",
                            C_TEXT,
                            INPUT_BG,
                        );
                    }
                    BackupField::Connection => {
                        let mut px = cx;
                        if let Some(r) = pill(
                            buf,
                            px,
                            y,
                            x + cw,
                            "‹",
                            Style::default().fg(C_MUTED),
                            C_SURFACE_HI,
                        ) {
                            hits.push(HitZone { rect: r, hit: Hit::FormConnPrev });
                            px = r.right();
                        }
                        let current = f
                            .selected_connection()
                            .map(|(_, label)| label.clone())
                            .unwrap_or_else(|| "No connections".to_string());
                        let avail = x + cw - px - 4;
                        let label = fit(&current, avail.saturating_sub(2).max(4) as usize);
                        let style = if active {
                            Style::default().fg(C_ACCENT).add_modifier(bold())
                        } else {
                            Style::default().fg(C_TEXT)
                        };
                        if let Some(r) = pill(buf, px, y, x + cw - 4, &label, style, C_SELECT) {
                            px = r.right();
                        }
                        if let Some(r) = pill(
                            buf,
                            px,
                            y,
                            x + cw,
                            "›",
                            Style::default().fg(C_MUTED),
                            C_SURFACE_HI,
                        ) {
                            hits.push(HitZone { rect: r, hit: Hit::FormConnNext });
                        }
                    }
                    BackupField::ScheduleKind => {
                        let mut px = cx;
                        for kind in ScheduleKind::ALL {
                            let selected = f.schedule_kind == kind;
                            let (style, bg) = if selected {
                                (Style::default().fg(C_ACCENT).add_modifier(bold()), C_SELECT)
                            } else {
                                (Style::default().fg(C_MUTED), C_SURFACE_HI)
                            };
                            if let Some(r) = pill(buf, px, y, x + cw, kind.label(), style, bg) {
                                hits.push(HitZone {
                                    rect: r,
                                    hit: Hit::FormScheduleKind(kind),
                                });
                                px = r.right();
                            } else {
                                break;
                            }
                        }
                    }
                    BackupField::Interval | BackupField::Hour | BackupField::Minute => {
                        let (input, width, placeholder, suffix) = match field {
                            BackupField::Interval => (&f.interval, 8u16, "60", "1 – 10080 minutes"),
                            BackupField::Hour => (&f.hour, 4u16, "02", "0 – 23 (local time)"),
                            _ => (&f.minute, 4u16, "00", "0 – 59 (local time)"),
                        };
                        let rect = Rect::new(cx, y, width, 1);
                        draw_input(buf, rect, input, active, placeholder, C_TEXT, INPUT_BG);
                        let sx = cx + width + 1;
                        if x + cw > sx + 4 {
                            put_raw(
                                buf,
                                sx,
                                y,
                                x + cw - sx,
                                suffix,
                                Style::default().fg(C_FAINT).bg(C_SURFACE),
                            );
                        }
                    }
                    BackupField::Destination => {
                        let rect = Rect::new(cx, y, ctrl_w, 1);
                        draw_input(
                            buf,
                            rect,
                            &f.destination,
                            active,
                            "~/pgrs-backups or /absolute/folder",
                            C_TEXT,
                            INPUT_BG,
                        );
                    }
                    BackupField::Format => {
                        let mut px = cx;
                        for (fmt, label) in [
                            (BackupFormat::Snapshot, "Snapshot"),
                            (BackupFormat::SqlDump, "SQL dump"),
                        ] {
                            let selected = f.format == fmt;
                            let (style, bg) = if selected {
                                (Style::default().fg(C_ACCENT).add_modifier(bold()), C_SELECT)
                            } else {
                                (Style::default().fg(C_MUTED), C_SURFACE_HI)
                            };
                            if let Some(r) = pill(buf, px, y, x + cw, label, style, bg) {
                                hits.push(HitZone { rect: r, hit: Hit::FormFormat(fmt) });
                                px = r.right();
                            } else {
                                break;
                            }
                        }
                    }
                    BackupField::Keep => {
                        let rect = Rect::new(cx, y, 6, 1);
                        draw_input(buf, rect, &f.keep, active, "7", C_TEXT, INPUT_BG);
                        let sx = cx + 7;
                        if x + cw > sx + 4 {
                            put_raw(
                                buf,
                                sx,
                                y,
                                x + cw - sx,
                                "0 = keep all archives",
                                Style::default().fg(C_FAINT).bg(C_SURFACE),
                            );
                        }
                    }
                    BackupField::Enabled => {
                        let mut px = cx;
                        for (value, label) in [(true, "Enabled"), (false, "Paused")] {
                            let selected = f.enabled == value;
                            let (style, bg) = if selected {
                                (
                                    Style::default()
                                        .fg(if value { C_GREEN } else { C_AMBER })
                                        .add_modifier(bold()),
                                    if value { super::C_SUCCESS_BG } else { super::C_WARN_BG },
                                )
                            } else {
                                (Style::default().fg(C_MUTED), C_SURFACE_HI)
                            };
                            if let Some(r) = pill(buf, px, y, x + cw, label, style, bg) {
                                hits.push(HitZone { rect: r, hit: Hit::FormEnabled(value) });
                                px = r.right();
                            } else {
                                break;
                            }
                        }
                    }
                }
            }

            // Feedback / guidance line
            if let Some(err) = &f.error {
                put(
                    buf,
                    x,
                    feedback_y,
                    cw,
                    &format!("✕ {err}"),
                    Style::default().fg(C_RED).bg(C_SURFACE).add_modifier(bold()),
                );
            } else if hint.is_empty() {
                put(
                    buf,
                    x,
                    feedback_y,
                    cw,
                    "Backups use the saved profile and run even when it is not the active connection.",
                    Style::default().fg(C_FAINT).bg(C_SURFACE),
                );
            } else {
                put(
                    buf,
                    x,
                    feedback_y,
                    cw,
                    hint,
                    Style::default().fg(C_FAINT).bg(C_SURFACE),
                );
            }
            let btn_y = inner.bottom().saturating_sub(2);
            let mut bx = x;
            if let Some(r) = pill(
                buf,
                bx,
                btn_y,
                x + cw,
                "Save job",
                Style::default().fg(C_DARK).add_modifier(bold()),
                C_ACCENT,
            ) {
                hits.push(HitZone { rect: r, hit: Hit::FormSave });
                bx = r.right() + 1;
            }
            if let Some(r) = pill(
                buf,
                bx,
                btn_y,
                x + cw,
                "Cancel",
                Style::default().fg(C_MUTED),
                C_SURFACE_HI,
            ) {
                hits.push(HitZone { rect: r, hit: Hit::FormCancel });
            }
            put_centered(
                buf,
                Rect::new(x, inner.bottom() - 1, cw, 1),
                inner.bottom() - 1,
                "Tab/↑↓ field · ←→ change options · Enter next/save · Ctrl+S save",
                Style::default().fg(C_FAINT).bg(C_SURFACE),
            );
        }),
        inner,
    );
}
