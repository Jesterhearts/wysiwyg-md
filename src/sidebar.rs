use crop::Rope;

use crate::config::SidebarConfig;
use crate::diff::DiffMark;
use crate::diff::LineDiff;
use crate::layout::Page;

/// Minimum document content columns required before the sidebar is shown.
pub const MIN_CONTENT_WIDTH: u16 = 12;

/// Minimum digit columns reserved for source line numbers so single-digit
/// documents do not shift horizontally when reaching line 10.
pub const MIN_LINE_NUMBER_DIGITS: u16 = 2;

/// Resolved horizontal column geometry for the left sidebar gutter.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SidebarLayout {
    /// Total terminal columns reserved on the left (`0` when hidden).
    pub total_width: u16,
    /// `(start_x, width)` of the right-aligned source line number column.
    pub line_number_col: Option<(u16, u16)>,
    /// Terminal column of the diff indicator (`+`, `-`, `~`) when enabled.
    pub diff_col: Option<u16>,
    /// Terminal column of the vertical separator (`│`) when visible.
    pub border_x: Option<u16>,
}

/// Visual sidebar metadata for one laid-out row in the viewport.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SidebarRow {
    /// Body-relative top terminal row (`0..body_height`).
    pub y: u16,
    /// Number of terminal rows occupied by this visual row (`row.scale`).
    pub height: u16,
    /// 1-based source line number for the first visual row of a source line.
    pub line_number: Option<usize>,
    /// True when this visual row's source line contains the active cursor.
    pub is_current_line: bool,
    /// Aggregated diff indicator for the source line(s) represented by this
    /// row.
    pub diff: Option<DiffMark>,
}

/// Fully computed sidebar frame ready for rendering.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SidebarView {
    pub layout: SidebarLayout,
    pub rows: Vec<SidebarRow>,
}

/// Returns the number of displayed source lines in `text` (at least 1,
/// counting a trailing empty line after a final newline).
pub fn total_source_lines(text: &Rope) -> usize {
    if text.byte_len() == 0 {
        1
    } else {
        text.line_of_byte(text.byte_len()) + 1
    }
}

fn decimal_digits(mut value: usize) -> u16 {
    let mut digits = 1u16;
    while value >= 10 {
        value /= 10;
        digits = digits.saturating_add(1);
    }
    digits
}

/// Computes the horizontal column layout for the sidebar given `config`,
/// `total_lines`, and the terminal `screen_width`.
///
/// Returns an empty layout (`total_width == 0`) when the sidebar is disabled,
/// has no active columns, or would leave fewer than [`MIN_CONTENT_WIDTH`]
/// columns for document content.
pub fn compute_layout(
    config: SidebarConfig,
    total_lines: usize,
    screen_width: u16,
) -> SidebarLayout {
    if !config.enabled {
        return SidebarLayout::default();
    }

    let mut x = 0u16;
    let line_number_col = if config.line_numbers {
        let digits = decimal_digits(total_lines.max(1)).max(MIN_LINE_NUMBER_DIGITS);
        let col = (x, digits);
        x = x.saturating_add(digits);
        Some(col)
    } else {
        None
    };

    let diff_col = if config.diff {
        if x > 0 {
            x = x.saturating_add(1);
        }
        let col = x;
        x = x.saturating_add(1);
        Some(col)
    } else {
        None
    };

    if x == 0 {
        return SidebarLayout::default();
    }

    // Reserve one space before the border, the `│` border cell, and one gap
    // column between the border and document content.
    let border_x = x.saturating_add(1);
    let total_width = x.saturating_add(3);
    if screen_width < total_width.saturating_add(MIN_CONTENT_WIDTH) {
        return SidebarLayout::default();
    }

    SidebarLayout {
        total_width,
        line_number_col,
        diff_col,
        border_x: Some(border_x),
    }
}

/// Projects the visible rows of `page` into a [`SidebarView`] for rendering.
pub fn build_view(
    layout: SidebarLayout,
    text: &Rope,
    cursor: usize,
    page: &Page<'_>,
    top: usize,
    body_height: u16,
    line_diff: Option<&LineDiff>,
) -> SidebarView {
    build_view_inner(
        layout,
        text,
        Some(cursor),
        page,
        top,
        body_height,
        line_diff,
    )
}

