//! Terminal screen painting for Stage 1 of the interactive merge editor.

use unicode_width::UnicodeWidthStr;

use super::Screen;
use crate::merge::CellSpanKind;
use crate::merge::DiffSide;
use crate::merge::HunkChoice;
use crate::merge::HunkDecision;
use crate::merge::LayoutMode;
use crate::merge::LineTone;
use crate::merge::MergeView;
use crate::merge::PaneCell;
use crate::merge::RowKind;
use crate::style::Style;
use crate::theme::Theme;
use crate::theme::fg_style;

pub(crate) fn draw_merge_pane(
    screen: &mut Screen,
    view: &MergeView<'_>,
    theme: &Theme,
) {
    let width = screen.width();
    let height = screen.height();
    if width == 0 || height == 0 {
        return;
    }
    if height == 1 {
        draw_footer(screen, 0, width, view, theme);
        return;
    }

    draw_header(screen, 0, width, view, theme);

    let header_rows = view.layout.header_rows(height);
    if header_rows >= 2
        && let LayoutMode::SideBySide {
            divider_x,
            left_pane_w,
            right_pane_w,
            ..
        } = view.layout.mode
    {
        draw_column_subheader(screen, 1, divider_x, left_pane_w, right_pane_w, theme);
    }

    let body_rows = view.layout.body_height(height);
    for (offset, row) in view
        .layout
        .rows
        .iter()
        .skip(view.scroll)
        .take(usize::from(body_rows))
        .enumerate()
    {
        draw_diff_row(screen, header_rows + offset as u16, width, view, row, theme);
    }

    // Extend the vertical center divider through any blank trailing rows so
    // the two-pane split reads cleanly on short files.
    if let LayoutMode::SideBySide { divider_x, .. } = view.layout.mode {
        let drawn = view
            .layout
            .rows
            .len()
            .saturating_sub(view.scroll)
            .min(usize::from(body_rows));
        let border_style = theme.on_canvas(theme.ui.sidebar_border);
        for offset in drawn..usize::from(body_rows) {
            let y = header_rows + offset as u16;
            if divider_x < width {
                screen.set_string(divider_x, y, "│", border_style);
            }
        }
    }

    draw_footer(screen, height - 1, width, view, theme);
}

fn draw_header(
    screen: &mut Screen,
    y: u16,
    width: u16,
    view: &MergeView<'_>,
    theme: &Theme,
) {
    let left = format!(" {} -- Merge Buffer vs Disk", view.title);
    let right = if view.hunk_count == 0 {
        " No differences ".to_owned()
    } else if view.undecided_count == 0 {
        format!(
            " Hunk {}/{} | All decided ",
            view.active_hunk + 1,
            view.hunk_count
        )
    } else {
        format!(
            " Hunk {}/{} | {} undecided ",
            view.active_hunk + 1,
            view.hunk_count,
            view.undecided_count
        )
    };
    draw_reversed_bar(screen, y, width, &left, Some(&right), true, theme);
}

fn draw_column_subheader(
    screen: &mut Screen,
    y: u16,
    divider_x: u16,
    left_pane_w: u16,
    right_pane_w: u16,
    theme: &Theme,
) {
    let style = theme.on_canvas(theme.ui.heading);
    let border_style = theme.on_canvas(theme.ui.sidebar_border);
    screen.set_stringn(0, y, " Buffer (yours)", usize::from(left_pane_w), style);
    screen.set_string(divider_x, y, "│", border_style);
    screen.set_stringn(
        divider_x + 1,
        y,
        " Disk (changed)",
        usize::from(right_pane_w),
        style,
    );
}

