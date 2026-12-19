//! Backups workspace: job list, toolbar and selected-job details/logs.

use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Wrap};

use super::{
    C_ACCENT, C_AMBER, C_BG, C_DARK, C_FAINT, C_GREEN, C_MUTED, C_PANEL, C_RED, C_SELECT_BRIGHT,
    C_SURFACE_HI, C_TEXT, Painter, bold, empty_state, fill_spaces, panel_block, pill, put_raw,
    spinner,
};
use crate::app::{App, Focus, Hit, HitZone};
use crate::backup::{format_local_ts, relative_time};
use crate::text::{fit, format_duration_ms, wrap_text};
use crate::vault::RunStatus;

pub fn draw_backups(
    frame: &mut Frame,
    app: &mut App,
    area: Rect,
    hits: &mut Vec<HitZone>,
    layout: &mut crate::app::LayoutInfo,
) {
    if area.width < 10 || area.height < 4 {
        return;
    }
    layout.jobs_panel = Some(area);
    if app.data.backup_jobs.is_empty() {
        draw_empty(frame, app, area, hits);
        return;
    }
    let [toolbar_area, rest] =
        Layout::vertical([Constraint::Length(1), Constraint::Min(4)]).areas(area);
    draw_toolbar(frame, app, toolbar_area, hits);

    let total = rest.height;
    let gap: u16 = if total >= 14 { 1 } else { 0 };
    let desired_jobs = (app.data.backup_jobs.len() as u16 + 2).clamp(3, 9);
    let jobs_h = if total <= 8 {
        (total / 2).max(3)
    } else {
        desired_jobs.min(total.saturating_sub(5).max(3))
    };
    let details_h = total.saturating_sub(jobs_h + gap);
    let [jobs_area, gap_area, details_area] = Layout::vertical([
        Constraint::Length(jobs_h),
        Constraint::Length(gap),
        Constraint::Min(0),
    ])
    .areas(rest);
    let _ = gap_area;
    draw_jobs(frame, app, jobs_area, hits, layout);
    if details_h > 0 {
        draw_details(frame, app, details_area);
    }
}

fn draw_empty(frame: &mut Frame, app: &App, area: Rect, hits: &mut Vec<HitZone>) {
    let block = panel_block(
        Line::from(vec![
            Span::styled(
                " Backup Jobs ",
                Style::default().fg(C_TEXT).add_modifier(bold()),
            ),
            Span::styled("· none yet ", Style::default().fg(C_FAINT)),
        ]),
        Some(Line::from(Span::styled(
            " backups while pgrs is open ",
            Style::default().fg(C_FAINT),
        ))),
        true,
        C_PANEL,
    );
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width < 10 || inner.height < 4 {
        return;
    }
    let spin = spinner(app).to_string();
    let _ = spin;
    frame.render_widget(
        Painter(|buf: &mut Buffer, rect: Rect| {
            empty_state(
                buf,
                rect,
                "▣",
                C_ACCENT,
                "No backup jobs yet",
                &[
                    "Back up SQLite or PostgreSQL connections to a folder on a schedule."
                        .to_string(),
                    "SQLite uses the online backup API and is verified with integrity_check."
                        .to_string(),
                    "PostgreSQL uses pg_dump (custom archive or plain SQL); set PGRS_PG_DUMP if needed."
                        .to_string(),
                    "Jobs run while pgrs is open and catch up once after a missed schedule."
                        .to_string(),
                ],
                "",
            );
            // Call-to-action button centred near the bottom of the panel.
            if rect.height >= 6 && rect.width >= 24 {
                let label = "＋ New backup job";
                let w = crate::text::display_width(label) as u16 + 2;
                let x = rect.x + rect.width.saturating_sub(w) / 2;
                let y = rect.bottom().saturating_sub(2);
                if let Some(r) = pill(
                    buf,
                    x,
                    y,
                    rect.right(),
                    label,
                    Style::default().fg(C_DARK).add_modifier(bold()),
                    C_ACCENT,
                ) {
                    hits.push(HitZone {
                        rect: r,
                        hit: Hit::JobNew,
                    });
                }
            }
        }),
        inner,
    );
}