/// Projects the visible rows of a read-only preview `page` into a
/// [`SidebarView`] without highlighting any line as the active cursor line.
pub fn build_view_without_cursor(
    layout: SidebarLayout,
    text: &Rope,
    page: &Page<'_>,
    top: usize,
    body_height: u16,
    line_diff: Option<&LineDiff>,
) -> SidebarView {
    build_view_inner(layout, text, None, page, top, body_height, line_diff)
}

fn build_view_inner(
    layout: SidebarLayout,
    text: &Rope,
    cursor: Option<usize>,
    page: &Page<'_>,
    top: usize,
    body_height: u16,
    line_diff: Option<&LineDiff>,
) -> SidebarView {
    if layout.total_width == 0 || body_height == 0 {
        return SidebarView::default();
    }
    let max_byte = text.byte_len();
    let cursor_line = cursor.map(|c| text.line_of_byte(c.min(max_byte)));
    let window_start_line = text.line_of_byte(page.start.min(max_byte));
    let window_end_byte = (page.start + page.source.len()).min(max_byte);
    let window_last_line = if window_end_byte == max_byte {
        total_source_lines(text).saturating_sub(1)
    } else if window_end_byte > page.start && text.byte(window_end_byte - 1) == b'\n' {
        text.line_of_byte(window_end_byte - 1)
    } else {
        text.line_of_byte(window_end_byte)
    };
    let mut rows = Vec::new();
    for (row_idx, y, row) in page.visible(top, body_height) {
        let (line_number, is_current_line, diff) = match &row.source_line_range {
            Some(range) => {
                let (start_line, end_line) = source_line_bounds(text, range, max_byte);
                let diff = line_diff.and_then(|d| {
                    let (diff_start, diff_end) = hidden_inclusive_diff_bounds(
                        page,
                        row_idx,
                        start_line,
                        end_line,
                        window_start_line,
                        window_last_line,
                        text,
                        max_byte,
                    );
                    d.range_mark(diff_start, diff_end)
                });
                (
                    Some(start_line + 1),
                    cursor_line.is_some_and(|line| (start_line..=end_line).contains(&line)),
                    diff,
                )
            }
            None => (None, false, None),
        };
        rows.push(SidebarRow {
            y,
            height: row.scale,
            line_number,
            is_current_line,
            diff,
        });
    }
    SidebarView { layout, rows }
}

fn source_line_bounds(
    text: &Rope,
    range: &std::ops::Range<usize>,
    max_byte: usize,
) -> (usize, usize) {
    let start_byte = range.start.min(max_byte);
    let mut end_byte = range.end.min(max_byte);
    if end_byte > start_byte && text.byte(end_byte - 1) == b'\n' {
        end_byte -= 1;
    }
    (text.line_of_byte(start_byte), text.line_of_byte(end_byte))
}

/// Extends a primary row's diff aggregation range to include adjacent hidden
/// source lines (such as collapsed Setext underlines, standalone HTML container
/// tags, or table delimiter rows) that emit no primary row of their own.
#[allow(clippy::too_many_arguments)]
fn hidden_inclusive_diff_bounds(
    page: &Page<'_>,
    row_idx: usize,
    start_line: usize,
    end_line: usize,
    window_start_line: usize,
    window_last_line: usize,
    text: &Rope,
    max_byte: usize,
) -> (usize, usize) {
    let has_prev_primary = page.rows[..row_idx]
        .iter()
        .any(|row| row.source_line_range.is_some());
    let diff_start = if has_prev_primary {
        start_line
    } else {
        window_start_line.min(start_line)
    };
    let diff_end = match page.rows[row_idx + 1..]
        .iter()
        .find_map(|row| row.source_line_range.as_ref())
    {
        Some(next_range) => {
            let next_start_line = text.line_of_byte(next_range.start.min(max_byte));
            end_line.max(next_start_line.saturating_sub(1))
        }
        None => end_line.max(window_last_line),
    };
    (diff_start, diff_end)
}

#[cfg(test)]
mod tests {
    use crop::Rope;

    use super::MIN_CONTENT_WIDTH;
    use super::SidebarLayout;
    use super::compute_layout;
    use super::total_source_lines;
    use crate::config::SidebarConfig;

    #[test]
    fn total_source_lines_matches_displayed_lines() {
        assert_eq!(total_source_lines(&Rope::from("")), 1);
        assert_eq!(total_source_lines(&Rope::from("hello")), 1);
        assert_eq!(total_source_lines(&Rope::from("hello\n")), 2);
        assert_eq!(total_source_lines(&Rope::from("a\nb")), 2);
        assert_eq!(total_source_lines(&Rope::from("a\nb\n")), 3);
        assert_eq!(total_source_lines(&Rope::from("a\r\nb\r\n")), 3);
    }

