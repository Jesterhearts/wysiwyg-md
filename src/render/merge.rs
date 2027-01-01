//! Terminal screen painting for Stage 1 of the interactive merge editor.

use unicode_width::UnicodeWidthStr;

use super::Screen;
use crate::merge::CellSpanKind;
use crate::merge::DiffSide;
use crate::merge::HunkChoice;
use crate::merge::HunkDecision;
use crate::merge::LayoutMode;
use crate::merge::LineTone;
use crate::merge::MergePreviewChrome;
use crate::merge::MergeView;
use crate::merge::PaneCell;
use crate::merge::RowKind;
use crate::style::AnsiColor;
use crate::style::Color;
use crate::style::RgbColor;
use crate::style::Style;
use crate::theme::Theme;
use crate::theme::ThemeColor;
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
    let hints = if width >= 106 {
        " Tab/n Next  1-4/Click Choose  Right-Click Menu  [/]/f Fold  Enter Preview  A Apply  \
         Ctrl-S Save  Esc Cancel"
    } else if width >= 80 {
        " 1-4/Click Choose  Right-Click Menu  f Fold  Enter Preview  A Apply  Ctrl-S Save"
    } else {
        " 1-4 Choose  Enter Preview  Ctrl-S Save  Esc Cancel"
    };
    draw_reversed_bar(screen, y, width, hints, None, false, theme);
}

pub(crate) fn draw_preview_header(
    screen: &mut Screen,
    y: u16,
    width: u16,
    chrome: &MergePreviewChrome<'_>,
    theme: &Theme,
) {
    let left = format!(" {} -- Preview Merged Result", chrome.title);
    let mut parts = Vec::new();
    if chrome.counts.buffer > 0 {
        parts.push(format!("{} Buffer", chrome.counts.buffer));
    }
    if chrome.counts.disk > 0 {
        parts.push(format!("{} Disk", chrome.counts.disk));
    }
    if chrome.counts.both > 0 {
        parts.push(format!("{} Both", chrome.counts.both));
    }
    let summary = parts.join(", ");
    let suffix = if chrome.formatted {
        " [formatted]"
    } else if chrome.format_skipped {
        " [unformatted]"
    } else {
        ""
    };
    let right = if summary.is_empty() {
        format!(" Preview{suffix} ")
    } else {
        format!(" {summary}{suffix} ")
    };
    draw_reversed_bar(screen, y, width, &left, Some(&right), true, theme);
}