fn draw_toolbar(frame: &mut Frame, app: &App, area: Rect, hits: &mut Vec<HitZone>) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let selected = app.selected_job();
    let sel_id = selected.map(|j| j.id.clone());
    let sel_running = sel_id
        .as_deref()
        .is_some_and(|id| app.running_jobs.contains(id));
    let sel_enabled = selected.map(|j| j.enabled).unwrap_or(true);
    let has_sel = selected.is_some();
    frame.render_widget(
        Painter(|buf: &mut Buffer, area: Rect| {
            fill_spaces(buf, area, Style::default().bg(C_BG).fg(C_TEXT));
            let y = area.y;
            let end = area.right().saturating_sub(1);
            let mut x = area.x;
            // New
            if let Some(r) = pill(
                buf,
                x,
                y,
                end,
                "＋ New",
                Style::default().fg(C_DARK).add_modifier(bold()),
                C_ACCENT,
            ) {
                hits.push(HitZone {
                    rect: r,
                    hit: Hit::JobNew,
                });
                x = r.right() + 1;
            }
            let normal = Style::default().fg(C_TEXT);
            let dim = Style::default().fg(C_FAINT);
            let run_enabled = has_sel && !sel_running;
            if let Some(r) = pill(
                buf,
                x,
                y,
                end,
                "▶ Run",
                if run_enabled { normal } else { dim },
                C_SURFACE_HI,
            ) {
                if run_enabled {
                    hits.push(HitZone {
                        rect: r,
                        hit: Hit::JobRun,
                    });
                }
                x = r.right() + 1;
            }
            let edit_enabled = has_sel && !sel_running;
            if let Some(r) = pill(
                buf,
                x,
                y,
                end,
                "✎ Edit",
                if edit_enabled { normal } else { dim },
                C_SURFACE_HI,
            ) {
                if edit_enabled {
                    hits.push(HitZone {
                        rect: r,
                        hit: Hit::JobEdit,
                    });
                }
                x = r.right() + 1;
            }
            let toggle_label = if sel_enabled {
                "⏸ Pause"
            } else {
                "▶ Resume"
            };
            let toggle_enabled = has_sel && !sel_running;
            if let Some(r) = pill(
                buf,
                x,
                y,
                end,
                toggle_label,
                if toggle_enabled { normal } else { dim },
                C_SURFACE_HI,
            ) {
                if toggle_enabled {
                    hits.push(HitZone {
                        rect: r,
                        hit: Hit::JobToggle,
                    });
                }
                x = r.right() + 1;
            }
            let delete_enabled = has_sel && !sel_running;
            if let Some(r) = pill(
                buf,
                x,
                y,
                end,
                "✕ Delete",
                if delete_enabled {
                    Style::default().fg(C_RED)
                } else {
                    dim
                },
                C_SURFACE_HI,
            ) && delete_enabled
            {
                hits.push(HitZone {
                    rect: r,
                    hit: Hit::JobDelete,
                });
            }
        }),
        area,
    );
}

fn draw_jobs(
    frame: &mut Frame,
    app: &mut App,
    area: Rect,
    hits: &mut Vec<HitZone>,
    layout: &mut crate::app::LayoutInfo,
) {
    if area.width < 10 || area.height < 3 {
        return;
    }
    let focused = app.focus == Focus::Backups;
    let running_count = app.running_jobs.len();
    let mut titles: Vec<Span<'static>> = vec![
        Span::styled(
            " Backup Jobs ",
            Style::default().fg(C_TEXT).add_modifier(bold()),
        ),
        Span::styled(
            format!("· {} ", app.data.backup_jobs.len()),
            Style::default().fg(C_FAINT),
        ),
    ];
    if running_count > 0 {
        titles.push(Span::styled(
            format!("{} running ", spinner(app)),
            Style::default().fg(C_AMBER).add_modifier(bold()),
        ));
    }
    let block = panel_block(
        Line::from(titles),
        Some(Line::from(Span::styled(
            " scheduled while pgrs is open ",
            Style::default().fg(C_FAINT),
        ))),
        focused,
        C_PANEL,
    );
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width < 8 || inner.height == 0 {
        return;
    }
    layout.jobs_list = Some(inner);
    let spin = spinner(app).to_string();
    frame.render_widget(
        Painter(|buf: &mut Buffer, rect: Rect| {
            let len = app.data.backup_jobs.len();
            let visible = rect.height as usize;
            let sel = app.jobs_sel.min(len.saturating_sub(1));
            if sel < app.jobs_scroll {
                app.jobs_scroll = sel;
            }
            if sel >= app.jobs_scroll + visible {
                app.jobs_scroll = sel + 1 - visible;
            }
            app.jobs_scroll = app.jobs_scroll.min(len.saturating_sub(visible));
            let scroll = app.jobs_scroll;
            for r in 0..visible {
                let idx = scroll + r;
                if idx >= len {
                    break;
                }
                let job = &app.data.backup_jobs[idx];
                let y = rect.y + r as u16;
                let selected = idx == sel;
                let bg = if selected && focused {
                    C_SELECT_BRIGHT
                } else if selected {
                    super::C_ELEVATED
                } else {
                    C_PANEL
                };
                let row = Rect::new(rect.x, y, rect.width, 1);
                fill_spaces(buf, row, Style::default().bg(bg));

                let running = app.running_jobs.contains(&job.id);
                let (dot, dot_color) = if running {
                    (spin.chars().next().unwrap_or('●').to_string(), C_AMBER)
                } else if !job.enabled {
                    ("◌".to_string(), C_FAINT)
                } else if job.last_status == Some(RunStatus::Failed) {
                    ("●".to_string(), C_RED)
                } else {
                    ("●".to_string(), C_GREEN)
                };
                put_raw(
                    buf,
                    rect.x,
                    y,
                    1,
                    &dot,
                    Style::default().fg(dot_color).bg(bg),
                );

                // Right-hand status text first so the name can be fitted.
                let now = app.now;
                let (right_text, right_color) = if running {
                    ("Running…".to_string(), C_AMBER)
                } else if !job.enabled {
                    ("Paused".to_string(), C_FAINT)
                } else if job.schedule == crate::vault::Schedule::Manual {
                    ("Manual".to_string(), C_MUTED)
                } else if let Some(next) = job.next_run_at {
                    if next <= now {
                        (format!("{} · due now", job.schedule.describe()), C_AMBER)
                    } else {
                        (
                            format!(
                                "{} · {}",
                                job.schedule.describe(),
                                relative_time(now, Some(next))
                            ),
                            C_MUTED,
                        )
                    }
                } else {
                    (job.schedule.describe(), C_MUTED)
                };
                let right = crate::text::fit(&right_text, 24);
                let rw = crate::text::display_width(&right) as u16;
                let name_x = rect.x + 2;
                let name_w = rect.width.saturating_sub(2 + rw + 2);
                let name_style = if selected {
                    Style::default().fg(C_TEXT).bg(bg).add_modifier(bold())
                } else {
                    Style::default().fg(C_TEXT).bg(bg)
                };
                crate::ui::put(buf, name_x, y, name_w, &job.name, name_style);
                put_raw(
                    buf,
                    rect.right().saturating_sub(rw + 1),
                    y,
                    rw,
                    &right,
                    Style::default().fg(right_color).bg(bg),
                );
                hits.push(HitZone {
                    rect: row,
                    hit: Hit::JobRow(idx),
                });
            }
        }),
        inner,
    );
    let _ = hits;
}

