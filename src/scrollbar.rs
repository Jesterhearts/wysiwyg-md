//! Right-edge vertical scrollbar indicator mapped to source lines.
//!
//! # Design Rationale (Source-Mapped Indicator-Only)
//!
//! `md-edit` intentionally lays out only a vertical window around the active
//! focus offset (`View::window_with_state`) and resolves Phase-2 inlines and
//! on-disk image dimensions lazily. The vertical scrollbar is a read-only
//! position indicator (no mouse click or drag scrolling) so users can see
//! where they are in a long document without maintaining a full-document
//! visual row index or fold cache:
//!
//! - **Stateless and `O(log N)`**: For documents longer than the layout window
//!   margin, thumb height and position are computed directly from
//!   `total_source_lines(text)` and the top visible row's source line via
//!   `crop::Rope::line_of_byte`. There is no per-tab fold cache, no edit
//!   invalidation, and no pointer drag state machine.
//! - **Accepted approximations**: Because the scrollbar maps to raw source
//!   lines on large documents, collapsed `<details>` blocks, collapsed
//!   frontmatter, collapsed Setext underlines, offscreen soft wrapping, scaled
//!   headings, reflowed tables, and tall block images affect thumb proportion
//!   and scroll rate. Because the scrollbar is indicator-only, clicking or
//!   dragging inside a collapsed block is never possible and dead zones or
//!   snap-back do not arise.
//! - **Short documents**: When `total_source_lines(text)` stays within
//!   `layout::window_margin(body_height) - 1`, `View::window_with_state` always
//!   spans the entire document at every scroll position (independent of Setext
//!   underlines or fold state). Those short documents use exact visual cell
//!   heights from `page.rows` directly so short files with heavy wrapping,
//!   scaled headings, or tall images still display an accurate thumb without
//!   ever switching coordinate spaces mid-scroll.
//! - **Endpoint clarity**: Whenever the track has at least 3 rows and interior
//!   scroll positions exist, track row `0` is reserved strictly for true BOF
//!   and the bottom row strictly for true EOF so a 1-row shaded gap always
//!   signals remaining offscreen content.
//!
//! ## Column Reservation
//!
//! When enabled and the terminal is wide enough (`MIN_CONTENT_WIDTH + 1`),
//! the scrollbar reserves 1 column on the right edge unconditionally. When
//! the document fits on screen, that column stays blank instead of drawing a
//! full-height thumb. Reserving the column upfront prevents text reflow and
//! layout oscillation when editing or toggling folds crosses the one-screen
//! threshold.

use crop::Rope;

use crate::layout;
use crate::layout::Page;
use crate::sidebar::MIN_CONTENT_WIDTH as SIDEBAR_MIN_CONTENT_WIDTH;
use crate::sidebar::total_source_lines;

/// Width in terminal columns reserved by the vertical scrollbar when active.
pub const SCROLLBAR_WIDTH: u16 = 1;

/// Minimum document content columns required before the scrollbar is reserved.
pub const MIN_CONTENT_WIDTH: u16 = SIDEBAR_MIN_CONTENT_WIDTH;

/// Resolved horizontal column geometry for the right-edge scrollbar.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ScrollbarLayout {
    /// Rightmost terminal column occupied by the scrollbar when active.
    pub column: Option<u16>,
}

impl ScrollbarLayout {
    /// Terminal columns reserved on the right edge (`0` when disabled or too
    /// narrow, `1` when active).
    pub const fn width(self) -> u16 {
        if self.column.is_some() {
            SCROLLBAR_WIDTH
        } else {
            0
        }
    }
}

/// Visual geometry of the solid scrollbar thumb inside the track.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScrollbarThumb {
    /// Body-relative top row of the thumb (`0..body_height`).
    pub top: u16,
    /// Height of the thumb in terminal rows (`1..=body_height`).
    pub height: u16,
}

/// Fully computed scrollbar frame ready for rendering.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ScrollbarView {
    pub layout: ScrollbarLayout,
    /// Active thumb geometry, or `None` when the document fits on screen or
    /// the scrollbar is hidden.
    pub thumb: Option<ScrollbarThumb>,
}

