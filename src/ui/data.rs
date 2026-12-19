//! Table data browser workspace.

use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};

use super::grid::{self, GridKind, GridSpec};
use super::{
    C_ACCENT, C_AMBER, C_BG, C_CYAN, C_DARK, C_ERROR_BG, C_FAINT, C_MUTED, C_PANEL, C_PURPLE,
    C_SELECT, C_SURFACE_HI, C_TEXT, Painter, bold, draw_input, empty_state, fill_spaces,
    panel_block, pill, put, put_raw, spinner,
};
use crate::app::{App, Focus, Hit, HitZone, LayoutInfo};
use crate::db::TableKind;
use crate::editor::Input;
use crate::text::{display_width, fit, format_count};

pub fn draw_data(
    frame: &mut Frame,
    app: &mut App,
    area: Rect,
    hits: &mut Vec<HitZone>,
    layout: &mut LayoutInfo,
) {
    if area.width < 10 || area.height < 3 {
        return;
    }
    layout.data_panel = Some(area);
    if app.data_tabs.is_empty() {
        draw_data_empty(frame, app, area, layout);
        return;
    }
    if app.active_data_tab >= app.data_tabs.len() {
        app.active_data_tab = app.data_tabs.len() - 1;
    }
    let active_idx = app.active_data_tab;
    let [tabs_area, body_area] =
        Layout::vertical([Constraint::Length(1), Constraint::Min(2)]).areas(area);
    draw_data_tabs(frame, app, tabs_area, hits);

    let tab = &app.data_tabs[active_idx];
    let focused = matches!(
        app.focus,
        Focus::DataGrid | Focus::DataFilter | Focus::DataEdit
    );
    let (table_icon, table_icon_color) = match tab.table.kind {
        TableKind::Table => ("▦", C_CYAN),
        TableKind::View => ("◇", C_PURPLE),
    };
    let editable =
        tab.table.kind == TableKind::Table && tab.table.columns.iter().any(|c| c.primary_key);
    let kind_note = if editable {
        format!("  {} · editable ", tab.table.kind.label())
    } else {
        format!("  {} · read-only ", tab.table.kind.label())
    };
    let left_title = Line::from(vec![
        Span::styled(
            format!(" {table_icon} "),
            Style::default().fg(table_icon_color).add_modifier(bold()),
        ),
        Span::styled(
            tab.table.display_name(),
            Style::default().fg(C_TEXT).add_modifier(bold()),
        ),
        Span::styled(kind_note, Style::default().fg(C_FAINT)),
    ]);
    let pages = tab.total_pages().max(1);
    let filter_mark = if tab.filter_applied.trim().is_empty() {
        ""
    } else {
        "filtered · "
    };
    let right_text = if tab.loading {
        format!(
            " {} loading… · {filter_mark}page {}/{} ",
            spinner(app),
            tab.page + 1,
            pages
        )
    } else {
        let total = tab
            .total_rows
            .map(|n| format!("{} rows", format_count(n)))
            .unwrap_or_else(|| "— rows".to_string());
        format!(" {filter_mark}{total} · page {}/{} ", tab.page + 1, pages)
    };
    let right_title = Line::from(Span::styled(right_text, Style::default().fg(C_MUTED)));
    let block = panel_block(left_title, Some(right_title), focused, C_PANEL);
    let inner = block.inner(body_area);
    frame.render_widget(block, body_area);
    if inner.width < 6 || inner.height < 1 {
        if inner.width > 0 && inner.height > 0 {
            layout.data_grid = Some(inner);
        }
        return;
    }
    let [toolbar_area, grid_area] =
        Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(inner);
    let editing_active = app.focus == Focus::DataEdit
        && app
            .cell_edit
            .as_ref()
            .is_some_and(|edit| edit.tab_id == app.data_tabs[active_idx].id);
    if grid_area.height > 0 {
        if editing_active {
            draw_cell_edit_bar(frame, app, active_idx, toolbar_area, hits);
        } else {
            draw_data_toolbar(frame, app, active_idx, toolbar_area, hits);
        }
    }
    if grid_area.height == 0 {
        return;
    }
    layout.data_grid = Some(grid_area);

    let loaded_once = app.data_tabs[active_idx].loaded_once;
    let loading = app.data_tabs[active_idx].loading;
    let error = app.data_tabs[active_idx].error.clone();
    let rows_empty = app.data_tabs[active_idx].rows.is_empty();
    let has_filter = !app.data_tabs[active_idx].filter_applied.trim().is_empty();

    if let Some(err) = error {
        frame.render_widget(
            Painter(|buf: &mut Buffer, rect: Rect| {
                fill_spaces(buf, rect, Style::default().bg(C_ERROR_BG));
                let first = err.lines().next().unwrap_or(err.as_str()).to_string();
                let lines = vec![
                    first,
                    if has_filter {
                        "Check the WHERE filter (press f to edit), or press r to retry.".to_string()
                    } else {
                        "Press r to retry. The table may have changed on the server.".to_string()
                    },
                ];
                empty_state(
                    buf,
                    rect,
                    "✕",
                    super::C_RED,
                    "Could not load rows",
                    &lines,
                    "",
                );
            }),
            grid_area,
        );
        return;
    }
    if loading && (rows_empty || !loaded_once) || (!loaded_once && rows_empty) {
        let spin = spinner(app).to_string();
        frame.render_widget(
            Painter(|buf: &mut Buffer, rect: Rect| {
                empty_state(buf, rect, &spin, C_ACCENT, "Loading rows…", &[], "");
            }),
            grid_area,
        );
        return;
    }
    frame.render_widget(
        Painter(|buf: &mut Buffer, rect: Rect| {
            let tab = &mut app.data_tabs[active_idx];
            let focused = matches!(app.focus, Focus::DataGrid | Focus::DataEdit);
            let start_row = tab
                .page
                .saturating_mul(tab.page_size as u64)
                .saturating_add(1) as usize;
            let empty_message = if has_filter {
                "No rows match this filter"
            } else {
                "Table is empty"
            };
            let sort_for_grid = tab.sort.as_ref().map(|(c, d)| (c.as_str(), *d));
            let info = grid::draw_grid(
                buf,
                rect,
                GridSpec {
                    columns: &tab.columns,
                    rows: &tab.rows,
                    cursor: &mut tab.cursor,
                    focused,
                    sort: sort_for_grid,
                    start_row_number: start_row,
                    empty_message,
                    kind: GridKind::Data,
                },
                hits,
            );
            tab.viewport_rows = info.viewport_rows.max(1);
        }),
        grid_area,
    );
}