    #[test]
    fn compute_layout_scales_digits_and_hides_when_disabled_or_narrow() {
        let cfg = SidebarConfig::default();

        // 1..=99 lines with line numbers + diff:
        // [num:2][sp][diff:1][sp][border:1][gap:1] = 7.
        assert_eq!(
            compute_layout(cfg, 1, 80),
            SidebarLayout {
                total_width: 7,
                line_number_col: Some((0, 2)),
                diff_col: Some(3),
                border_x: Some(5),
            }
        );
        assert_eq!(
            compute_layout(cfg, 99, 80),
            SidebarLayout {
                total_width: 7,
                line_number_col: Some((0, 2)),
                diff_col: Some(3),
                border_x: Some(5),
            }
        );

        // 100 lines expand to 3 digits -> width 8.
        assert_eq!(
            compute_layout(cfg, 100, 80),
            SidebarLayout {
                total_width: 8,
                line_number_col: Some((0, 3)),
                diff_col: Some(4),
                border_x: Some(6),
            }
        );

        // 10_000 lines expand to 5 digits -> width 10.
        assert_eq!(
            compute_layout(cfg, 10_000, 80),
            SidebarLayout {
                total_width: 10,
                line_number_col: Some((0, 5)),
                diff_col: Some(6),
                border_x: Some(8),
            }
        );

        // Line numbers only -> width 5; diff only -> width 4.
        assert_eq!(
            compute_layout(
                SidebarConfig {
                    enabled: true,
                    line_numbers: true,
                    diff: false,
                },
                10,
                80
            ),
            SidebarLayout {
                total_width: 5,
                line_number_col: Some((0, 2)),
                diff_col: None,
                border_x: Some(3),
            }
        );
        assert_eq!(
            compute_layout(
                SidebarConfig {
                    enabled: true,
                    line_numbers: false,
                    diff: true,
                },
                10,
                80
            ),
            SidebarLayout {
                total_width: 4,
                line_number_col: None,
                diff_col: Some(0),
                border_x: Some(2),
            }
        );

        // Disabled sidebar or all sub-features disabled produce width 0.
        assert_eq!(
            compute_layout(SidebarConfig::disabled(), 50, 80),
            SidebarLayout::default()
        );
        assert_eq!(
            compute_layout(
                SidebarConfig {
                    enabled: true,
                    line_numbers: false,
                    diff: false,
                },
                50,
                80
            ),
            SidebarLayout::default()
        );

        // Narrow terminal suppresses sidebar when content would shrink below
        // MIN_CONTENT_WIDTH.
        assert_eq!(
            compute_layout(cfg, 10, 7 + MIN_CONTENT_WIDTH - 1),
            SidebarLayout::default()
        );
        assert_eq!(
            compute_layout(cfg, 10, 7 + MIN_CONTENT_WIDTH).total_width,
            7
        );
    }