fn draw_footer(
    screen: &mut Screen,
    y: u16,
    width: u16,
    view: &MergeView<'_>,
    theme: &Theme,
) {
    if let Some(notice) = view.notice {
        draw_reversed_bar(screen, y, width, notice, None, false, theme);
        return;
    }
    let hints = if width >= 104 {
        " Tab/n Next  1 Buffer  2 Disk  3/4 Both  [/] Fold  f Toggle  A Apply  Ctrl-S Save  Esc \
         Cancel"
    } else if width >= 64 {
        " Tab Next  1-4 Choose  [/]/f Fold  A Apply  Ctrl-S Save  Esc Cancel"
    } else {
        " 1-4 Choose  Ctrl-S Save  Esc Cancel"
    };
    draw_reversed_bar(screen, y, width, hints, None, false, theme);
}

fn draw_reversed_bar(
    screen: &mut Screen,
    y: u16,
    width: u16,
    left: &str,
    right: Option<&str>,
    bold_left: bool,
    theme: &Theme,
) {
    let width_usize = usize::from(width);
    let base = theme.status_bar_style();
    let left_style = if bold_left { base.bold() } else { base };
    screen.fill_row(y, base);
    if let Some(right_text) = right {
        let right_w = right_text.width();
        if right_w < width_usize {
            let max_left = width_usize.saturating_sub(right_w + 1);
            if max_left > 0 {
                screen.set_stringn(0, y, left, max_left, left_style);
            }
            let right_x = (width_usize - right_w) as u16;
            screen.set_stringn(right_x, y, right_text, right_w, base);
            return;
        }
    }
    screen.set_stringn(0, y, left, width_usize, left_style);
}

fn draw_diff_row(
    screen: &mut Screen,
    y: u16,
    width: u16,
    view: &MergeView<'_>,
    row: &RowKind,
    theme: &Theme,
) {
    let mode = view.layout.mode;
    match row {
        RowKind::HunkHeader {
            hunk_index,
            total_hunks,
        } => {
            let decision = view
                .decisions
                .get(*hunk_index)
                .copied()
                .unwrap_or(HunkDecision::Undecided);
            let active = *hunk_index == view.active_hunk;
            draw_hunk_header(
                screen,
                y,
                width,
                *hunk_index,
                *total_hunks,
                decision,
                active,
                theme,
            );
        }
        RowKind::FoldBar {
            fold_id,
            line_count,
            start_line,
            end_line,
            expanded,
            section_hint,
        } => {
            let focused = view.active_fold == Some(*fold_id);
            draw_fold_bar(
                screen,
                y,
                width,
                *line_count,
                *start_line,
                *end_line,
                *expanded,
                focused,
                section_hint.as_deref(),
                theme,
            );
        }
        RowKind::SideBySide {
            hunk_index,
            left,
            right,
        } => {
            if let LayoutMode::SideBySide {
                divider_x,
                left_pane_w,
                right_pane_w,
                line_num_w,
            } = mode
            {
                let decision = hunk_index
                    .and_then(|idx| view.decisions.get(idx).copied())
                    .unwrap_or(HunkDecision::Undecided);
                let left_dim = is_side_dimmed(decision, DiffSide::Buffer);
                let right_dim = is_side_dimmed(decision, DiffSide::Disk);
                draw_pane_cell(screen, 0, y, left_pane_w, line_num_w, left, left_dim, theme);
                screen.set_string(divider_x, y, "│", theme.on_canvas(theme.ui.sidebar_border));
                draw_pane_cell(
                    screen,
                    divider_x + 1,
                    y,
                    right_pane_w,
                    line_num_w,
                    right,
                    right_dim,
                    theme,
                );
            }
        }
        RowKind::Unified {
            hunk_index,
            side,
            cell,
        } => {
            if let LayoutMode::Unified { pane_w, line_num_w } = mode {
                let dimmed = match (*hunk_index, *side) {
                    (Some(idx), Some(s)) => view
                        .decisions
                        .get(idx)
                        .copied()
                        .is_some_and(|d| is_side_dimmed(d, s)),
                    _ => false,
                };
                draw_pane_cell(screen, 0, y, pane_w, line_num_w, cell, dimmed, theme);
            }
        }
    }
}