fn draw_data_empty(frame: &mut Frame, app: &mut App, area: Rect, layout: &mut LayoutInfo) {
    let schema_tables = app.schema.as_ref().map(|s| s.tables.len()).unwrap_or(0);
    let session = app.session.is_some();
    let loading = app.schema_loading;
    let spin = spinner(app).to_string();
    let block = panel_block(
        Line::from(vec![
            Span::styled(" ▦ ", Style::default().fg(C_CYAN).add_modifier(bold())),
            Span::styled(
                "Data Browser ",
                Style::default().fg(C_TEXT).add_modifier(bold()),
            ),
        ]),
        Some(Line::from(Span::styled(
            " inline edit with a primary key ",
            Style::default().fg(C_FAINT),
        ))),
        false,
        C_PANEL,
    );
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width < 8 || inner.height == 0 {
        return;
    }
    let _ = layout;
    frame.render_widget(
        Painter(|buf: &mut Buffer, rect: Rect| {
            if !session {
                empty_state(
                    buf,
                    rect,
                    "▦",
                    C_ACCENT,
                    "No table open",
                    &[
                        "Connect to a database in the sidebar first, then choose a table to inspect its rows."
                            .to_string(),
                    ],
                    "Ctrl+P commands · F4 sidebar",
                );
            } else if loading && schema_tables == 0 {
                empty_state(
                    buf,
                    rect,
                    &spin,
                    C_AMBER,
                    "Loading schema…",
                    &[],
                    "",
                );
            } else if schema_tables == 0 {
                empty_state(
                    buf,
                    rect,
                    "▦",
                    C_MUTED,
                    "No tables or views yet",
                    &["Create a table from the SQL editor, then press F6 to refresh the schema."
                        .to_string()],
                    "Alt+1 returns to the editor",
                );
            } else {
                empty_state(
                    buf,
                    rect,
                    "▦",
                    C_CYAN,
                    "Browse & edit table data",
                    &[
                        "Pick a table in the Objects list on the left (F4 focuses the sidebar)."
                            .to_string(),
                        "Click a column header or press s to sort; press f to enter a WHERE filter."
                            .to_string(),
                        "Press Enter or double-click a cell to edit inline — tables with a primary key save with Enter, and Esc discards the draft."
                            .to_string(),
                    ],
                    "F4 Objects · Ctrl+P → Browse: …",
                );
            }
        }),
        inner,
    );
}

