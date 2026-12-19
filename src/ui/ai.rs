//! AI assistant side drawer. Works both as a third column (wide terminals) and
//! as an overlay sheet on the right (narrow terminals).

use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use super::{
    C_ACCENT, C_AMBER, C_BORDER, C_CYAN, C_DARK, C_EDITOR_LINE, C_ERROR_BG, C_FAINT, C_MUTED,
    C_PANEL, C_PURPLE, C_RED, C_SELECT, C_SURFACE, C_SURFACE_HI, C_TEXT, Painter, bold, draw_input,
    fill_spaces, panel_block, pill, put, put_raw, set_bg, spinner,
};
use crate::ai::AiAction;
use crate::app::{App, Focus, Hit, HitZone, LayoutInfo};
use crate::text::{char_width, display_width, wrap_text};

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
    // Whole drawer is a click target (including its border) that focuses the
    // prompt; in overlay mode this also shields the workspace underneath.
    // More specific controls are registered later and win hit-testing.
    hits.push(HitZone {
        rect: area,
        hit: Hit::AiBlank,
    });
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
                    let have_output = !app.ai.output.is_empty();
                    let width = text_rect.width as usize;
                    let lines: Vec<Line<'static>> = if have_output {
                        ai_output_lines(&app.ai.output, width)
                    } else {
                        let placeholder = if !any_tool {
                            "No local AI CLI found on PATH.\n\nInstall opencode, Claude Code (claude), or Codex CLI (codex), sign in to it in your terminal, then press F2 to refresh.\n\npgrs never sends your database passwords to an AI tool."
                                .to_string()
                        } else if app.ai.running {
                            format!(
                                "{} Thinking with {}…\n\nOnly the engine name, schema summary, current SQL, and your question/error are sent to the local CLI.",
                                spinner(app),
                                tool_name
                            )
                        } else {
                            "Ask a question about your database, or run Explain / Optimize / Fix on the current SQL.\n\n• The prompt includes the schema, current SQL, and the last error.\n• Passwords and row data are never included.\n• Use Insert SQL to drop an AI code block into the editor.".to_string()
                        };
                        wrap_text(&placeholder, width)
                            .into_iter()
                            .map(|line| {
                                Line::from(Span::styled(
                                    line,
                                    Style::default().fg(C_MUTED).bg(C_PANEL),
                                ))
                            })
                            .collect()
                    };
                    let total = lines.len().max(1);
                    let max_scroll = total.saturating_sub(text_rect.height as usize);
                    app.ai.max_scroll = max_scroll;
                    app.ai.output_width = text_rect.width;
                    if app.ai.auto_scroll {
                        app.ai.scroll = max_scroll;
                    } else {
                        app.ai.scroll = app.ai.scroll.min(max_scroll);
                    }
                    let scroll = app.ai.scroll.min(u16::MAX as usize) as u16;
                    let para = Paragraph::new(lines)
                        .style(Style::default().fg(C_TEXT).bg(C_PANEL))
                        .scroll((scroll, 0));
                    buf.set_style(text_rect, Style::default().bg(C_PANEL));
                    render_paragraph(buf, para, text_rect);
                    // scrollbar thumb
                    if max_scroll > 0 && output_h >= 3 {
                        let track_h = output_h.saturating_sub(1);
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

// ---------------------------------------------------------------------------
// Lightweight Markdown-ish rendering for AI replies
// ---------------------------------------------------------------------------

type StyledChar = (char, Style);

/// Parse inline `**bold**` and `` `code` `` markers into styled characters.
/// Unterminated markers simply style the remainder of the line.
fn inline_chars(text: &str, base: Style) -> Vec<StyledChar> {
    let chars: Vec<char> = text.chars().collect();
    let mut out = Vec::with_capacity(chars.len());
    let mut i = 0usize;
    let mut is_bold = false;
    let mut is_code = false;
    while i < chars.len() {
        if !is_code && chars[i] == '*' && i + 1 < chars.len() && chars[i + 1] == '*' {
            is_bold = !is_bold;
            i += 2;
            continue;
        }
        if !is_bold && chars[i] == '`' {
            is_code = !is_code;
            i += 1;
            continue;
        }
        let mut st = base;
        if is_bold {
            st = st.fg(C_TEXT).add_modifier(bold());
        }
        if is_code {
            st = st.fg(C_CYAN).bg(C_SURFACE_HI);
        }
        out.push((chars[i], st));
        i += 1;
    }
    out
}

fn spans_from_chars(chars: &[StyledChar]) -> Vec<Span<'static>> {
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut run = String::new();
    let mut run_style: Option<Style> = None;
    for (ch, style) in chars {
        if run_style != Some(*style) {
            if let Some(prev) = run_style.take()
                && !run.is_empty()
            {
                spans.push(Span::styled(std::mem::take(&mut run), prev));
            }
            run_style = Some(*style);
        }
        run.push(*ch);
    }
    if let Some(prev) = run_style
        && !run.is_empty()
    {
        spans.push(Span::styled(run, prev));
    }
    spans
}