fn is_side_dimmed(
    decision: HunkDecision,
    side: DiffSide,
) -> bool {
    matches!(
        (decision, side),
        (HunkDecision::Decided(HunkChoice::Buffer), DiffSide::Disk)
            | (HunkDecision::Decided(HunkChoice::Disk), DiffSide::Buffer)
    )
}

#[allow(clippy::too_many_arguments)]
fn draw_hunk_header(
    screen: &mut Screen,
    y: u16,
    width: u16,
    hunk_index: usize,
    total_hunks: usize,
    decision: HunkDecision,
    active: bool,
    theme: &Theme,
) {
    let marker = if active { ">" } else { "─" };
    let label = format!(
        "{marker} Hunk {}/{} [{}] ",
        hunk_index + 1,
        total_hunks,
        decision.badge()
    );
    let label_w = label.width();
    let rule_len = usize::from(width).saturating_sub(label_w);
    let full = format!("{label}{}", "─".repeat(rule_len));
    let style = if active {
        theme
            .ui
            .popup_selected
            .layer_over(theme.base_style())
            .bold()
    } else if decision.is_decided() {
        theme.on_canvas(fg_style(theme.semantic.success))
    } else {
        theme.on_canvas(fg_style(theme.ui.diff_modified))
    };
    screen.set_stringn(0, y, &full, usize::from(width), style);
}

#[allow(clippy::too_many_arguments)]
fn draw_fold_bar(
    screen: &mut Screen,
    y: u16,
    width: u16,
    line_count: usize,
    start_line: usize,
    end_line: usize,
    expanded: bool,
    focused: bool,
    section_hint: Option<&str>,
    theme: &Theme,
) {
    let arrow = if expanded { "v" } else { ">" };
    let hint_suffix = if focused {
        if expanded {
            " [f: collapse]"
        } else {
            " [f: expand]"
        }
    } else {
        ""
    };
    let label = match section_hint {
        Some(hint) => format!(
            " {arrow} {line_count} unchanged lines (lines {start_line}-{end_line}, in \
             {hint}){hint_suffix} "
        ),
        None => format!(
            " {arrow} {line_count} unchanged lines (lines {start_line}-{end_line}){hint_suffix} "
        ),
    };
    let width_usize = usize::from(width);
    let label_w = label.width();
    let text = if label_w + 4 <= width_usize {
        let pad = width_usize - label_w;
        let left = pad / 2;
        let right = pad - left;
        format!("{}{label}{}", "─".repeat(left), "─".repeat(right))
    } else {
        label
    };
    let style = if focused {
        theme.on_canvas(theme.ui.heading)
    } else {
        theme.on_canvas(theme.semantic.dim)
    };
    screen.set_stringn(0, y, &text, width_usize, style);
}

#[allow(clippy::too_many_arguments)]
fn draw_pane_cell(
    screen: &mut Screen,
    x: u16,
    y: u16,
    pane_w: u16,
    line_num_w: u16,
    cell: &PaneCell,
    dimmed: bool,
    theme: &Theme,
) {
    if pane_w == 0 {
        return;
    }
    let num_style = theme.on_canvas(theme.ui.line_number);
    let (sign_style, text_style) = cell_styles(cell.tone, dimmed, theme);

    if let Some(num) = cell.line_number {
        let num_str = format!("{num:>width$}", width = usize::from(line_num_w));
        screen.set_stringn(
            x,
            y,
            &num_str,
            usize::from(line_num_w.min(pane_w)),
            num_style,
        );
    }
    let sign_x = x.saturating_add(line_num_w).saturating_add(1);
    if sign_x < x.saturating_add(pane_w) && cell.sign != ' ' {
        let mut buf = [0u8; 4];
        let s = cell.sign.encode_utf8(&mut buf);
        screen.set_string(sign_x, y, s, sign_style);
    }
    let text_x = sign_x.saturating_add(2);
    let max_x = x.saturating_add(pane_w);
    if text_x < max_x {
        let mut cur_x = text_x;
        let marker_style = theme.on_canvas(theme.semantic.dim).italic();
        for span in &cell.spans {
            if cur_x >= max_x {
                break;
            }
            let style = match span.kind {
                CellSpanKind::Text => text_style,
                CellSpanKind::Marker => marker_style,
            };
            let avail = usize::from(max_x - cur_x);
            cur_x = screen.set_stringn(cur_x, y, &span.text, avail, style);
        }
    }
}

