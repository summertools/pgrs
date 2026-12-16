//! AI assistant side drawer. Works both as a third column (wide terminals) and
//! as an overlay sheet on the right (narrow terminals).

use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use super::{
    C_ACCENT, C_AMBER, C_BORDER, C_DARK, C_ERROR_BG, C_FAINT, C_MUTED, C_PANEL, C_PURPLE, C_RED,
    C_SELECT, C_SURFACE, C_SURFACE_HI, C_TEXT, Painter, bold, draw_input, fill_spaces, panel_block,
    pill, put, put_raw, set_bg, spinner,
};
use crate::ai::AiAction;
use crate::app::{App, Focus, Hit, HitZone, LayoutInfo};
use crate::text::wrap_text;

const INPUT_BG: Color = Color::Rgb(7, 11, 18);

pub fn draw_ai(
    frame: &mut Frame,
    app: &mut App,
    area: Rect,
    hits: &mut Vec<HitZone>,
    layout: &mut LayoutInfo,
    is_overlay: bool,
) {
    if area.width < 24 || area.height < 6 {
        return;
    }
    layout.ai = Some(area);
    let focused = app.focus == Focus::AiPrompt;
    let active_kind = app.ai.selected_kind();
    let tool_name = active_kind.map(|k| k.name()).unwrap_or("no tool");
    let output_len = app.ai.output.chars().count();
    let has_sql = app.ai.extracted_sql.is_some();
    let running = app.ai.running;

    let left = Line::from(vec![
        Span::styled(
            " ✦ AI Assistant ",
            Style::default().fg(C_PURPLE).add_modifier(bold()),
        ),
        Span::styled(format!("· {tool_name} "), Style::default().fg(C_FAINT)),
    ]);
    let right = Line::from(Span::styled(
        if is_overlay { " F2 close " } else { " F2 " },
        Style::default().fg(C_FAINT),
    ));
    let block = panel_block(left, Some(right), focused, C_SURFACE);
    let inner = block.inner(area);
    frame.render_widget(
        Painter(|buf: &mut Buffer, rect: Rect| {
            // Opaque background; in overlay mode this hides the workspace below.
            fill_spaces(buf, rect, Style::default().bg(C_SURFACE).fg(C_TEXT));
        }),
        area,
    );
    frame.render_widget(block, area);
    if inner.width < 16 || inner.height < 4 {
        return;
    }

    frame.render_widget(
        Painter(|buf: &mut Buffer, inner: Rect| {
            let prompt_focused = app.focus == Focus::AiPrompt;
            let mut y = inner.y;
            // Whole drawer is a click target that focuses the prompt; more
            // specific controls are registered later and win hit-testing.
            hits.push(HitZone {
                rect: inner,
                hit: Hit::AiBlank,
            });

            // --- Tool picker -------------------------------------------
            let tools = app.ai.tools.clone();
            let selected = app.ai.selected;
            let mut x = inner.x;
            let end = inner.right();
            for (i, tool) in tools.iter().enumerate() {
                if x >= end {
                    break;
                }
                let label = format!(
                    "{} {}",
                    if tool.available() { "●" } else { "○" },
                    tool.kind.name()
                );
                let (style, bg) = if i == selected {
                    (Style::default().fg(C_PURPLE).add_modifier(bold()), C_SELECT)
                } else if tool.available() {
                    (Style::default().fg(C_TEXT), C_SURFACE_HI)
                } else {
                    (Style::default().fg(C_FAINT), C_PANEL)
                };
                if let Some(r) = pill(buf, x, y, end, &label, style, bg) {
                    hits.push(HitZone {
                        rect: r,
                        hit: Hit::AiTool(tool.kind),
                    });
                    x = r.right();
                } else {
                    break;
                }
            }
            y += 1;

            // --- Quick actions -----------------------------------------
            let mut x = inner.x;
            let actions = [
                (AiAction::Ask, "Ask"),
                (AiAction::Explain, "Explain"),
                (AiAction::Optimize, "Optimize"),
                (AiAction::Fix, "Fix"),
            ];
            for (action, label) in actions {
                if x >= end {
                    break;
                }
                let is_last_selected = app.ai.last_action == Some(action);
                let (style, bg) = if action == AiAction::Ask {
                    (Style::default().fg(C_ACCENT).add_modifier(bold()), C_SELECT)
                } else if is_last_selected {
                    (Style::default().fg(C_PURPLE).add_modifier(bold()), C_SELECT)
                } else {
                    (Style::default().fg(C_TEXT), C_SURFACE_HI)
                };
                if let Some(r) = pill(buf, x, y, end, label, style, bg) {
                    hits.push(HitZone {
                        rect: r,
                        hit: Hit::AiQuick(action),
                    });
                    x = r.right();
                } else {
                    break;
                }
            }
            y += 1;
            // thin divider
            if y < inner.bottom() {
                put_raw(
                    buf,
                    inner.x,
                    y,
                    inner.width,
                    &"─".repeat(inner.width as usize),
                    Style::default().fg(C_BORDER).bg(C_SURFACE),
                );
                y += 1;
            }

            // --- Vertical budget ---------------------------------------
            let fixed_bottom: u16 = 2; // prompt + buttons
            let gap_bottom: u16 = if inner.bottom().saturating_sub(y) >= 5 { 1 } else { 0 };
            let avail = inner.bottom().saturating_sub(y);
            let output_h = avail.saturating_sub(fixed_bottom + gap_bottom);
            let output_rect = Rect::new(inner.x, y, inner.width, output_h);
            if output_h > 0 {
                set_bg(buf, output_rect, C_PANEL);
                // Header strip inside the output box: context note / status.
                let head_y = output_rect.y;
                let spin = spinner(app).to_string();
                let note = if app.ai.running {
                    format!(
                        "{spin} {}{}",
                        app.ai.context_note,
                        if output_len == 0 { " · thinking…" } else { " · streaming…" }
                    )
                } else if !app.ai.context_note.is_empty() {
                    app.ai.context_note.clone()
                } else {
                    "Response · local CLI".to_string()
                };
                put(
                    buf,
                    output_rect.x + 1,
                    head_y,
                    output_rect.width.saturating_sub(2),
                    &note,
                    Style::default()
                        .fg(if app.ai.running { C_AMBER } else { C_FAINT })
                        .bg(C_PANEL),
                );
                let text_rect = if output_h >= 2 {
                    Rect::new(
                        output_rect.x + 1,
                        output_rect.y + 1,
                        output_rect.width.saturating_sub(2),
                        output_h - 1,
                    )
                } else {
                    Rect::new(output_rect.x + 1, output_rect.y, output_rect.width.saturating_sub(2), 1)
                };
                // Scrollbar track on the right edge.
                if output_h >= 3 {
                    let sx = output_rect.right().saturating_sub(1);
                    for sy in output_rect.y + 1..output_rect.bottom() {
                        put_raw(
                            buf,
                            sx,
                            sy,
                            1,
                            "│",
                            Style::default().fg(C_BORDER).bg(C_PANEL),
                        );
                    }
                }
                if text_rect.width > 0 && text_rect.height > 0 {
                    let any_tool = app.ai.tools.iter().any(|t| t.available());
                    let placeholder = if !any_tool {
                        "No local AI CLI found on PATH.\n\nInstall opencode, Claude Code (claude), or Codex CLI (codex), sign in to it in your terminal, then press F2 to refresh.\n\npgrs never sends your database passwords to an AI tool."
                            .to_string()
                    } else if app.ai.running && app.ai.output.is_empty() {
                        format!(
                            "{} Thinking with {}…\n\nOnly the engine name, schema summary, current SQL, and your question/error are sent to the local CLI.",
                            spinner(app),
                            tool_name
                        )
                    } else if app.ai.output.is_empty() {
                        "Ask a question about your database, or run Explain / Optimize / Fix on the current SQL.\n\n• The prompt includes the schema, current SQL, and the last error.\n• Passwords and row data are never included.\n• Use Insert SQL to drop an AI code block into the editor.".to_string()
                    } else {
                        app.ai.output.clone()
                    };
                    let shown = if app.ai.output.is_empty() {
                        placeholder.as_str()
                    } else {
                        app.ai.output.as_str()
                    };
                    let total = wrap_text(shown, text_rect.width as usize).len();
                    let total = total.max(1);
                    let max_scroll = total.saturating_sub(text_rect.height as usize);
                    app.ai.max_scroll = max_scroll;
                    app.ai.output_width = text_rect.width;
                    if app.ai.auto_scroll {
                        app.ai.scroll = max_scroll;
                    } else {
                        app.ai.scroll = app.ai.scroll.min(max_scroll);
                    }
                    let scroll = app.ai.scroll.min(u16::MAX as usize) as u16;
                    let text_fg = if app.ai.output.is_empty() && !app.ai.running {
                        C_MUTED
                    } else {
                        C_TEXT
                    };
                    let wrapped: Vec<Line<'static>> = wrap_text(shown, text_rect.width as usize)
                        .into_iter()
                        .map(Line::from)
                        .collect();
                    let para = Paragraph::new(wrapped)
                        .style(Style::default().fg(text_fg).bg(C_PANEL))
                        .scroll((scroll, 0));
                    buf.set_style(text_rect, Style::default().bg(C_PANEL));
                    render_paragraph(buf, para, text_rect);
                    // scrollbar thumb
                    if max_scroll > 0 && output_h >= 3 {
                        let track_h = output_h - 2;
                        let thumb_pos = (app.ai.scroll.min(max_scroll) * (track_h as usize)
                            / max_scroll) as u16;
                        let sx = output_rect.right().saturating_sub(1);
                        let sy = output_rect.y + 1 + thumb_pos.min(track_h.saturating_sub(1));
                        put_raw(
                            buf,
                            sx,
                            sy,
                            1,
                            "█",
                            Style::default()
                                .fg(if focused { C_ACCENT } else { C_FAINT })
                                .bg(C_PANEL),
                        );
                    }
                }
                layout.ai_output = Some(output_rect);
            }

            // --- Prompt -------------------------------------------------
            let prompt_y = y + output_h + gap_bottom;
            if prompt_y < inner.bottom() {
                put_raw(
                    buf,
                    inner.x,
                    prompt_y,
                    1,
                    "▌",
                    Style::default()
                        .fg(if prompt_focused { C_ACCENT } else { C_BORDER })
                        .bg(C_SURFACE),
                );
                let input_rect = Rect::new(inner.x + 1, prompt_y, inner.width.saturating_sub(1), 1);
                draw_input(
                    buf,
                    input_rect,
                    &app.ai.prompt,
                    prompt_focused,
                    "Ask AI to write or fix SQL…",
                    C_TEXT,
                    INPUT_BG,
                );
                hits.push(HitZone {
                    rect: Rect::new(inner.x, prompt_y, inner.width, 1),
                    hit: Hit::AiPromptField,
                });
            }

            // --- Buttons ------------------------------------------------
            let btn_y = inner.bottom().saturating_sub(1);
            if btn_y > prompt_y || output_h == 0 {
                let mut bx = inner.x;
                let use_enabled = has_sql && !running;
                let (use_style, use_bg) = if use_enabled {
                    (Style::default().fg(C_DARK).add_modifier(bold()), C_ACCENT)
                } else {
                    (Style::default().fg(C_FAINT), C_SURFACE_HI)
                };
                if let Some(r) = pill(buf, bx, btn_y, end, "Insert SQL F3", use_style, use_bg) {
                    if use_enabled {
                        hits.push(HitZone {
                            rect: r,
                            hit: Hit::AiUseSql,
                        });
                    }
                    bx = r.right();
                }
                if running {
                    if let Some(r) = pill(
                        buf,
                        bx,
                        btn_y,
                        end,
                        "■ Stop",
                        Style::default().fg(C_RED).add_modifier(bold()),
                        C_ERROR_BG,
                    ) {
                        hits.push(HitZone {
                            rect: r,
                            hit: Hit::AiCancel,
                        });
                        bx = r.right();
                    }
                } else if output_len > 0
                    && let Some(r) = pill(
                        buf,
                        bx,
                        btn_y,
                        end,
                        "Clear",
                        Style::default().fg(C_MUTED),
                        C_SURFACE_HI,
                    ) {
                        hits.push(HitZone {
                            rect: r,
                            hit: Hit::AiClear,
                        });
                        bx = r.right();
                    }
                // Send button / hint on the right.
                let send_style = if prompt_focused {
                    (Style::default().fg(C_DARK).add_modifier(bold()), C_ACCENT)
                } else {
                    (Style::default().fg(C_MUTED), C_SURFACE_HI)
                };
                let send_label = if app.ai.running { "Send" } else { "Send ↵" };
                let sw = crate::text::display_width(send_label) as u16 + 2;
                if end.saturating_sub(bx) > sw {
                    let sx = end - sw;
                    if let Some(r) = pill(buf, sx, btn_y, end, send_label, send_style.0, send_style.1) {
                        hits.push(HitZone {
                            rect: r,
                            hit: Hit::AiSend,
                        });
                    }
                    put_raw(buf, sx.saturating_sub(1), btn_y, 1, " ", Style::default().bg(C_SURFACE));
                }
            }
        }),
        inner,
    );
}

fn render_paragraph(buf: &mut Buffer, para: Paragraph<'_>, rect: Rect) {
    use ratatui::widgets::Widget;
    Widget::render(para, rect, buf);
}