fn kv_lines(
    lines: &mut Vec<Line<'static>>,
    label: &str,
    value: &str,
    value_style: Style,
    value_width: usize,
) {
    const LABEL_W: usize = 12;
    let wrapped = wrap_text(value, value_width.max(10));
    let label_style = Style::default().fg(C_FAINT);
    for (i, part) in wrapped.into_iter().enumerate() {
        if i == 0 {
            lines.push(Line::from(vec![
                Span::styled(format!("{label:<LABEL_W$} "), label_style),
                Span::styled(part, value_style),
            ]));
        } else {
            lines.push(Line::from(vec![
                Span::raw(" ".repeat(LABEL_W + 1)),
                Span::styled(part, value_style),
            ]));
        }
    }
}

fn draw_details(frame: &mut Frame, app: &App, area: Rect) {
    let Some(job) = app.selected_job().cloned() else {
        return;
    };
    let running = app.running_jobs.contains(&job.id);
    let spin = spinner(app).to_string();
    let block = panel_block(
        Line::from(vec![
            Span::styled(
                " Job Details ",
                Style::default().fg(C_TEXT).add_modifier(bold()),
            ),
            Span::styled(
                format!("· {} ", fit(&job.name, 16)),
                Style::default().fg(C_FAINT),
            ),
        ]),
        Some(Line::from(Span::styled(
            " r run · e edit ",
            Style::default().fg(C_FAINT),
        ))),
        false,
        C_PANEL,
    );
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width < 16 || inner.height == 0 {
        return;
    }
    let value_width = inner.width.saturating_sub(14) as usize;
    let mut lines: Vec<Line<'static>> = Vec::new();
    let now = app.now;

    // Status
    let (status_txt, status_style) = if running {
        (
            format!("{spin} Running…"),
            Style::default().fg(C_AMBER).add_modifier(bold()),
        )
    } else if !job.enabled {
        ("Paused".to_string(), Style::default().fg(C_FAINT))
    } else if job.last_status == Some(RunStatus::Failed) {
        (
            "Enabled · last run failed".to_string(),
            Style::default().fg(C_RED).add_modifier(bold()),
        )
    } else if job.last_status == Some(RunStatus::Success) {
        (
            "Enabled · healthy".to_string(),
            Style::default().fg(C_GREEN),
        )
    } else {
        ("Enabled · ready".to_string(), Style::default().fg(C_ACCENT))
    };
    kv_lines(&mut lines, "Status", &status_txt, status_style, value_width);

    // Connection
    match app.data.connection(&job.connection_id) {
        Some(conn) => kv_lines(
            &mut lines,
            "Connection",
            &format!("{} ({})", conn.name, conn.kind.label()),
            Style::default().fg(C_TEXT),
            value_width,
        ),
        None => kv_lines(
            &mut lines,
            "Connection",
            "missing — edit this job to pick another connection",
            Style::default().fg(C_RED),
            value_width,
        ),
    }

    // Schedule
    let schedule_txt = if !job.enabled {
        format!("{} · paused (press p to resume)", job.schedule.describe())
    } else if job.schedule == crate::vault::Schedule::Manual {
        "Manual only — run with r".to_string()
    } else if let Some(next) = job.next_run_at {
        if next <= now {
            format!("{} · due now (runs momentarily)", job.schedule.describe())
        } else {
            format!(
                "{} · {} ({})",
                job.schedule.describe(),
                relative_time(now, Some(next)),
                format_local_ts(next, "%Y-%m-%d %H:%M")
            )
        }
    } else {
        job.schedule.describe()
    };
    kv_lines(
        &mut lines,
        "Schedule",
        &schedule_txt,
        Style::default().fg(C_TEXT),
        value_width,
    );

    // Destination + format
    kv_lines(
        &mut lines,
        "Destination",
        &job.directory,
        Style::default().fg(C_TEXT),
        value_width,
    );
    let conn_kind = app
        .data
        .connection(&job.connection_id)
        .map(|c| c.kind)
        .unwrap_or(crate::vault::DbKind::Sqlite);
    let ext = job.format.extension(conn_kind);
    let keep_txt = if job.keep == 0 {
        "keep all archives".to_string()
    } else {
        format!("keep newest {}", job.keep)
    };
    kv_lines(
        &mut lines,
        "Archive",
        &format!("{} (.{ext}) · {keep_txt}", job.format.label()),
        Style::default().fg(C_TEXT),
        value_width,
    );

    // Last run
    let last_txt = match (job.last_run_at, job.last_status) {
        (Some(ts), Some(st)) => {
            let mut parts = vec![
                format_local_ts(ts, "%Y-%m-%d %H:%M:%S"),
                match st {
                    RunStatus::Success => "Success".to_string(),
                    RunStatus::Failed => "Failed".to_string(),
                },
            ];
            if let Some(ms) = job.last_duration_ms {
                parts.push(format_duration_ms(ms));
            }
            parts.join(" · ")
        }
        (Some(ts), None) => format_local_ts(ts, "%Y-%m-%d %H:%M:%S"),
        _ => "Never run yet".to_string(),
    };
    let last_style = match job.last_status {
        Some(RunStatus::Success) => Style::default().fg(C_GREEN),
        Some(RunStatus::Failed) => Style::default().fg(C_RED),
        None => Style::default().fg(C_MUTED),
    };
    kv_lines(&mut lines, "Last run", &last_txt, last_style, value_width);
    if let Some(file) = &job.last_file {
        let name = std::path::Path::new(file)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| file.clone());
        if job.last_status == Some(RunStatus::Success) {
            kv_lines(
                &mut lines,
                "Archive file",
                &name,
                Style::default().fg(C_MUTED),
                value_width,
            );
        }
    }
    if let Some(msg) = &job.last_message {
        kv_lines(
            &mut lines,
            "Message",
            msg,
            Style::default().fg(C_MUTED),
            value_width,
        );
    }

    // Session activity log for this job
    let logs: Vec<(i64, bool, String, u64)> = app
        .job_logs(&job.id, 4)
        .into_iter()
        .map(|l| (l.ts, l.ok, l.message.clone(), l.duration_ms))
        .collect();
    if logs.is_empty() {
        kv_lines(
            &mut lines,
            "Activity",
            "No runs in this session yet",
            Style::default().fg(C_FAINT),
            value_width,
        );
    } else {
        for (i, (ts, ok, msg, dur)) in logs.into_iter().enumerate() {
            let icon = if ok { "✓" } else { "✕" };
            let compact: String = msg.split_whitespace().collect::<Vec<_>>().join(" ");
            let text = format!(
                "{icon} {} · {} · {}",
                format_local_ts(ts, "%H:%M:%S"),
                format_duration_ms(dur),
                crate::text::fit(&compact, 120)
            );
            let label = if i == 0 { "Activity" } else { "" };
            kv_lines(
                &mut lines,
                label,
                &text,
                Style::default().fg(if ok { C_MUTED } else { C_RED }),
                value_width,
            );
        }
    }

    let max_lines = inner.height as usize;
    let truncated = lines.len() > max_lines;
    if truncated {
        lines.truncate(max_lines.saturating_sub(1));
        lines.push(Line::from(vec![
            Span::raw(" ".repeat(12)),
            Span::styled(
                "… more details hidden (enlarge the terminal)",
                Style::default().fg(C_FAINT),
            ),
        ]));
    }
    frame.render_widget(
        Painter(|buf: &mut Buffer, rect: Rect| {
            fill_spaces(buf, rect, Style::default().bg(C_PANEL));
        }),
        inner,
    );
    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
}