fn cell_styles(
    tone: LineTone,
    dimmed: bool,
    theme: &Theme,
) -> (Style, Style) {
    if dimmed {
        let dim = theme.on_canvas(theme.semantic.dim);
        return (dim, dim);
    }
    let base = theme.base_style();
    match tone {
        LineTone::Context => (base, base),
        LineTone::Added => {
            let s = theme.on_canvas(fg_style(theme.ui.diff_added));
            (s.bold(), s)
        }
        LineTone::Removed => {
            let s = theme.on_canvas(fg_style(theme.ui.diff_removed));
            (s.bold(), s)
        }
        LineTone::Modified => {
            let s = theme.on_canvas(fg_style(theme.ui.diff_modified));
            (s.bold(), s)
        }
        LineTone::Filler => {
            let dim = theme.on_canvas(theme.semantic.dim);
            (dim, dim)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use crop::Rope;

    use super::draw_merge_pane;
    use crate::merge::MergeEditor;
    use crate::render::Screen;
    use crate::tabs::TabId;
    use crate::theme::DEFAULT_THEME;

    fn screen_row_text(
        screen: &Screen,
        y: u16,
    ) -> String {
        let mut s = String::new();
        for x in 0..screen.width() {
            let cell = &screen[(x, y)];
            if !cell.skip {
                s.push_str(cell.symbol());
            }
        }
        s
    }

    #[test]
    fn renders_side_by_side_header_hunk_badge_and_fold_bar() {
        let mut buf = String::from("# Intro\n");
        for i in 1..=15 {
            buf.push_str(&format!("line {i}\n"));
        }
        buf.push_str("buffer line\n");
        let disk = buf.replace("buffer line\n", "disk line\n");
        let mut merge = MergeEditor::open(
            TabId::for_test(1),
            PathBuf::from("notes.md"),
            "\n",
            Rope::from(buf.as_str()),
            None,
            disk,
        );
        let view = merge.view(100, 16);
        let mut screen = Screen::new(100, 16);
        draw_merge_pane(&mut screen, &view, &DEFAULT_THEME);

        let top = screen_row_text(&screen, 0);
        assert!(top.contains("notes.md -- Merge Buffer vs Disk"));
        assert!(top.contains("1 undecided"));

        let sub = screen_row_text(&screen, 1);
        assert!(sub.contains("Buffer (yours)"));
        assert!(sub.contains("Disk (changed)"));

        let body: String = (2..15)
            .map(|y| screen_row_text(&screen, y))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(body.contains("unchanged lines"));
        assert!(body.contains("Hunk 1/1 [UNDECIDED]"));
        assert!(body.contains("buffer line"));
        assert!(body.contains("disk line"));

        // Long filenames must truncate on the left so active hunk status stays
        // visible at 80 columns.
        let mut long_name = MergeEditor::open(
            TabId::for_test(2),
            PathBuf::from(
                "very-long-markdown-document-title-that-exceeds-eighty-columns-easily.md",
            ),
            "\n",
            Rope::from("old\n"),
            None,
            "new\n".into(),
        );
        let narrow_view = long_name.view(80, 24);
        let mut narrow_screen = Screen::new(80, 24);
        draw_merge_pane(&mut narrow_screen, &narrow_view, &DEFAULT_THEME);
        let narrow_top = screen_row_text(&narrow_screen, 0);
        assert!(narrow_top.contains("Hunk 1/1 | 1 undecided"));
    }
}