fn draw_data_tabs(frame: &mut Frame, app: &App, area: Rect, hits: &mut Vec<HitZone>) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let active = app
        .active_data_tab
        .min(app.data_tabs.len().saturating_sub(1));
    // Compute tab widths so the active tab stays visible even with many tabs.
    let mut widths: Vec<u16> = Vec::with_capacity(app.data_tabs.len());
    let mut labels: Vec<String> = Vec::with_capacity(app.data_tabs.len());
    for tab in &app.data_tabs {
        let icon = match tab.table.kind {
            TableKind::Table => "▦",
            TableKind::View => "◇",
        };
        let label = format!("{icon} {}", tab.table.display_name());
        let fitted = fit(&label, 20);
        let w = display_width(&fitted) as u16 + 2 + 3; // pill padding + close button
        widths.push(w);
        labels.push(fitted);
    }
    let avail = area.width;
    let mut start = 0usize;
    loop {
        let total: u16 = widths[start..=active].iter().sum();
        if total <= avail || start >= active {
            break;
        }
        start += 1;
    }
    frame.render_widget(
        Painter(|buf: &mut Buffer, area: Rect| {
            fill_spaces(buf, area, Style::default().bg(C_BG));
            let mut x = area.x;
            let end = area.right();
            for (idx, label_src) in labels.iter().enumerate().skip(start) {
                if x >= end {
                    break;
                }
                let tab = &app.data_tabs[idx];
                let is_active = idx == active;
                let text_style = if is_active {
                    Style::default().fg(C_ACCENT).add_modifier(bold())
                } else {
                    Style::default().fg(C_MUTED)
                };
                let bg = if is_active { C_SELECT } else { C_SURFACE_HI };
                let max_label_w = end.saturating_sub(x).saturating_sub(3);
                if max_label_w < 6 {
                    break;
                }
                let label = fit(label_src, max_label_w.saturating_sub(2) as usize);
                let label_w = display_width(&label) as u16 + 2;
                let Some(r) = pill(
                    buf,
                    x,
                    area.y,
                    end.saturating_sub(3),
                    &label,
                    text_style,
                    bg,
                ) else {
                    break;
                };
                hits.push(HitZone {
                    rect: r,
                    hit: Hit::DataTab(tab.id),
                });
                // Close button attached to the tab.
                let close_x = x + label_w;
                let close_rect = Rect::new(close_x, area.y, 3, 1);
                fill_spaces(buf, close_rect, Style::default().bg(bg));
                let close_style = if is_active {
                    Style::default().fg(C_TEXT).bg(bg).add_modifier(bold())
                } else {
                    Style::default().fg(C_FAINT).bg(bg)
                };
                put_raw(buf, close_x + 1, area.y, 1, "×", close_style);
                hits.push(HitZone {
                    rect: close_rect,
                    hit: Hit::DataTabClose(tab.id),
                });
                x = close_rect.right() + 1;
            }
        }),
        area,
    );
}