pub(crate) fn draw_preview_footer(
    screen: &mut Screen,
    y: u16,
    width: u16,
    chrome: &MergePreviewChrome<'_>,
    theme: &Theme,
) {
    if let Some(notice) = chrome.notice {
        draw_reversed_bar(screen, y, width, notice, None, false, theme);
        return;
    }
    let hints = if width >= 84 {
        " B/Esc Back to Diff  Ctrl-S Apply & Save  A Apply to Buffer  Up/Down/PgUp/PgDn Scroll"
    } else if width >= 68 {
        " B/Esc Back to Diff  Ctrl-S Apply & Save  A Apply to Buffer  PgUp/Dn"
    } else {
        " B Back  Ctrl-S Save  A Apply"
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

struct PaneStyles {
    row_bg: Option<Style>,
    num: Style,
    sign: Style,
    text: Style,
    changed: Style,
    marker: Style,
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
    let styles = pane_styles(cell.tone, dimmed, theme);
    if let Some(bg) = styles.row_bg {
        screen.fill_span(x, y, pane_w, bg);
    }

    if let Some(num) = cell.line_number {
        let num_str = format!("{num:>width$}", width = usize::from(line_num_w));
        screen.set_stringn(
            x,
            y,
            &num_str,
            usize::from(line_num_w.min(pane_w)),
            styles.num,
        );
    }
    let sign_x = x.saturating_add(line_num_w).saturating_add(1);
    if sign_x < x.saturating_add(pane_w) && cell.sign != ' ' {
        let mut buf = [0u8; 4];
        let s = cell.sign.encode_utf8(&mut buf);
        screen.set_string(sign_x, y, s, styles.sign);
    }
    let text_x = sign_x.saturating_add(2);
    let max_x = x.saturating_add(pane_w);
    if text_x < max_x {
        let mut cur_x = text_x;
        for span in &cell.spans {
            if cur_x >= max_x {
                break;
            }
            let style = match span.kind {
                CellSpanKind::Text => styles.text,
                CellSpanKind::ChangedText => styles.changed,
                CellSpanKind::Marker => styles.marker,
            };
            let avail = usize::from(max_x - cur_x);
            cur_x = screen.set_stringn(cur_x, y, &span.text, avail, style);
        }
    }
}

fn pane_styles(
    tone: LineTone,
    dimmed: bool,
    theme: &Theme,
) -> PaneStyles {
    let base = theme.base_style();
    let num = theme.on_canvas(theme.ui.line_number);
    let dim = theme.on_canvas(theme.semantic.dim);
    let marker = dim.italic();
    if dimmed {
        return PaneStyles {
            row_bg: None,
            num: dim,
            sign: dim,
            text: dim,
            changed: dim,
            marker,
        };
    }
    let accent = match tone {
        LineTone::Context => {
            return PaneStyles {
                row_bg: None,
                num,
                sign: base,
                text: base,
                changed: base,
                marker,
            };
        }
        LineTone::Filler => {
            return PaneStyles {
                row_bg: None,
                num: dim,
                sign: dim,
                text: dim,
                changed: dim,
                marker,
            };
        }
        LineTone::Added => theme.ui.diff_added,
        LineTone::Removed => theme.ui.diff_removed,
    };

    if theme.use_background()
        && let Some(Color::Rgb(canvas)) = theme.canvas_bg()
        && let Some(accent_rgb) = diff_accent_rgb(accent)
    {
        let line_bg = Color::Rgb(blend_rgb(canvas, accent_rgb, 16));
        let emphasis_bg = Color::Rgb(blend_rgb(canvas, accent_rgb, 36));
        let row_style = base.bg_color(Some(line_bg));
        let sign_fg = accent.resolve(base.get_fg_color());
        return PaneStyles {
            row_bg: Some(row_style),
            num: num.bg_color(Some(line_bg)),
            sign: Style::new()
                .fg_color(sign_fg)
                .bg_color(Some(line_bg))
                .bold(),
            text: row_style,
            changed: base.bg_color(Some(emphasis_bg)).bold(),
            marker: marker.bg_color(Some(line_bg)),
        };
    }

    let fg = theme.on_canvas(fg_style(accent));
    PaneStyles {
        row_bg: None,
        num,
        sign: fg.bold(),
        text: fg,
        changed: fg.bold().underline(),
        marker,
    }
}

fn blend_rgb(
    base: RgbColor,
    accent: RgbColor,
    alpha_pct: u8,
) -> RgbColor {
    let a = u16::from(alpha_pct);
    let inv = 100 - a;
    let mix = |b: u8, c: u8| -> u8 { ((u16::from(b) * inv + u16::from(c) * a + 50) / 100) as u8 };
    RgbColor(
        mix(base.0, accent.0),
        mix(base.1, accent.1),
        mix(base.2, accent.2),
    )
}

fn diff_accent_rgb(color: ThemeColor) -> Option<RgbColor> {
    match color {
        ThemeColor::Color(Color::Rgb(rgb)) => Some(rgb),
        ThemeColor::Color(Color::Ansi(ansi)) => Some(ansi_to_rgb(ansi)),
        ThemeColor::Color(Color::Ansi256(_)) | ThemeColor::Inherit | ThemeColor::Default => None,
    }
}

const fn ansi_to_rgb(ansi: AnsiColor) -> RgbColor {
    match ansi {
        AnsiColor::Black => RgbColor(30, 30, 30),
        AnsiColor::Red => RgbColor(210, 80, 80),
        AnsiColor::Green => RgbColor(80, 180, 90),
        AnsiColor::Yellow => RgbColor(210, 175, 70),
        AnsiColor::Blue => RgbColor(80, 140, 220),
        AnsiColor::Magenta => RgbColor(190, 100, 200),
        AnsiColor::Cyan => RgbColor(70, 180, 190),
        AnsiColor::White => RgbColor(200, 200, 200),
        AnsiColor::BrightBlack => RgbColor(110, 110, 110),
        AnsiColor::BrightRed => RgbColor(235, 105, 105),
        AnsiColor::BrightGreen => RgbColor(105, 210, 115),
        AnsiColor::BrightYellow => RgbColor(235, 200, 95),
        AnsiColor::BrightBlue => RgbColor(110, 165, 240),
        AnsiColor::BrightMagenta => RgbColor(215, 130, 225),
        AnsiColor::BrightCyan => RgbColor(100, 205, 215),
        AnsiColor::BrightWhite => RgbColor(240, 240, 240),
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

    #[test]
    fn rgb_theme_paints_diff_row_and_intraline_backgrounds_and_respects_toggle() {
        use crate::style::Color;
        use crate::style::Effects;
        use crate::terminal::event::KeyCode;
        use crate::terminal::event::KeyEvent;
        use crate::terminal::event::KeyModifiers;
        use crate::theme::parse_helix_theme;

        let toml = r##"
"ui.background" = { bg = "#1e1e2e" }
"ui.text" = "#cdd6f4"
"diff.plus" = "#a6e3a1"
"diff.minus" = "#f38ba8"
"##;
        let rgb_theme = parse_helix_theme("test-rgb", toml).unwrap();
        let mut merge = MergeEditor::open(
            TabId::for_test(3),
            PathBuf::from("doc.md"),
            "\n",
            Rope::from("hello old world\n"),
            None,
            "hello new world\n".into(),
        );
        let view = merge.view(80, 10);
        let mut screen = Screen::new(80, 10);
        screen.resize_and_clear_with_style(80, 10, rgb_theme.base_style());
        draw_merge_pane(&mut screen, &view, &rgb_theme);

        // Row 0 = header, row 1 = column subheader, row 2 = hunk header, row 3
        // = changed line (`hello old world` vs `hello new world`).
        let diff_y = 3;
        let row_text = screen_row_text(&screen, diff_y);
        let left_h = row_text.find("hello old").unwrap() as u16;
        let left_o = row_text.find("old").unwrap() as u16;
        let right_h = row_text.find("hello new").unwrap() as u16;
        let right_n = row_text.find("new").unwrap() as u16;

        let canvas_bg = rgb_theme.canvas_bg();
        let left_line_bg = screen[(left_h, diff_y)].style.get_bg_color();
        let left_word_bg = screen[(left_o, diff_y)].style.get_bg_color();
        let right_line_bg = screen[(right_h, diff_y)].style.get_bg_color();
        let right_word_bg = screen[(right_n, diff_y)].style.get_bg_color();

        assert!(matches!(left_line_bg, Some(Color::Rgb(_))));
        assert!(matches!(right_line_bg, Some(Color::Rgb(_))));
        assert_ne!(left_line_bg, canvas_bg);
        assert_ne!(right_line_bg, canvas_bg);
        assert_ne!(left_line_bg, right_line_bg);
        assert_ne!(left_word_bg, left_line_bg);
        assert_ne!(right_word_bg, right_line_bg);

        // Choosing Buffer dims the rejected Disk side and removes its diff
        // tint.
        merge.handle_key(
            KeyEvent::new(KeyCode::Char('1'), KeyModifiers::NONE),
            80,
            10,
        );
        let decided_view = merge.view(80, 10);
        let mut decided_screen = Screen::new(80, 10);
        decided_screen.resize_and_clear_with_style(80, 10, rgb_theme.base_style());
        draw_merge_pane(&mut decided_screen, &decided_view, &rgb_theme);
        assert_eq!(
            decided_screen[(right_h, diff_y)].style.get_bg_color(),
            canvas_bg
        );
        assert_eq!(
            decided_screen[(left_h, diff_y)].style.get_bg_color(),
            left_line_bg
        );

        // Disabling theme background omits RGB diff fills and uses
        // bold+underline intraline emphasis instead.
        let no_bg_theme = rgb_theme.with_background(false);
        let mut no_bg_screen = Screen::new(80, 10);
        draw_merge_pane(&mut no_bg_screen, &decided_view, &no_bg_theme);
        assert_eq!(no_bg_screen[(left_h, diff_y)].style.get_bg_color(), None);
        assert!(
            no_bg_screen[(left_o, diff_y)]
                .style
                .get_effects()
                .contains(Effects::UNDERLINE)
        );
    }

    #[test]
    fn preview_frame_renders_wysiwyg_without_raw_markdown_markers_or_cursor() {
        use crate::layout;
        use crate::merge::DecisionCounts;
        use crate::merge::MergePreviewChrome;
        use crate::render::DrawOptions;
        use crate::render::draw_merge_preview_frame;
        use crate::selection::Selection;
        use crate::sidebar;
        use crate::style::Size;

        let source = "# Heading\n\nHello **bold** world.\n";
        let rope = Rope::from(source);
        let tree = md_syntax::DocumentTree::from_str(source, crate::markdown::md_syntax_options());
        let view = layout::View {
            width: 80,
            height: 10,
            kitty: false,
            explicit_width: false,
            prose: layout::ProseMode::FullWidth,
        };
        let sb_layout = sidebar::compute_layout(crate::config::SidebarConfig::default(), 3, 80);
        let window =
            view.window_with_state(&rope, &tree, 0, None, &std::collections::HashMap::new());
        let page = view.page_with_gutter(
            &window,
            &tree,
            None,
            Selection::at(usize::MAX),
            crate::find::Highlights::default(),
            None,
            None,
            None,
            &DEFAULT_THEME,
            sb_layout.total_width,
        );
        let diff = crate::diff::diff_ropes(&Rope::from("# Heading\n\nOld text.\n"), &rope);
        let sb_view = sidebar::build_view_without_cursor(
            sb_layout,
            &rope,
            &page,
            0,
            10,
            sb_layout.diff_col.map(|_| &diff),
        );
        assert!(sb_view.rows.iter().all(|r| !r.is_current_line));

        let chrome = MergePreviewChrome {
            title: "notes.md",
            counts: DecisionCounts {
                buffer: 1,
                disk: 2,
                both: 0,
            },
            formatted: true,
            format_skipped: false,
            notice: None,
        };
        let mut screen = Screen::new(80, 12);
        let mut out = Vec::new();
        draw_merge_preview_frame(
            &mut screen,
            &mut out,
            Size::new(80, 12),
            &page,
            0,
            10,
            &chrome,
            DrawOptions {
                sidebar: Some(&sb_view),
                theme: &DEFAULT_THEME,
                ..DrawOptions::default()
            },
            None,
        )
        .unwrap();

        let header = screen_row_text(&screen, 0);
        assert!(header.contains("notes.md -- Preview Merged Result"));
        assert!(header.contains("1 Buffer, 2 Disk [formatted]"));

        let body: String = (1..11)
            .map(|y| screen_row_text(&screen, y))
            .collect::<Vec<_>>()
            .join("\n");
        // Heading and bold render in WYSIWYG mode without revealing `# ` or
        // `**`.
        assert!(body.contains("Heading"));
        assert!(!body.contains("# Heading"));
        assert!(body.contains("Hello bold world."));
        assert!(!body.contains("**bold**"));

        let footer = screen_row_text(&screen, 11);
        assert!(footer.contains("Back to Diff"));
        assert!(footer.contains("Apply & Save"));
    }
}