/// Computes the right-edge column geometry for the vertical scrollbar.
///
/// Returns an empty layout (`width() == 0`) when disabled or when reserving 1
/// column would leave fewer than [`MIN_CONTENT_WIDTH`] columns for content.
pub fn compute_layout(
    enabled: bool,
    screen_width: u16,
) -> ScrollbarLayout {
    if !enabled || screen_width < MIN_CONTENT_WIDTH.saturating_add(SCROLLBAR_WIDTH) {
        return ScrollbarLayout::default();
    }
    ScrollbarLayout {
        column: Some(screen_width - SCROLLBAR_WIDTH),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ScrollMetrics {
    total_units: usize,
    visible_units: usize,
    max_scroll: usize,
    scroll_pos: usize,
}

fn whole_page_metrics(
    page: &Page<'_>,
    top: usize,
    body_height: u16,
) -> Option<ScrollMetrics> {
    if page.rows.is_empty() || body_height == 0 {
        return None;
    }
    let clamped_top = top.min(page.rows.len() - 1);
    let max_top = page.first_visible_above(page.rows.len() - 1, body_height);
    // Keep the thumb visible even when `max_top == 0` (for example after
    // growing the terminal height) if rows are still scrolled above `top`.
    let effective_max_top = max_top.max(clamped_top);
    if effective_max_top == 0 {
        return None;
    }
    let mut total_cells = 0usize;
    let mut max_cells_above = 0usize;
    let mut cells_above_top = 0usize;
    for (idx, row) in page.rows.iter().enumerate() {
        let scale = usize::from(row.scale.max(1));
        if idx < clamped_top {
            cells_above_top += scale;
        }
        if idx < effective_max_top {
            max_cells_above += scale;
        }
        total_cells += scale;
    }
    let visible_cells = usize::from(body_height).min(total_cells).max(1);
    let max_scroll = max_cells_above.max(1);
    Some(ScrollMetrics {
        total_units: total_cells.max(visible_cells.saturating_add(max_scroll)),
        visible_units: visible_cells,
        max_scroll,
        scroll_pos: cells_above_top.min(max_scroll),
    })
}

fn source_line_metrics(
    text: &Rope,
    total_lines: usize,
    page: &Page<'_>,
    top: usize,
    body_height: u16,
) -> Option<ScrollMetrics> {
    if page.rows.is_empty() || body_height == 0 {
        return None;
    }
    let doc_len = text.byte_len();
    let page_reaches_eof = page.start + page.source.len() == doc_len;
    let page_max_top = page.first_visible_above(page.rows.len() - 1, body_height);
    let can_up = top > 0 || page.start > 0;
    let can_down = top < page_max_top || !page_reaches_eof;
    if !can_up && !can_down {
        return None;
    }

    let total_lines = total_lines.max(1);
    let visible_units = usize::from(body_height).min(total_lines).max(1);
    let max_scroll = total_lines.saturating_sub(visible_units);
    let at_bof = !can_up;
    let at_eof = !can_down;

    if max_scroll < 2 {
        if !at_bof && !at_eof {
            return Some(ScrollMetrics {
                total_units: visible_units + 2,
                visible_units,
                max_scroll: 2,
                scroll_pos: 1,
            });
        }
        return Some(ScrollMetrics {
            total_units: visible_units + 1,
            visible_units,
            max_scroll: 1,
            scroll_pos: usize::from(at_eof),
        });
    }

    let scroll_pos = if at_bof {
        0
    } else if at_eof {
        max_scroll
    } else {
        // Resolve the owning source line directly in O(1) (O(log R) for
        // preview slices) so wrapped continuations and table separators report
        // their owning line without scanning preceding rows.
        let top_byte = page.row_source_offset(top).min(doc_len);
        // Reserve `0` and `max_scroll` strictly for true BOF and EOF so
        // wrapped lines near the endpoints never show the thumb pinned at BOF
        // or EOF while offscreen content remains.
        text.line_of_byte(top_byte).clamp(1, max_scroll - 1)
    };

    Some(ScrollMetrics {
        total_units: total_lines,
        visible_units,
        max_scroll,
        scroll_pos,
    })
}

fn compute_thumb(
    metrics: ScrollMetrics,
    track_height: u16,
) -> Option<ScrollbarThumb> {
    let track = usize::from(track_height);
    if track == 0 || metrics.max_scroll == 0 || metrics.total_units == 0 {
        return None;
    }
    if track == 1 {
        return Some(ScrollbarThumb { top: 0, height: 1 });
    }
    let total = u128::try_from(metrics.total_units).unwrap_or(u128::MAX);
    let visible = u128::try_from(metrics.visible_units).unwrap_or(total);
    let track_u128 = u128::from(track_height);
    let rounded_height = ((track_u128 * visible) + total / 2) / total;
    // When at least 3 track rows and interior scroll positions exist, cap
    // thumb height to `track - 2` so `max_thumb_top >= 2` and rows `0` and
    // `max_thumb_top` remain exclusively reserved for true BOF and EOF.
    let max_thumb_height = if track >= 3 && metrics.max_scroll >= 2 {
        track - 2
    } else {
        track - 1
    };
    let thumb_height = usize::try_from(rounded_height)
        .unwrap_or(max_thumb_height)
        .clamp(1, max_thumb_height);
    let max_thumb_top = track - thumb_height;
    let max_scroll = u128::try_from(metrics.max_scroll).unwrap_or(u128::MAX);
    let scroll_pos = u128::try_from(metrics.scroll_pos.min(metrics.max_scroll)).unwrap_or(0);
    let thumb_top = if scroll_pos == 0 {
        0
    } else if scroll_pos >= max_scroll {
        max_thumb_top
    } else {
        let max_top_u128 = u128::try_from(max_thumb_top).unwrap_or(0);
        let rounded_top = ((scroll_pos * max_top_u128) + max_scroll / 2) / max_scroll;
        let top = usize::try_from(rounded_top)
            .unwrap_or(max_thumb_top)
            .min(max_thumb_top);
        if max_thumb_top >= 2 {
            top.clamp(1, max_thumb_top - 1)
        } else {
            top
        }
    };
    Some(ScrollbarThumb {
        top: thumb_top as u16,
        height: thumb_height as u16,
    })
}

/// Builds a renderable [`ScrollbarView`] for the current document viewport.
pub fn build_view(
    layout: ScrollbarLayout,
    text: &Rope,
    page: &Page<'_>,
    top: usize,
    body_height: u16,
) -> ScrollbarView {
    if layout.width() == 0 || body_height == 0 {
        return ScrollbarView {
            layout,
            thumb: None,
        };
    }
    let total_lines = total_source_lines(text);
    let whole_doc_threshold = layout::window_margin(body_height).saturating_sub(1);
    let is_whole_doc = total_lines <= whole_doc_threshold
        && page.start == 0
        && page.start + page.source.len() == text.byte_len();
    let metrics = if is_whole_doc {
        whole_page_metrics(page, top, body_height)
    } else {
        source_line_metrics(text, total_lines, page, top, body_height)
    };
    let thumb = metrics.and_then(|m| compute_thumb(m, body_height));
    ScrollbarView { layout, thumb }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::time::Instant;

    use crop::Rope;
    use md_syntax::DocumentTree;

    use super::*;
    use crate::config::SidebarConfig;
    use crate::document::Document;
    use crate::editor::Editor;
    use crate::layout::Anchor;
    use crate::layout::PageMargins;
    use crate::layout::ProseMode;
    use crate::layout::View;
    use crate::markdown;
    use crate::merge::MergeEditor;
    use crate::selection::Selection;
    use crate::tabs::Tab;
    use crate::terminal::event::Event;
    use crate::terminal::event::KeyCode;
    use crate::terminal::event::KeyEvent;
    use crate::terminal::event::KeyModifiers;
    use crate::terminal::event::MouseButton;
    use crate::terminal::event::MouseEvent;
    use crate::terminal::event::MouseEventKind;

    fn make_doc(source: &str) -> (Rope, DocumentTree) {
        let rope = Rope::from(source);
        let tree = DocumentTree::from_str(source, markdown::md_syntax_options());
        (rope, tree)
    }

    #[test]
    fn compute_layout_respects_enabled_and_min_content_width() {
        assert_eq!(compute_layout(false, 80), ScrollbarLayout::default());
        assert_eq!(compute_layout(false, 80).width(), 0);
        assert_eq!(
            compute_layout(true, MIN_CONTENT_WIDTH),
            ScrollbarLayout::default()
        );
        let min_active = compute_layout(true, MIN_CONTENT_WIDTH + 1);
        assert_eq!(
            min_active,
            ScrollbarLayout {
                column: Some(MIN_CONTENT_WIDTH),
            }
        );
        assert_eq!(min_active.width(), 1);
        let wide = compute_layout(true, 80);
        assert_eq!(wide, ScrollbarLayout { column: Some(79) });
        assert_eq!(wide.width(), 1);
    }

    #[test]
    fn document_fitting_on_screen_hides_thumb_while_reserving_column() {
        let (rope, tree) = make_doc("one\ntwo\nthree\n");
        let view = View {
            width: 80,
            height: 20,
            kitty: false,
            explicit_width: false,
            prose: ProseMode::FullWidth,
        };
        let window = view.window(&rope, &tree, 0);
        let page = view.page(&window, &tree, Selection::at(0), Default::default());
        let sb = build_view(compute_layout(true, 80), &rope, &page, 0, 20);
        assert_eq!(sb.layout.width(), 1);
        assert_eq!(sb.layout.column, Some(79));
        assert_eq!(sb.thumb, None);

        // If rows are still scrolled off the top (for example after growing
        // the terminal height while following the caret near EOF), the thumb
        // stays visible until `top` returns to 0.
        let sb_scrolled = build_view(compute_layout(true, 80), &rope, &page, 2, 20);
        let thumb = sb_scrolled
            .thumb
            .expect("content above top must keep thumb visible");
        assert_eq!(thumb.top, 20 - thumb.height);
    }

    #[test]
    fn short_document_with_heavy_wrapping_tracks_whole_page_visual_rows() {
        let src = format!("{} end", "word ".repeat(120));
        let (rope, tree) = make_doc(&src);
        let view = View {
            width: 20,
            height: 5,
            kitty: false,
            explicit_width: false,
            prose: ProseMode::FullWidth,
        };
        let window = view.window(&rope, &tree, 0);
        let page = view.page(&window, &tree, Selection::at(0), Default::default());
        let max_top = page.first_visible_above(page.rows.len() - 1, 5);
        assert!(max_top > 5);

        let layout = compute_layout(true, 20);
        let at_top = build_view(layout, &rope, &page, 0, 5).thumb.unwrap();
        let at_mid = build_view(layout, &rope, &page, max_top / 2, 5)
            .thumb
            .unwrap();
        let at_end = build_view(layout, &rope, &page, max_top, 5).thumb.unwrap();

        assert_eq!(at_top.top, 0);
        assert!(at_mid.top > 0);
        assert!(at_mid.top < 5 - at_mid.height);
        assert_eq!(at_end.top, 5 - at_end.height);
    }

    #[test]
    fn large_document_tracks_source_lines_monotonically_and_reserves_endpoints() {
        let mut src = String::new();
        for i in 0..5000 {
            src.push_str(&format!("line {i}\n"));
        }
        let (rope, tree) = make_doc(&src);
        let view = View {
            width: 80,
            height: 20,
            kitty: false,
            explicit_width: false,
            prose: ProseMode::FullWidth,
        };
        let layout = compute_layout(true, 80);

        // BOF sits at row 0.
        let w_bof = view.window(&rope, &tree, 0);
        let p_bof = view.page(&w_bof, &tree, Selection::at(0), Default::default());
        let t_bof = build_view(layout, &rope, &p_bof, 0, 20).thumb.unwrap();
        assert_eq!(t_bof.top, 0);

        // Slightly past BOF (line 10 of 5000): row 0 stays reserved as shaded
        // track.
        let off10 = rope.byte_of_line(10);
        let w10 = view.window(&rope, &tree, off10);
        let p10 = view.page(&w10, &tree, Selection::at(0), Default::default());
        let top10 = p10.resolve(Anchor::at_offset(off10));
        let t10 = build_view(layout, &rope, &p10, top10, 20).thumb.unwrap();
        assert_eq!(t10.top, 1);

        // Slightly before EOF (line 4960 of 5000): bottom row stays reserved as
        // shaded track.
        let off_near_end = rope.byte_of_line(4960);
        let w_near = view.window(&rope, &tree, off_near_end);
        let p_near = view.page(&w_near, &tree, Selection::at(0), Default::default());
        let top_near = p_near.resolve(Anchor::at_offset(off_near_end));
        let t_near = build_view(layout, &rope, &p_near, top_near, 20)
            .thumb
            .unwrap();
        assert_eq!(t_near.top, 20 - t_near.height - 1);

        // True EOF reaches the bottom of the track.
        let doc_len = rope.byte_len();
        let w_eof = view.window(&rope, &tree, doc_len);
        let p_eof = view.page(&w_eof, &tree, Selection::at(0), Default::default());
        let max_top = p_eof.first_visible_above(p_eof.rows.len() - 1, 20);
        let t_eof = build_view(layout, &rope, &p_eof, max_top, 20)
            .thumb
            .unwrap();
        assert_eq!(t_eof.top, 20 - t_eof.height);

        // Wrapped line 0 interior scroll on a large document keeps row 0
        // reserved for BOF.
        let mut wrapped = format!("{} end0\n", "wrapped ".repeat(40));
        for i in 1..100 {
            wrapped.push_str(&format!("line {i}\n"));
        }
        let (w_rope, w_tree) = make_doc(&wrapped);
        let w_view = View {
            width: 30,
            height: 20,
            kitty: false,
            explicit_width: false,
            prose: ProseMode::FullWidth,
        };
        let win = w_view.window(&w_rope, &w_tree, 0);
        let pg = w_view.page(&win, &w_tree, Selection::at(0), Default::default());
        let t_wrapped = build_view(compute_layout(true, 30), &w_rope, &pg, 2, 20)
            .thumb
            .unwrap();
        assert_eq!(t_wrapped.top, 1);
    }

    #[test]
    fn large_reflowed_table_stays_monotonic_across_separators() {
        let mut text = String::from("Intro\n\n| Col A | Col B |\n| --- | --- |\n");
        for i in 0..120 {
            text.push_str(&format!(
                "| row_{i:03} wrapped cell text | value_{i:03} more wrapped text |\n"
            ));
        }
        text.push_str("\nOutro line\n");
        let (rope, tree) = make_doc(&text);
        let width = 36u16;
        let body_height = 20u16;
        let view = View {
            width,
            height: body_height,
            kitty: false,
            explicit_width: false,
            prose: ProseMode::FullWidth,
        };
        let window = view.window(&rope, &tree, 0);
        let page = view.page_with_margins(
            &window,
            &tree,
            None,
            Selection::at(0),
            Default::default(),
            None,
            None,
            None,
            &crate::theme::DEFAULT_THEME,
            PageMargins { left: 0, right: 1 },
        );
        let layout = compute_layout(true, width);
        let mut prev_top = 0u16;
        let max_top = page.first_visible_above(page.rows.len() - 1, body_height);
        for row_idx in 0..=max_top {
            let thumb = build_view(layout, &rope, &page, row_idx, body_height)
                .thumb
                .expect("large table scrolls");
            assert!(
                thumb.top >= prev_top,
                "thumb jumped backward at row {row_idx}: {} < {}",
                thumb.top,
                prev_top
            );
            prev_top = thumb.top;
        }
    }

    #[test]
    fn render_paints_shaded_track_solid_thumb_and_clips_body_and_headings() {
        let mut src = String::from("# Very Long Scaled Heading That Fills Width\n");
        for i in 0..40 {
            src.push_str(&format!("{i:02} {}", "x".repeat(60)));
            src.push('\n');
        }
        let (rope, tree) = make_doc(&src);
        let width = 30u16;
        let height = 10u16;
        let sb_layout = compute_layout(true, width);
        let view = View {
            width,
            height,
            kitty: true,
            explicit_width: true,
            prose: ProseMode::FullWidth,
        };
        let window = view.window(&rope, &tree, 0);
        let page = view.page_with_margins(
            &window,
            &tree,
            None,
            Selection::at(0),
            Default::default(),
            None,
            None,
            None,
            &crate::theme::DEFAULT_THEME,
            PageMargins {
                left: 0,
                right: sb_layout.width(),
            },
        );
        let sb_view = build_view(sb_layout, &rope, &page, 0, height);
        let thumb = sb_view.thumb.expect("document scrolls");

        let mut screen = crate::render::Screen::new(width, height + 1);
        let mut out = Vec::new();
        let bar = crate::render::TabBar::default();
        crate::render::draw_frame_with_options(
            &mut screen,
            &mut out,
            crate::style::Size::new(width, height + 1),
            &page,
            0,
            height,
            crate::render::Footer::Status(""),
            &bar,
            crate::render::DrawOptions {
                scrollbar: Some(&sb_view),
                ..Default::default()
            },
            None,
        )
        .unwrap();

        let col = sb_layout.column.unwrap();
        let thumb_end = thumb.top + thumb.height;
        for row in 0..height {
            let cell = &screen[(col, row)];
            if row >= thumb.top && row < thumb_end {
                assert_eq!(
                    cell.symbol(),
                    "\u{2588}",
                    "expected solid thumb at row {row}"
                );
            } else {
                assert_eq!(
                    cell.symbol(),
                    "\u{2591}",
                    "expected shaded track at row {row}"
                );
            }
        }
        for row in &page.rows {
            for glyph in &row.glyphs {
                assert!(
                    glyph.x.saturating_add(glyph.width) <= col,
                    "glyph {:?} at x={} width={} overlapped scrollbar col {}",
                    glyph.text.as_str(),
                    glyph.x,
                    glyph.width,
                    col
                );
            }
        }
    }

    #[test]
    fn helix_theme_styles_scrollbar_and_respects_transparent_background() {
        let toml = r##"
"ui.background" = { bg = "#101010" }
"ui.text" = "#eeeeee"
"ui.text.inactive" = "#666666"
"ui.menu.scroll" = { fg = "#abcdef", bg = "#222222" }
"##;
        let opaque = crate::theme::parse_helix_theme("scrolltest", toml).unwrap();
        let track = opaque.scrollbar_track_style();
        let thumb = opaque.scrollbar_thumb_style();
        assert_eq!(
            track.get_fg_color(),
            Some(crate::style::Color::Rgb(crate::style::RgbColor(
                0x66, 0x66, 0x66
            )))
        );
        assert_eq!(
            track.get_bg_color(),
            Some(crate::style::Color::Rgb(crate::style::RgbColor(
                0x22, 0x22, 0x22
            )))
        );
        assert_eq!(
            thumb.get_fg_color(),
            Some(crate::style::Color::Rgb(crate::style::RgbColor(
                0xab, 0xcd, 0xef
            )))
        );

        let transparent = opaque.with_background(false);
        assert_eq!(transparent.scrollbar_track_style().get_bg_color(), None);
        assert_eq!(transparent.scrollbar_thumb_style().get_bg_color(), None);
        assert_eq!(
            transparent.scrollbar_thumb_style().get_fg_color(),
            Some(crate::style::Color::Rgb(crate::style::RgbColor(
                0xab, 0xcd, 0xef
            )))
        );
    }

    #[test]
    fn editor_scrollbar_ignores_clicks_toggles_via_palette_and_coexists_with_sidebar() {
        let mut text = String::new();
        for i in 0..120 {
            text.push_str(&format!("line {i} content\n"));
        }
        let mut editor = Editor::new(vec![Tab::new("doc.md".into(), Document::new(text))], false);
        editor.sidebar = SidebarConfig::default();
        editor.scrollbar = true;
        let now = Instant::now();
        let width = 80u16;
        let height = 22u16;
        let col = width - 1;

        // Sidebar and scrollbar coexist on wide terminals and degrade cleanly
        // on narrow ones.
        assert_eq!(editor.scrollbar_layout(80).width(), 1);
        assert_eq!(editor.scrollbar_layout(80).column, Some(79));
        assert!(editor.sidebar_layout(80).total_width > 0);
        assert_eq!(editor.scrollbar_layout(18).width(), 1);
        assert_eq!(editor.sidebar_layout(18).total_width, 0);
        assert_eq!(editor.scrollbar_layout(12).width(), 0);

        // Wheel-scroll down so `scrolled` is true.
        editor.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: 10,
                row: 5,
                modifiers: KeyModifiers::NONE,
            }),
            width,
            height,
            now,
        );
        let scrolled_top = editor.tabs[0].top.offset;
        assert!(scrolled_top > 0);

        // Left-click and right-click on the indicator column do not move the
        // cursor, open a context menu, or disturb scroll state.
        editor.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: col,
                row: 10,
                modifiers: KeyModifiers::NONE,
            }),
            width,
            height,
            now,
        );
        editor.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column: col,
                row: 10,
                modifiers: KeyModifiers::NONE,
            }),
            width,
            height,
            now,
        );
        editor.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Right),
                column: col,
                row: 10,
                modifiers: KeyModifiers::NONE,
            }),
            width,
            height,
            now,
        );
        assert!(!editor.context_menu.is_open());
        assert_eq!(editor.tabs[0].selection.cursor, 0);
        assert_eq!(editor.tabs[0].top.offset, scrolled_top);
        assert!(editor.scrolled);

        // Command palette toggles scrollbar off while preserving scroll state.
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL)),
            width,
            height,
            now,
        );
        for ch in "scrollbar".chars() {
            editor.send(
                Event::Key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE)),
                width,
                height,
                now,
            );
        }
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            width,
            height,
            now,
        );
        assert!(!editor.scrollbar);
        assert!(editor.scrolled);
        assert!(!editor.follow);
        assert_eq!(editor.tabs[0].top.offset, scrolled_top);
    }

    #[test]
    fn merge_preview_computes_scrollbar_indicator_on_overflow() {
        let mut base = String::new();
        for i in 0..120 {
            base.push_str(&format!("line {i}\n"));
        }
        let disk = format!("disk header\n{base}");
        let tab = Tab::new("merge.md".into(), Document::new(base.clone()));
        let tab_id = tab.id;
        let mut editor = Editor::new(vec![tab], false);
        editor.scrollbar = true;
        let mut merge = MergeEditor::open(
            tab_id,
            "merge.md".into(),
            "\n",
            Rope::from(base.as_str()),
            None,
            disk,
        );
        merge.enter_preview(base, false, None);
        editor.merge = Some(merge);

        let width = 80u16;
        let body_height = 20u16;
        let view = View {
            width,
            height: body_height,
            kitty: false,
            explicit_width: false,
            prose: ProseMode::FullWidth,
        };
        let preview = editor.merge.as_ref().unwrap().preview().unwrap();
        let open = HashMap::new();
        let window = view.window_with_state(&preview.rope, &preview.tree, 0, None, &open);
        let page = view.page_with_margins(
            &window,
            &preview.tree,
            None,
            Selection::at(usize::MAX),
            Default::default(),
            None,
            None,
            None,
            &crate::theme::DEFAULT_THEME,
            PageMargins { left: 0, right: 1 },
        );
        let sb = editor.scrollbar_view(&page, 0, width, body_height);
        assert_eq!(sb.layout.column, Some(79));
        let thumb = sb.thumb.expect("preview overflows viewport");
        assert_eq!(thumb.top, 0);
        assert!(thumb.height < body_height);
    }
}