/// Replace the filter toolbar with an inline edit bar while a cell is being
/// edited: label, draft input (or NULL indicator), NULL toggle, Cancel, Save.
fn draw_cell_edit_bar(
    frame: &mut Frame,
    app: &App,
    idx: usize,
    area: Rect,
    hits: &mut Vec<HitZone>,
) {
    if area.width < 12 || area.height == 0 {
        return;
    }
    let Some(edit) = app.cell_edit.as_ref() else {
        return;
    };
    let Some(tab) = app.data_tabs.get(idx) else {
        return;
    };
    let col_name = tab.columns.get(edit.col).map(|s| s.as_str()).unwrap_or("?");
    let abs_row = tab.page.saturating_mul(tab.page_size as u64) + edit.row as u64 + 1;
    frame.render_widget(
        Painter(|buf: &mut Buffer, area: Rect| {
            let y = area.y;
            let x = area.x;
            let end = area.right();
            let bg = C_SELECT;
            fill_spaces(buf, area, Style::default().bg(bg).fg(C_TEXT));

            // Right-aligned buttons: [NULL] [Cancel] [Save]  (6 + 1 + 8 + 1 + 6 = 22)
            let buttons_w: u16 = 22;
            let show_buttons = area.width >= buttons_w + 6;
            let buttons_x = if show_buttons {
                end.saturating_sub(buttons_w)
            } else {
                end
            };
            if show_buttons {
                if let Some(r) = pill(
                    buf,
                    buttons_x,
                    y,
                    end,
                    "NULL",
                    if edit.set_null {
                        Style::default().fg(C_DARK).add_modifier(bold())
                    } else {
                        Style::default().fg(C_MUTED)
                    },
                    if edit.set_null { C_AMBER } else { C_SURFACE_HI },
                ) {
                    hits.push(HitZone {
                        rect: r,
                        hit: Hit::CellEditNull,
                    });
                }
                if let Some(r) = pill(
                    buf,
                    buttons_x + 7,
                    y,
                    end,
                    "Cancel",
                    Style::default().fg(C_TEXT),
                    C_SURFACE_HI,
                ) {
                    hits.push(HitZone {
                        rect: r,
                        hit: Hit::CellEditCancel,
                    });
                }
                if let Some(r) = pill(
                    buf,
                    buttons_x + 16,
                    y,
                    end,
                    "Save",
                    Style::default().fg(C_DARK).add_modifier(bold()),
                    C_ACCENT,
                ) {
                    hits.push(HitZone {
                        rect: r,
                        hit: Hit::CellEditSave,
                    });
                }
            }

            let left_end = buttons_x.saturating_sub(u16::from(show_buttons));
            let left_w = left_end.saturating_sub(x);
            if left_w < 4 {
                return;
            }
            let (input_x, input_w) = if left_w >= 28 {
                put_raw(
                    buf,
                    x,
                    y,
                    1,
                    "✎",
                    Style::default().fg(C_ACCENT).bg(bg).add_modifier(bold()),
                );
                let label = fit(&format!("{col_name} R{abs_row}"), 11);
                put_raw(
                    buf,
                    x + 2,
                    y,
                    11,
                    &label,
                    Style::default().fg(C_ACCENT).bg(bg).add_modifier(bold()),
                );
                let ix = x + 14;
                (ix, left_end.saturating_sub(ix))
            } else {
                (x, left_w)
            };
            if input_w < 3 {
                return;
            }
            let input_rect = Rect::new(input_x, y, input_w, 1);
            let input_bg = Color::Rgb(7, 11, 18);
            if edit.set_null {
                fill_spaces(buf, input_rect, Style::default().bg(input_bg));
                let msg = fit(
                    "NULL — press F8 to type a value",
                    input_w.saturating_sub(2) as usize,
                );
                put_raw(
                    buf,
                    input_x + 1,
                    y,
                    input_w.saturating_sub(2),
                    &msg,
                    Style::default()
                        .fg(C_AMBER)
                        .bg(input_bg)
                        .add_modifier(bold()),
                );
            } else {
                draw_input(
                    buf,
                    input_rect,
                    &edit.input,
                    true,
                    "new value",
                    C_TEXT,
                    input_bg,
                );
            }
            // Clicking anywhere on the left side of the edit bar (label, input
            // or empty space, including the gap before the buttons) focuses
            // the draft; only the buttons keep their own targets.
            hits.push(HitZone {
                rect: Rect::new(x, y, buttons_x.saturating_sub(x).max(1), 1),
                hit: Hit::CellEditFocus,
            });
        }),
        area,
    );
}

