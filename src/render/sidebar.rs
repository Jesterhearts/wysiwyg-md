use super::Screen;
use crate::diff::DiffMark;
use crate::sidebar::SidebarView;
use crate::theme::Theme;
use crate::theme::fg_style;

/// Paints the left sidebar gutter (background, border, and source line numbers)
/// for body rows `y_offset..y_offset + body_height`.
pub(super) fn draw_sidebar(
    screen: &mut Screen,
    y_offset: u16,
    body_height: u16,
    sidebar: &SidebarView,
    theme: &Theme,
) {
    let layout = sidebar.layout;
    let gutter_width = layout.total_width.min(screen.width());
    if gutter_width == 0 || body_height == 0 {
        return;
    }

    let area_height = screen.height();
    let gutter_base = theme.gutter_base_style();
    let border_style = theme.on_gutter(theme.ui.sidebar_border);
    let num_style = theme.on_gutter(theme.ui.line_number);
    let active_num_style = theme.on_gutter(theme.ui.line_number_selected);

    // Paint gutter cells up to the border (leaving the 1-cell gap after the
    // border in canvas background) so distinct `ui.gutter` backgrounds stop
    // cleanly at the vertical rule.
    let fill_width = layout
        .border_x
        .map_or(gutter_width, |bx| bx.saturating_add(1).min(gutter_width));
    let blank_row = " ".repeat(usize::from(fill_width));

    for rel_y in 0..body_height {
        let y = y_offset.saturating_add(rel_y);
        if y >= area_height {
            break;
        }
        if gutter_base != theme.base_style() {
            screen.set_stringn(0, y, &blank_row, usize::from(fill_width), gutter_base);
        }
        if let Some(border_x) = layout.border_x
            && border_x < gutter_width
        {
            screen.set_string(border_x, y, "│", border_style);
        }
    }

    for row in &sidebar.rows {
        if row.y >= body_height {
            continue;
        }
        let y = y_offset.saturating_add(row.y);
        if y >= area_height {
            continue;
        }
        if let (Some((col_x, col_w)), Some(number)) = (layout.line_number_col, row.line_number)
            && col_x < gutter_width
            && col_w > 0
        {
            let avail = gutter_width.saturating_sub(col_x).min(col_w);
            let text = format!("{number:>width$}", width = usize::from(col_w));
            let style = if row.is_current_line {
                active_num_style
            } else {
                num_style
            };
            screen.set_stringn(col_x, y, &text, usize::from(avail), style);
        }
        if let (Some(diff_x), Some(mark)) = (layout.diff_col, row.diff)
            && diff_x < gutter_width
        {
            let color = match mark {
                DiffMark::Added => theme.ui.diff_added,
                DiffMark::Modified => theme.ui.diff_modified,
                DiffMark::Deleted => theme.ui.diff_removed,
            };
            screen.set_string(diff_x, y, mark.symbol(), theme.on_gutter(fg_style(color)));
        }
    }
}