    #[test]
    fn sidebar_renders_line_numbers_wraps_scaled_headings_tables_and_details() {
        use std::num::NonZeroU16;

        use crate::document::Document;
        use crate::layout::DetailsContext;
        use crate::layout::ProseMode;
        use crate::layout::View;
        use crate::render::DrawOptions;
        use crate::render::Footer;
        use crate::render::Screen;
        use crate::render::TabBar;
        use crate::render::draw_frame_with_options;
        use crate::selection::Selection;
        use crate::style::Effects;
        use crate::style::Size;
        use crate::theme::Theme;

        let text = concat!(
            "# Heading\n",
            "alpha beta gamma delta epsilon\n",
            "<details>\n",
            "<summary>Fold</summary>\n",
            "hidden line\n",
            "</details>\n",
            "| ColA | ColB |\n",
            "| ---- | ---- |\n",
            "| one  | two  |\n",
            "after\n"
        );
        let doc = Document::new(text.into());
        let width = 26u16;
        let height = 14u16;
        let body_height = height - 1;
        let layout = compute_layout(
            SidebarConfig {
                enabled: true,
                line_numbers: true,
                diff: false,
            },
            total_source_lines(&doc.text),
            width,
        );
        assert_eq!(layout.total_width, 5);

        let view = View {
            width,
            height: body_height,
            kitty: false,
            explicit_width: false,
            prose: ProseMode::FullWidth,
        };
        let empty_details = std::collections::HashMap::new();
        let window = view.window_with_state(&doc.text, doc.tree(), 0, None, &empty_details);
        let details_ctx = DetailsContext {
            open: &empty_details,
            revealed: None,
        };
        let page = view.page_with_gutter(
            &window,
            doc.tree(),
            None,
            Selection::at(0),
            Default::default(),
            None,
            Some(&details_ctx),
            None,
            &Theme::default_ansi(),
            layout.total_width,
        );
        let sidebar = super::build_view(layout, &doc.text, 0, &page, 0, body_height, None);

        let mut screen = Screen::new(0, 0);
        let mut wire = Vec::new();
        draw_frame_with_options(
            &mut screen,
            &mut wire,
            Size::new(width, height),
            &page,
            0,
            body_height,
            Footer::Status(""),
            &TabBar::default(),
            DrawOptions {
                sidebar: Some(&sidebar),
                ..DrawOptions::default()
            },
            None,
        )
        .unwrap();

        let row_str = |y: u16| -> String {
            (0..width)
                .map(|x| screen[(x, y)].symbol())
                .collect::<String>()
                .trim_end()
                .to_owned()
        };

        // Line 1 is active (bold); line 2 wraps so row 2 has blank line number;
        // collapsed <details> starts on line 3 and hides lines 4..6; table
        // starts on line 7; "after" is line 10; trailing empty row is line 11;
        // below EOF keeps the vertical separator without a line number.
        assert_eq!(row_str(0), " 1 │ # Heading");
        assert!(screen[(1, 0)].style.get_effects().contains(Effects::BOLD));
        assert!(row_str(1).starts_with(" 2 │ alpha"));
        assert!(screen[(1, 1)].style.get_effects().contains(Effects::DIMMED));
        assert!(row_str(2).starts_with("   │ "));
        assert_eq!(row_str(3), " 3 │ \u{25B8} Fold");
        assert!(row_str(4).starts_with(" 7 │ "));
        assert!(row_str(5).starts_with(" 8 │ "));
        assert!(row_str(6).starts_with(" 9 │ "));
        assert_eq!(row_str(7), "10 │ after");
        assert_eq!(row_str(8), "11 │");
        assert_eq!(row_str(9), "   │");

        // Centered prose mode centers inside the content area to the right of
        // the sidebar.
        let centered_view = View {
            width: 50,
            height: 10,
            kitty: false,
            explicit_width: false,
            prose: ProseMode::Centered {
                wrap_width: NonZeroU16::new(20).unwrap(),
            },
        };
        let centered_page = centered_view.page_with_gutter(
            &window,
            doc.tree(),
            None,
            Selection::at(0),
            Default::default(),
            None,
            Some(&details_ctx),
            None,
            &Theme::default_ansi(),
            layout.total_width,
        );
        // 50 - 5 = 45 content cols; (45 - 20) / 2 = 12; margin = 5 + 12 = 17.
        assert_eq!(centered_page.rows[0].x, 17);
        assert_eq!(centered_page.caret, (0, 17));

        // Kitty scaled heading starts past gutter_width and occupies 3 rows.
        let kitty_doc = Document::new("# Big\nbody".into());
        let kitty_view = View {
            width: 40,
            height: 10,
            kitty: true,
            explicit_width: true,
            prose: ProseMode::FullWidth,
        };
        let kitty_win = kitty_view.window_with_state(
            &kitty_doc.text,
            kitty_doc.tree(),
            6,
            None,
            &empty_details,
        );
        let kitty_page = kitty_view.page_with_gutter(
            &kitty_win,
            kitty_doc.tree(),
            None,
            Selection::at(6),
            Default::default(),
            None,
            None,
            None,
            &Theme::default_ansi(),
            layout.total_width,
        );
        assert_eq!(kitty_page.rows[0].scale, 3);
        assert_eq!(kitty_page.rows[0].x, layout.total_width);
        let kitty_sidebar = super::build_view(layout, &kitty_doc.text, 6, &kitty_page, 0, 10, None);
        assert_eq!(kitty_sidebar.rows.len(), 2);
        assert_eq!(kitty_sidebar.rows[0].y, 0);
        assert_eq!(kitty_sidebar.rows[0].height, 3);
        assert_eq!(kitty_sidebar.rows[0].line_number, Some(1));
        assert!(!kitty_sidebar.rows[0].is_current_line);
        assert_eq!(kitty_sidebar.rows[1].y, 3);
        assert_eq!(kitty_sidebar.rows[1].line_number, Some(2));
        assert!(kitty_sidebar.rows[1].is_current_line);

        // A collapsed multiline inline image combines physical lines 1 and 2
        // into one logical row; placing the cursor in `after` on line 2 still
        // highlights that row's line number (`1`).
        let multi_img = "before ![alt\ntext](pic.png) after\nnext\n";
        let multi_doc = Document::new(multi_img.into());
        let after_offset = multi_img.find("after").unwrap();
        let multi_view = View {
            width: 50,
            height: 6,
            kitty: false,
            explicit_width: false,
            prose: ProseMode::FullWidth,
        };
        let multi_win = multi_view.window_with_state(
            &multi_doc.text,
            multi_doc.tree(),
            after_offset,
            None,
            &empty_details,
        );
        let multi_page = multi_view.page_with_gutter(
            &multi_win,
            multi_doc.tree(),
            None,
            Selection::at(after_offset),
            Default::default(),
            None,
            None,
            None,
            &Theme::default_ansi(),
            layout.total_width,
        );
        let multi_sidebar = super::build_view(
            layout,
            &multi_doc.text,
            after_offset,
            &multi_page,
            0,
            6,
            None,
        );
        assert_eq!(multi_sidebar.rows[0].line_number, Some(1));
        assert!(multi_sidebar.rows[0].is_current_line);
        assert_eq!(multi_sidebar.rows[1].line_number, Some(3));
        assert!(!multi_sidebar.rows[1].is_current_line);
    }