fn draw_data_toolbar(
    frame: &mut Frame,
    app: &mut App,
    idx: usize,
    area: Rect,
    hits: &mut Vec<HitZone>,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let focus_filter = app.focus == Focus::DataFilter;
    frame.render_widget(
        Painter(|buf: &mut Buffer, area: Rect| {
            fill_spaces(buf, area, Style::default().bg(C_PANEL));
            let tab = &mut app.data_tabs[idx];
            let y = area.y;
            let end = area.right();
            let pages = tab.total_pages().max(1);
            let can_prev = tab.page > 0;
            let can_next = tab.page + 1 < pages;
            let mut x = area.x;

            let (prev_style, _) = if can_prev {
                (Style::default().fg(C_TEXT), ())
            } else {
                (Style::default().fg(C_FAINT), ())
            };
            if let Some(r) = pill(buf, x, y, end, "‹ Prev", prev_style, C_SURFACE_HI) {
                if can_prev {
                    hits.push(HitZone {
                        rect: r,
                        hit: Hit::DataPrevPage,
                    });
                }
                x = r.right() + 1;
            }
            let (next_style, _) = if can_next {
                (Style::default().fg(C_TEXT), ())
            } else {
                (Style::default().fg(C_FAINT), ())
            };
            if let Some(r) = pill(buf, x, y, end, "Next ›", next_style, C_SURFACE_HI) {
                if can_next {
                    hits.push(HitZone {
                        rect: r,
                        hit: Hit::DataNextPage,
                    });
                }
                x = r.right() + 1;
            }
            let page_text = format!("{}/{}", tab.page + 1, pages);
            if x + display_width(&page_text) as u16 + 2 < end {
                let w = put(
                    buf,
                    x,
                    y,
                    end - x,
                    &page_text,
                    Style::default().fg(C_MUTED).bg(C_PANEL),
                );
                x += w + 1;
            }
            if let Some(r) = pill(
                buf,
                x,
                y,
                end,
                "⟳",
                if tab.loading {
                    Style::default().fg(C_AMBER)
                } else {
                    Style::default().fg(C_MUTED)
                },
                C_SURFACE_HI,
            ) {
                hits.push(HitZone {
                    rect: r,
                    hit: Hit::DataRefresh,
                });
                x = r.right() + 1;
            }
            let applied = !tab.filter_applied.trim().is_empty();
            let has_clear = applied || (focus_filter && !tab.filter_input.is_empty());
            let mut filter_end = end;
            if has_clear && end.saturating_sub(x) >= 8 {
                let clear_rect = Rect::new(end - 3, y, 3, 1);
                fill_spaces(buf, clear_rect, Style::default().bg(C_SURFACE_HI));
                put_raw(
                    buf,
                    clear_rect.x + 1,
                    y,
                    1,
                    "×",
                    Style::default()
                        .fg(C_MUTED)
                        .bg(C_SURFACE_HI)
                        .add_modifier(bold()),
                );
                hits.push(HitZone {
                    rect: clear_rect,
                    hit: Hit::DataClearFilter,
                });
                filter_end = end - 4;
            }
            if filter_end > x + 4 {
                let rect = Rect::new(x + 1, y, filter_end - x - 1, 1);
                let bg = if focus_filter {
                    Color::Rgb(11, 18, 30)
                } else {
                    Color::Rgb(7, 11, 18)
                };
                // accent bar: blue while editing, amber when a filter is
                // applied and idle, border colour when unused.
                let accent = if focus_filter {
                    C_ACCENT
                } else if applied {
                    C_AMBER
                } else {
                    super::C_BORDER
                };
                put_raw(buf, x, y, 1, "▌", Style::default().fg(accent).bg(C_PANEL));
                let placeholder = "WHERE  e.g. status = 'active'";
                if focus_filter {
                    draw_input(buf, rect, &tab.filter_input, true, placeholder, C_TEXT, bg);
                } else {
                    // While focus is elsewhere show only the applied
                    // expression, never an uncommitted draft.
                    let shown = Input::with_value(tab.filter_applied.clone(), false);
                    draw_input(buf, rect, &shown, false, placeholder, C_TEXT, bg);
                }
                hits.push(HitZone {
                    rect,
                    hit: Hit::DataFilterField,
                });
            }
        }),
        area,
    );
}