/// Word-wrap styled characters without dropping their per-character styles.
/// Hard-breaks words that are wider than a whole line.
fn wrap_styled(chars: &[StyledChar], width: usize, space_style: Style) -> Vec<Vec<StyledChar>> {
    let width = width.max(4);
    let mut lines: Vec<Vec<StyledChar>> = Vec::new();
    let mut line: Vec<StyledChar> = Vec::new();
    let mut line_w = 0usize;
    let mut i = 0usize;
    while i < chars.len() {
        while i < chars.len() && chars[i].0.is_whitespace() {
            i += 1;
        }
        if i >= chars.len() {
            break;
        }
        let start = i;
        while i < chars.len() && !chars[i].0.is_whitespace() {
            i += 1;
        }
        let word = &chars[start..i];
        let word_w: usize = word.iter().map(|(c, _)| char_width(*c).max(1)).sum();
        if line_w > 0 {
            if line_w + 1 + word_w <= width {
                line.push((' ', space_style));
                line_w += 1;
            } else {
                lines.push(std::mem::take(&mut line));
                line_w = 0;
            }
        }
        if line_w + word_w <= width {
            line.extend_from_slice(word);
            line_w += word_w;
        } else {
            for (ch, st) in word {
                let cw = char_width(*ch).max(1);
                if line_w > 0 && line_w + cw > width {
                    lines.push(std::mem::take(&mut line));
                    line_w = 0;
                }
                line.push((*ch, *st));
                line_w += cw;
            }
        }
    }
    if !line.is_empty() {
        lines.push(line);
    }
    lines
}

/// Wrap a code line by cell width while preserving all leading spaces.
fn wrap_code_line(line: &str, width: usize) -> Vec<String> {
    let width = width.max(4);
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut w = 0usize;
    for ch in line.chars() {
        let cw = char_width(ch).max(1);
        if w + cw > width && !cur.is_empty() {
            out.push(std::mem::take(&mut cur));
            w = 0;
        }
        cur.push(ch);
        w += cw;
    }
    out.push(cur);
    out
}

fn push_prefixed(
    out: &mut Vec<Line<'static>>,
    chars: &[StyledChar],
    width: usize,
    first: (String, Style),
    hang: (String, Style),
    space_style: Style,
) {
    let prefix_w = display_width(&first.0).max(display_width(&hang.0));
    let inner_w = width.saturating_sub(prefix_w).max(4);
    let wrapped = wrap_styled(chars, inner_w, space_style);
    if wrapped.is_empty() {
        out.push(Line::from(Span::styled(first.0, first.1)));
        return;
    }
    for (i, chunk) in wrapped.into_iter().enumerate() {
        let (prefix, style) = if i == 0 {
            (&first.0, first.1)
        } else {
            (&hang.0, hang.1)
        };
        let mut spans = Vec::with_capacity(chunk.len() + 1);
        if !prefix.is_empty() {
            spans.push(Span::styled(prefix.clone(), style));
        }
        spans.extend(spans_from_chars(&chunk));
        out.push(Line::from(spans));
    }
}

/// Split an ordered/unordered list marker from the start of `trimmed`.
fn list_marker(trimmed: &str) -> Option<(String, &str)> {
    for marker in ["- ", "* ", "+ ", "• "] {
        if let Some(rest) = trimmed.strip_prefix(marker) {
            return Some(("• ".to_string(), rest));
        }
    }
    let digits = trimmed.chars().take_while(|c| c.is_ascii_digit()).count();
    if digits > 0 && digits <= 3 {
        let rest = &trimmed[digits..];
        if let Some(after) = rest.strip_prefix(". ").or_else(|| rest.strip_prefix(") ")) {
            return Some((format!("{}. ", &trimmed[..digits]), after));
        }
    }
    None
}

