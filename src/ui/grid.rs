//! Shared data grid used by the query result view and the table browser.
//! Renders a frozen row-number gutter, sticky header, whole-column horizontal
//! scrolling and cell-level selection.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};

use super::{
    C_ACCENT, C_BORDER, C_CYAN, C_FAINT, C_MUTED, C_PANEL, C_PURPLE, C_ROW_ALT, C_SELECT,
    C_SELECT_BRIGHT, C_SURFACE_HI, C_TEXT, bold, put, put_centered, put_raw, put_right, set_bg,
};
use crate::app::{GridCursor, Hit, HitZone};
use crate::db::CellKind;
use crate::text::{cell_inline, display_width, fit};

const MAX_COL_W: usize = 44;
const MIN_COL_W: usize = 3;
const SAMPLE_ROWS: usize = 80;

pub enum GridKind {
    Result { tab: usize },
    Data,
}

pub struct GridSpec<'a> {
    pub columns: &'a [String],
    pub rows: &'a [Vec<crate::db::Cell>],
    pub cursor: &'a mut GridCursor,
    pub focused: bool,
    /// (column name, descending)
    pub sort: Option<(&'a str, bool)>,
    /// 1-based row number of the first row (used by the data browser pages).
    pub start_row_number: usize,
    pub empty_message: &'a str,
    pub kind: GridKind,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct GridInfo {
    pub viewport_rows: usize,
    pub visible_columns: usize,
    pub cursor_row: usize,
    pub cursor_col: usize,
}

fn header_text(name: &str, sort: Option<(&str, bool)>) -> String {
    match sort {
        Some((col, desc)) if col == name => {
            format!("{name} {}", if desc { "▼" } else { "▲" })
        }
        _ => name.to_string(),
    }
}

pub fn draw_grid(
    buf: &mut Buffer,
    area: Rect,
    spec: GridSpec<'_>,
    hits: &mut Vec<HitZone>,
) -> GridInfo {
    let ncols = spec.columns.len();
    if ncols == 0 || area.width < 8 || area.height == 0 {
        return GridInfo::default();
    }
    let rows_len = spec.rows.len();
    if rows_len == 0 {
        spec.cursor.row = 0;
        spec.cursor.col = 0;
        spec.cursor.top_row = 0;
    } else {
        spec.cursor.row = spec.cursor.row.min(rows_len - 1);
        spec.cursor.col = spec.cursor.col.min(ncols - 1);
    }

    // --- Column widths ----------------------------------------------------
    let last_num = spec
        .start_row_number
        .saturating_add(rows_len.saturating_sub(1));
    let num_w = last_num.to_string().len().max(2) as u16;
    let gutter_w = num_w + 2;
    if area.width <= gutter_w + 3 {
        return GridInfo::default();
    }
    let data_width = area.width - gutter_w;

    let mut widths = vec![0usize; ncols];
    let mut headers = Vec::with_capacity(ncols);
    for (j, name) in spec.columns.iter().enumerate() {
        let h = header_text(name, spec.sort);
        widths[j] = display_width(&h).clamp(MIN_COL_W, MAX_COL_W);
        headers.push(h);
    }
    for (ri, row) in spec.rows.iter().enumerate() {
        if ri >= SAMPLE_ROWS && ri != spec.cursor.row {
            continue;
        }
        for (j, cell) in row.iter().take(ncols).enumerate() {
            let w = display_width(&cell_inline(cell));
            if w > widths[j] {
                widths[j] = w.min(MAX_COL_W);
            }
        }
    }
    for w in &mut widths {
        *w = (*w).clamp(MIN_COL_W, MAX_COL_W);
    }
    let chunk_w: Vec<usize> = widths.iter().map(|w| w + 3).collect();

    let mut numeric = vec![false; ncols];
    for (j, is_numeric) in numeric.iter_mut().enumerate() {
        for row in spec.rows.iter().take(40) {
            if let Some(cell) = row.get(j)
                && !cell.is_null()
            {
                *is_numeric = cell.kind == CellKind::Number;
                break;
            }
        }
    }

    // --- Vertical viewport ------------------------------------------------
    let visible_rows = area.height.saturating_sub(1) as usize;
    if visible_rows > 0 && rows_len > 0 {
        if spec.cursor.row < spec.cursor.top_row {
            spec.cursor.top_row = spec.cursor.row;
        }
        if spec.cursor.row >= spec.cursor.top_row + visible_rows {
            spec.cursor.top_row = spec.cursor.row + 1 - visible_rows;
        }
        let max_top = rows_len.saturating_sub(visible_rows);
        spec.cursor.top_row = spec.cursor.top_row.min(max_top);
    } else {
        spec.cursor.top_row = 0;
    }

    // --- Horizontal viewport (whole columns) ------------------------------
    let mut off = spec.cursor.col_offset.min(spec.cursor.col);
    let (vis_end, _) = loop {
        let mut used = 0usize;
        let mut end = off;
        while end < ncols && used + chunk_w[end] <= data_width as usize {
            used += chunk_w[end];
            end += 1;
        }
        if end == off && end < ncols {
            end += 1; // one oversized column still gets shown, clipped.
        }
        if spec.cursor.col < off {
            off = spec.cursor.col;
            continue;
        }
        if spec.cursor.col >= end && off < spec.cursor.col {
            off += 1;
            continue;
        }
        break (end, used);
    };
    spec.cursor.col_offset = off;
    let visible_columns = vis_end.saturating_sub(off);

    // --- Header -----------------------------------------------------------
    let header_bg = C_SURFACE_HI;
    set_bg(buf, Rect::new(area.x, area.y, area.width, 1), header_bg);
    put_right(
        buf,
        area.x,
        area.y,
        num_w,
        "#",
        Style::default()
            .fg(C_FAINT)
            .bg(header_bg)
            .add_modifier(bold()),
    );
    put_raw(
        buf,
        area.x + num_w + 1,
        area.y,
        1,
        "│",
        Style::default().fg(C_BORDER).bg(header_bg),
    );
    {
        let mut used = 0usize;
        for j in off..vis_end.min(ncols) {
            let chunk_x = area.x + gutter_w + used as u16;
            if chunk_x >= area.right() {
                break;
            }
            let cw = chunk_w[j];
            let vis_w = cw.min(area.right().saturating_sub(chunk_x) as usize) as u16;
            let sorted = matches!(spec.sort, Some((col, _)) if col == spec.columns[j].as_str());
            let style = if sorted {
                Style::default()
                    .fg(C_ACCENT)
                    .bg(header_bg)
                    .add_modifier(bold())
            } else {
                Style::default()
                    .fg(C_MUTED)
                    .bg(header_bg)
                    .add_modifier(bold())
            };
            let inner = (vis_w.saturating_sub(2) as usize).min(widths[j]);
            if inner > 0 {
                put(buf, chunk_x + 1, area.y, inner as u16, &headers[j], style);
            }
            if (cw - 1) < area.right().saturating_sub(chunk_x) as usize {
                put_raw(
                    buf,
                    chunk_x + cw as u16 - 1,
                    area.y,
                    1,
                    "│",
                    Style::default().fg(C_BORDER).bg(header_bg),
                );
            }
            if matches!(spec.kind, GridKind::Data) {
                hits.push(HitZone {
                    rect: Rect::new(chunk_x, area.y, vis_w, 1),
                    hit: Hit::DataSort(j),
                });
            }
            used += cw;
        }
    }

    let info = GridInfo {
        viewport_rows: visible_rows.max(1),
        visible_columns,
        cursor_row: spec.cursor.row,
        cursor_col: spec.cursor.col,
    };

    // --- Empty state ------------------------------------------------------
    if rows_len == 0 {
        if visible_rows > 0 {
            let msg_area = Rect::new(
                area.x + gutter_w,
                area.y + 1,
                data_width.max(1),
                (visible_rows as u16).min(area.height.saturating_sub(1)),
            );
            set_bg(
                buf,
                Rect::new(area.x, area.y + 1, area.width, area.height - 1),
                C_PANEL,
            );
            let y = msg_area.y + msg_area.height.saturating_sub(1) / 2;
            put_centered(
                buf,
                msg_area,
                y,
                spec.empty_message,
                Style::default().fg(C_FAINT).bg(C_PANEL),
            );
        }
        return info;
    }
    if visible_rows == 0 {
        return info;
    }

    // --- Rows -------------------------------------------------------------
    for (r, y) in (0..visible_rows).zip(area.y + 1..area.bottom()) {
        let abs = spec.cursor.top_row + r;
        if abs >= rows_len {
            break;
        }
        let row = &spec.rows[abs];
        let base_bg = if abs.is_multiple_of(2) {
            C_PANEL
        } else {
            C_ROW_ALT
        };
        set_bg(buf, Rect::new(area.x, y, area.width, 1), base_bg);
        let row_selected = abs == spec.cursor.row;
        let num_style = if row_selected && spec.focused {
            Style::default()
                .fg(C_ACCENT)
                .bg(base_bg)
                .add_modifier(bold())
        } else {
            Style::default().fg(C_FAINT).bg(base_bg)
        };
        put_right(
            buf,
            area.x,
            y,
            num_w,
            &(spec.start_row_number + abs).to_string(),
            num_style,
        );
        put_raw(
            buf,
            area.x + num_w + 1,
            y,
            1,
            "│",
            Style::default().fg(C_BORDER).bg(base_bg),
        );
        let mut used = 0usize;
        for j in off..vis_end.min(ncols) {
            let chunk_x = area.x + gutter_w + used as u16;
            if chunk_x >= area.right() {
                break;
            }
            let cw = chunk_w[j];
            let avail = area.right().saturating_sub(chunk_x) as usize;
            let vis_w = cw.min(avail) as u16;
            let cell_selected = row_selected && j == spec.cursor.col;
            let cell_bg = if cell_selected {
                if spec.focused {
                    C_SELECT_BRIGHT
                } else {
                    C_SELECT
                }
            } else {
                base_bg
            };
            if cell_bg != base_bg {
                set_bg(buf, Rect::new(chunk_x, y, vis_w, 1), cell_bg);
            }
            let inner = (vis_w.saturating_sub(2) as usize).min(widths[j]);
            if inner > 0
                && let Some(cell) = row.get(j)
            {
                let inline = cell_inline(cell);
                let fitted = fit(&inline, inner);
                let mut style = match cell.kind {
                    CellKind::Null => Style::default().fg(C_FAINT).add_modifier(Modifier::ITALIC),
                    CellKind::Number => Style::default().fg(C_CYAN),
                    CellKind::Blob => Style::default().fg(C_PURPLE),
                    CellKind::Text => Style::default().fg(C_TEXT),
                }
                .bg(cell_bg);
                if cell_selected && spec.focused {
                    style = style.fg(match cell.kind {
                        CellKind::Null => C_MUTED,
                        CellKind::Number => C_CYAN,
                        CellKind::Blob => C_PURPLE,
                        CellKind::Text => Color::Rgb(255, 255, 255),
                    });
                    style = style.add_modifier(bold());
                }
                let w = display_width(&fitted).min(inner);
                let x = if numeric[j] {
                    chunk_x + 1 + (inner - w) as u16
                } else {
                    chunk_x + 1
                };
                put_raw(buf, x, y, inner as u16, &fitted, style);
            }
            if (cw - 1) < avail {
                put_raw(
                    buf,
                    chunk_x + cw as u16 - 1,
                    y,
                    1,
                    "│",
                    Style::default().fg(C_BORDER).bg(cell_bg),
                );
            }
            let hit = match spec.kind {
                GridKind::Result { tab } => Hit::ResultCell {
                    tab,
                    row: abs,
                    col: j,
                },
                GridKind::Data => Hit::DataCell { row: abs, col: j },
            };
            hits.push(HitZone {
                rect: Rect::new(chunk_x, y, vis_w, 1),
                hit,
            });
            used += cw;
        }
    }
    info
}