    #[test]
    fn sidebar_toggles_via_f6_and_palette_and_keeps_clicks_aligned() {
        use std::time::Instant;

        use crate::document::Document;
        use crate::editor::Editor;
        use crate::tabs::Tab;
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyCode;
        use crate::terminal::event::KeyEvent;
        use crate::terminal::event::KeyModifiers;
        use crate::terminal::event::MouseButton;
        use crate::terminal::event::MouseEvent;
        use crate::terminal::event::MouseEventKind;

        let now = Instant::now();
        let text = "[link](https://example.com) word\nsecond line\n";
        let mut editor = Editor::new(
            vec![Tab::new("doc.md".into(), Document::new(text.into()))],
            false,
        );
        let second_line = text.find("second").unwrap();
        editor.tabs[0].selection = crate::selection::Selection::at(second_line);
        assert!(!editor.sidebar.enabled);

        // F6 toggles sidebar on without breaking scroll state.
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::F(6), KeyModifiers::NONE)),
            60,
            10,
            now,
        );
        assert!(editor.sidebar.enabled);
        assert_eq!(editor.message(), " Sidebar on");

        // Clicking on 'w' in "word" (rendered as "link word" starting at col 7
        // with line numbers + diff enabled, so "link " is cols 7..12 and 'w' is
        // col 12) places cursor at 'w'.
        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
        ] {
            editor.send(
                Event::Mouse(MouseEvent {
                    kind,
                    column: 12,
                    row: 0,
                    modifiers: KeyModifiers::NONE,
                }),
                60,
                10,
                now,
            );
        }
        let expected_w = text.find("word").unwrap();
        assert_eq!(editor.tabs[0].selection.cursor, expected_w);

        // Clicking inside the sidebar (column 1 on row 0) does NOT follow the
        // link and moves the cursor to the first glyph of line 1 (`'l'`).
        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
        ] {
            editor.send(
                Event::Mouse(MouseEvent {
                    kind,
                    column: 1,
                    row: 0,
                    modifiers: KeyModifiers::NONE,
                }),
                60,
                10,
                now,
            );
        }
        assert_eq!(editor.tabs[0].selection.cursor, 1);

        // Toggle line numbers off via Command Palette; diff column stays active
        // (width 4).
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL)),
            60,
            10,
            now,
        );
        editor.send(Event::Paste("Sidebar Line Numbers".into()), 60, 10, now);
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            60,
            10,
            now,
        );
        assert!(!editor.sidebar.line_numbers);
        assert_eq!(editor.sidebar_layout(60).total_width, 4);

        // Toggle diff indicators off via Command Palette; sidebar width drops
        // to 0.
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL)),
            60,
            10,
            now,
        );
        editor.send(Event::Paste("Sidebar Diff Indicators".into()), 60, 10, now);
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            60,
            10,
            now,
        );
        assert!(!editor.sidebar.diff);
        assert_eq!(editor.sidebar_layout(60).total_width, 0);

        // Toggle sidebar off via F6.
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::F(6), KeyModifiers::NONE)),
            60,
            10,
            now,
        );
        assert!(!editor.sidebar.enabled);
        assert_eq!(editor.message(), " Sidebar off");
    }

    #[test]
    fn helix_theme_styles_sidebar_gutter_and_respects_theme_background() {
        use crate::document::Document;
        use crate::layout::ProseMode;
        use crate::layout::View;
        use crate::render::DrawOptions;
        use crate::render::Footer;
        use crate::render::Screen;
        use crate::render::TabBar;
        use crate::render::draw_frame_with_options;
        use crate::selection::Selection;
        use crate::style::Color;
        use crate::style::RgbColor;
        use crate::style::Size;
        use crate::theme::parse_helix_theme;

        let theme_toml = r##"
            "ui.background" = { bg = "#1e1e2e" }
            "ui.text" = "#cdd6f4"
            "ui.gutter" = { fg = "#45475a", bg = "#181825" }
            "ui.linenr" = "#6c7086"
            "ui.linenr.selected" = { fg = "#f9e2af", modifiers = ["bold"] }
        "##;
        let theme = parse_helix_theme("test", theme_toml).unwrap();
        let doc = Document::new("first\nsecond\n".into());
        let layout = compute_layout(
            SidebarConfig {
                enabled: true,
                line_numbers: true,
                diff: false,
            },
            total_source_lines(&doc.text),
            40,
        );
        let view = View {
            width: 40,
            height: 5,
            kitty: false,
            explicit_width: false,
            prose: ProseMode::FullWidth,
        };
        let empty = std::collections::HashMap::new();
        let win = view.window_with_state(&doc.text, doc.tree(), 0, None, &empty);
        let page = view.page_with_gutter(
            &win,
            doc.tree(),
            None,
            Selection::at(0),
            Default::default(),
            None,
            None,
            None,
            &theme,
            layout.total_width,
        );
        let sidebar = super::build_view(layout, &doc.text, 0, &page, 0, 5, None);

        let mut screen = Screen::new(0, 0);
        let mut wire = Vec::new();
        draw_frame_with_options(
            &mut screen,
            &mut wire,
            Size::new(40, 6),
            &page,
            0,
            5,
            Footer::Status(""),
            &TabBar::default(),
            DrawOptions {
                sidebar: Some(&sidebar),
                theme: &theme,
                ..DrawOptions::default()
            },
            None,
        )
        .unwrap();

        assert_eq!(
            screen[(1, 0)].style.get_fg_color(),
            Some(Color::Rgb(RgbColor(0xf9, 0xe2, 0xaf)))
        );
        assert_eq!(
            screen[(1, 0)].style.get_bg_color(),
            Some(Color::Rgb(RgbColor(0x18, 0x18, 0x25)))
        );
        assert_eq!(
            screen[(1, 1)].style.get_fg_color(),
            Some(Color::Rgb(RgbColor(0x6c, 0x70, 0x86)))
        );
        assert_eq!(
            screen[(3, 0)].style.get_fg_color(),
            Some(Color::Rgb(RgbColor(0x45, 0x47, 0x5a)))
        );
        // Gap cell past border uses canvas bg, not gutter bg.
        assert_eq!(
            screen[(4, 0)].style.get_bg_color(),
            Some(Color::Rgb(RgbColor(0x1e, 0x1e, 0x2e)))
        );

        // Disabling theme_background clears gutter background too.
        let transparent = theme.with_background(false);
        draw_frame_with_options(
            &mut screen,
            &mut wire,
            Size::new(40, 6),
            &page,
            0,
            5,
            Footer::Status(""),
            &TabBar::default(),
            DrawOptions {
                sidebar: Some(&sidebar),
                theme: &transparent,
                ..DrawOptions::default()
            },
            None,
        )
        .unwrap();
        assert_eq!(screen[(1, 0)].style.get_bg_color(), None);
        assert_eq!(screen[(3, 0)].style.get_bg_color(), None);
    }

    #[test]
    fn sidebar_renders_diff_indicators_in_green_red_yellow_and_collapsed_details() {
        use crate::diff::diff_lines;
        use crate::document::Document;
        use crate::layout::DetailsContext;
        use crate::layout::ProseMode;
        use crate::layout::View;
        use crate::render::DrawOptions;
        use crate::render::Footer;
        use crate::render::Screen;
        use crate::render::TabBar;
        use crate::render::draw_frame_with_options;
        use crate::selection::Selection;
        use crate::style::AnsiColor;
        use crate::style::Color;
        use crate::style::RgbColor;
        use crate::style::Size;
        use crate::theme::Theme;
        use crate::theme::parse_helix_theme;

        let baseline = concat!(
            "keep\n",
            "old line\n",
            "after remove\n",
            "<details>\n",
            "<summary>Box</summary>\n",
            "inner\n",
            "</details>\n",
        );
        let current = concat!(
            "keep\n",
            "changed line\n",
            "added line\n",
            "after remove\n",
            "<details>\n",
            "<summary>Box</summary>\n",
            "inner edited\n",
            "</details>\n",
        );
        let doc = Document::new(current.into());
        let line_diff = diff_lines(baseline, current);
        let width = 40u16;
        let height = 9u16;
        let body_height = height - 1;
        let layout = compute_layout(
            SidebarConfig::default(),
            total_source_lines(&doc.text),
            width,
        );
        assert_eq!(layout.diff_col, Some(3));
        assert_eq!(layout.total_width, 7);

        let view = View {
            width,
            height: body_height,
            kitty: false,
            explicit_width: false,
            prose: ProseMode::FullWidth,
        };
        let empty = std::collections::HashMap::new();
        let win = view.window_with_state(&doc.text, doc.tree(), 0, None, &empty);
        let details_ctx = DetailsContext {
            open: &empty,
            revealed: None,
        };
        let page = view.page_with_gutter(
            &win,
            doc.tree(),
            None,
            Selection::at(0),
            Default::default(),
            None,
            Some(&details_ctx),
            None,
            &Theme::default_ansi(),
            layout.total_width,
        );
        let sidebar = super::build_view(
            layout,
            &doc.text,
            0,
            &page,
            0,
            body_height,
            Some(&line_diff),
        );

        let del_doc = Document::new("keep\nafter\n".into());
        let del_diff = diff_lines("keep\ngone\nafter\n", "keep\nafter\n");
        let del_win = view.window_with_state(&del_doc.text, del_doc.tree(), 0, None, &empty);
        let del_page = view.page_with_gutter(
            &del_win,
            del_doc.tree(),
            None,
            Selection::at(0),
            Default::default(),
            None,
            None,
            None,
            &Theme::default_ansi(),
            layout.total_width,
        );
        let del_sidebar = super::build_view(
            layout,
            &del_doc.text,
            0,
            &del_page,
            0,
            body_height,
            Some(&del_diff),
        );

        let mut screen = Screen::new(0, 0);
        let mut wire = Vec::new();
        draw_frame_with_options(
            &mut screen,
            &mut wire,
            Size::new(width, height),
            &page,
            0,
            body_height,
            Footer::Status(""),
            &TabBar::default(),
            DrawOptions {
                sidebar: Some(&sidebar),
                ..DrawOptions::default()
            },
            None,
        )
        .unwrap();

        // Line 1 unchanged, line 2 modified (~ yellow), line 3 added (+ green),
        // line 4 unchanged, collapsed <details> at line 5 aggregates inner edit
        // (~ yellow).
        assert_eq!(screen[(3, 0)].symbol(), " ");
        assert_eq!(screen[(3, 1)].symbol(), "~");
        assert_eq!(
            screen[(3, 1)].style.get_fg_color(),
            Some(Color::Ansi(AnsiColor::Yellow))
        );
        assert_eq!(screen[(3, 2)].symbol(), "+");
        assert_eq!(
            screen[(3, 2)].style.get_fg_color(),
            Some(Color::Ansi(AnsiColor::Green))
        );
        assert_eq!(screen[(3, 3)].symbol(), " ");
        assert_eq!(screen[(3, 4)].symbol(), "~");
        assert_eq!(
            screen[(3, 4)].style.get_fg_color(),
            Some(Color::Ansi(AnsiColor::Yellow))
        );

        // Deleted marker renders `-` in red on the deletion boundary line.
        draw_frame_with_options(
            &mut screen,
            &mut wire,
            Size::new(width, height),
            &del_page,
            0,
            body_height,
            Footer::Status(""),
            &TabBar::default(),
            DrawOptions {
                sidebar: Some(&del_sidebar),
                ..DrawOptions::default()
            },
            None,
        )
        .unwrap();
        assert_eq!(screen[(3, 1)].symbol(), "-");
        assert_eq!(
            screen[(3, 1)].style.get_fg_color(),
            Some(Color::Ansi(AnsiColor::Red))
        );

        // Helix diff scopes recolor +, -, ~ markers.
        let helix_theme = parse_helix_theme(
            "diff-test",
            r##"
            "diff.plus" = "#a6e3a1"
            "diff.minus" = "#f38ba8"
            "diff.delta" = "#f9e2af"
            "##,
        )
        .unwrap();
        draw_frame_with_options(
            &mut screen,
            &mut wire,
            Size::new(width, height),
            &page,
            0,
            body_height,
            Footer::Status(""),
            &TabBar::default(),
            DrawOptions {
                sidebar: Some(&sidebar),
                theme: &helix_theme,
                ..DrawOptions::default()
            },
            None,
        )
        .unwrap();
        assert_eq!(
            screen[(3, 1)].style.get_fg_color(),
            Some(Color::Rgb(RgbColor(0xf9, 0xe2, 0xaf)))
        );
        assert_eq!(
            screen[(3, 2)].style.get_fg_color(),
            Some(Color::Rgb(RgbColor(0xa6, 0xe3, 0xa1)))
        );
    }

    #[test]
    fn build_view_surfaces_diff_marks_from_hidden_source_lines() {
        use crate::diff::DiffMark;
        use crate::diff::diff_lines;
        use crate::document::Document;
        use crate::layout::ProseMode;
        use crate::layout::View;
        use crate::selection::Selection;
        use crate::theme::Theme;

        let cfg = SidebarConfig {
            enabled: true,
            line_numbers: true,
            diff: true,
        };
        let view = View {
            width: 80,
            height: 10,
            kitty: false,
            explicit_width: false,
            prose: ProseMode::FullWidth,
        };
        let theme = Theme::default_ansi();

        // Changing a collapsed Setext underline (`===` -> `---`) surfaces on
        // the heading row once the cursor moves away.
        let setext_base = "Heading\n===\nBody\n";
        let setext_curr = "Heading\n---\nBody\n";
        let doc = Document::new(setext_curr.into());
        let cursor = setext_curr.len();
        let window = view.window(&doc.text, doc.tree(), cursor);
        let layout = compute_layout(cfg, total_source_lines(&doc.text), 80);
        let page = view.page_with_gutter(
            &window,
            doc.tree(),
            None,
            Selection::at(cursor),
            Default::default(),
            None,
            None,
            None,
            &theme,
            layout.total_width,
        );
        let diff = diff_lines(setext_base, setext_curr);
        let sidebar = super::build_view(layout, &doc.text, cursor, &page, 0, 10, Some(&diff));
        assert_eq!(sidebar.rows[0].line_number, Some(1));
        assert_eq!(sidebar.rows[0].diff, Some(DiffMark::Modified));
        assert_eq!(sidebar.rows[1].line_number, Some(3));
        assert_eq!(sidebar.rows[1].diff, None);

        // Leading and trailing hidden HTML container lines attach to their
        // neighboring visible row without leaking across unaffected lines.
        let html_base = "<div>\n\nHello\n\nWorld\n\n</div>";
        let html_curr = "<div align=\"center\">\n\nHello\n\nWorld\n\n</div> ";
        let doc = Document::new(html_curr.into());
        let cursor = html_curr.find("Hello").unwrap();
        let window = view.window(&doc.text, doc.tree(), cursor);
        let layout = compute_layout(cfg, total_source_lines(&doc.text), 80);
        let page = view.page_with_gutter(
            &window,
            doc.tree(),
            None,
            Selection::at(cursor),
            Default::default(),
            None,
            None,
            None,
            &theme,
            layout.total_width,
        );
        let diff = diff_lines(html_base, html_curr);
        let sidebar = super::build_view(layout, &doc.text, cursor, &page, 0, 10, Some(&diff));
        assert_eq!(sidebar.rows[0].line_number, Some(2));
        assert_eq!(sidebar.rows[0].diff, Some(DiffMark::Modified));
        let hello_row = sidebar
            .rows
            .iter()
            .find(|r| r.line_number == Some(3))
            .expect("Hello row");
        assert_eq!(hello_row.diff, None);
        let last_visible = sidebar.rows.last().expect("trailing visible row");
        assert_eq!(last_visible.diff, Some(DiffMark::Modified));
    }
}