/// Render an AI reply into styled terminal lines: headings, bullets, quotes,
/// inline code/bold and fenced code blocks (with a panel background).
fn ai_output_lines(text: &str, width: usize) -> Vec<Line<'static>> {
    let width = width.max(8);
    let base = Style::default().fg(C_TEXT).bg(C_PANEL);
    let space = Style::default().bg(C_PANEL);
    let mut out: Vec<Line<'static>> = Vec::new();
    let mut in_code = false;
    for raw in text.split('\n') {
        let raw = raw.trim_end_matches('\r');
        let trimmed = raw.trim_start();
        if trimmed.starts_with("```") {
            in_code = !in_code;
            continue;
        }
        if in_code {
            let inner_w = width.saturating_sub(2).max(4);
            for part in wrap_code_line(raw, inner_w) {
                let pad = inner_w.saturating_sub(display_width(&part));
                let body = format!("▏ {part}{}", " ".repeat(pad));
                out.push(Line::from(Span::styled(
                    body,
                    Style::default()
                        .fg(Color::Rgb(219, 234, 254))
                        .bg(C_EDITOR_LINE),
                )));
            }
            continue;
        }
        if trimmed.is_empty() {
            out.push(Line::from(""));
            continue;
        }
        // Headings: "# Title" → accent bar + bold accent text.
        let hashes = trimmed.chars().take_while(|c| *c == '#').count();
        if hashes > 0 && hashes <= 6 {
            let rest = &trimmed[hashes..];
            if rest.is_empty() || rest.starts_with(' ') {
                let rest = rest.trim_start();
                let head_style = Style::default()
                    .fg(C_ACCENT)
                    .bg(C_PANEL)
                    .add_modifier(bold());
                let chars = inline_chars(rest, head_style);
                let bar = Style::default()
                    .fg(C_ACCENT)
                    .bg(C_PANEL)
                    .add_modifier(bold());
                push_prefixed(
                    &mut out,
                    &chars,
                    width,
                    ("▎ ".to_string(), bar),
                    ("  ".to_string(), space),
                    space,
                );
                continue;
            }
        }
        // Block quotes: "> text" → vertical bar + muted italic text.
        if let Some(rest) = trimmed.strip_prefix("> ") {
            let quote_style = Style::default()
                .fg(C_MUTED)
                .bg(C_PANEL)
                .add_modifier(Modifier::ITALIC);
            let chars = inline_chars(rest, quote_style);
            let bar = Style::default().fg(C_ACCENT).bg(C_PANEL);
            push_prefixed(
                &mut out,
                &chars,
                width,
                ("▏ ".to_string(), bar),
                ("▏ ".to_string(), bar),
                space,
            );
            continue;
        }
        // Bullets and numbered lists keep their indentation.
        if let Some((marker, rest)) = list_marker(trimmed) {
            let indent_w = display_width(&raw[..raw.len() - trimmed.len()]).min(8);
            let indent = " ".repeat(indent_w);
            let first = format!("{indent}{marker}");
            let hang = " ".repeat(display_width(&first));
            let mark_style = Style::default()
                .fg(C_ACCENT)
                .bg(C_PANEL)
                .add_modifier(bold());
            let chars = inline_chars(rest, base);
            push_prefixed(
                &mut out,
                &chars,
                width,
                (first, mark_style),
                (hang, space),
                space,
            );
            continue;
        }
        let chars = inline_chars(raw.trim_end(), base);
        push_prefixed(
            &mut out,
            &chars,
            width,
            (String::new(), base),
            (String::new(), base),
            space,
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line_text(line: &Line<'_>) -> String {
        line.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    #[test]
    fn ai_output_lines_render_headings_lists_and_code_blocks() {
        let lines = ai_output_lines(
            "## Title\n\n- one **two**\n- `code`\n\n```sql\nSELECT 1;\n```",
            30,
        );
        let texts: Vec<String> = lines.iter().map(line_text).collect();
        assert!(texts.iter().any(|t| t == "▎ Title"), "{texts:?}");
        assert!(texts.iter().any(|t| t == "• one two"), "{texts:?}");
        assert!(texts.iter().any(|t| t == "• code"), "{texts:?}");
        assert!(
            texts
                .iter()
                .all(|t| !t.contains("```") && !t.contains("**") && !t.contains('`')),
            "{texts:?}"
        );
        let code = lines
            .iter()
            .find(|l| line_text(l).contains("SELECT 1;"))
            .unwrap();
        assert_eq!(code.spans[0].style.bg, Some(C_EDITOR_LINE));
        assert!(line_text(code).starts_with("▏ SELECT 1;"));

        // Word wrapping keeps every line inside the requested width.
        let wrapped = ai_output_lines("alpha beta gamma delta epsilon", 12);
        assert!(wrapped.len() >= 2, "{wrapped:?}");
        for line in &wrapped {
            let txt = line_text(line);
            assert!(display_width(&txt) <= 12, "{txt}");
        }
    }

    #[test]
    fn ai_output_lines_wrap_quotes_and_long_code_lines() {
        let lines = ai_output_lines("> quoted text\n\n```\n0123456789abcdef\n```", 10);
        let texts: Vec<String> = lines.iter().map(line_text).collect();
        assert!(texts.iter().any(|t| t == "▏ quoted"), "{texts:?}");
        assert!(texts.iter().any(|t| t == "▏ text"), "{texts:?}");
        assert!(
            texts.iter().any(|t| t.starts_with("▏ 01234567")),
            "{texts:?}"
        );
        assert!(
            texts.iter().any(|t| t.starts_with("▏ 89abcdef")),
            "{texts:?}"
        );
        for line in &lines {
            assert!(display_width(&line_text(line)) <= 10, "{}", line_text(line));
        }
    }
}
