use std::collections::HashMap;
use std::fmt;
use std::num::NonZeroU16;
use std::ops::Deref;
use std::ops::Range;
use std::sync::Arc;

use md_syntax::DocumentTree;
use unicode_width::UnicodeWidthStr;

use crate::find::Highlights;
use crate::images::DecodeKey;
use crate::markdown;
use crate::markdown::DecodedText;
use crate::markdown::HtmlAlign;
use crate::markdown::Link;
use crate::markdown::Script;
use crate::markdown::SyntaxCache;
use crate::markdown::Task;
use crate::selection::Selection;
use crate::spell::SpellChecker;
use crate::style::Effects;
#[cfg(test)]
use crate::theme::DEFAULT_THEME;
use crate::theme::Theme;
use crate::theme::ThemeColor;

mod blocks;
mod details;
mod image;
mod page;
mod table;
mod width;
mod wrap;

pub use details::DetailsContext;
pub use details::DetailsRow;
pub use image::BlockImageRow;
pub use image::ImageContext;
pub use image::ImageHit;
pub use image::ImageLabelKind;
pub use image::InlineImageSpan;
pub use image::StableBlockPreview;
pub(crate) use image::StablePreviewSource;
pub(crate) use width::measure_glyph;
use wrap::BreakKind;
use wrap::LineGlyph;
use wrap::PendingInlineImage;
use wrap::overlaps_active;
use wrap::rows;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GlyphText<'a> {
    Borrowed(&'a str),
    Inline(DecodedText),
}

impl<'a> GlyphText<'a> {
    pub fn as_str(&self) -> &str {
        match self {
            Self::Borrowed(s) => s,
            Self::Inline(d) => d.as_str(),
        }
    }
}

impl Deref for GlyphText<'_> {
    type Target = str;

    fn deref(&self) -> &str {
        self.as_str()
    }
}

impl AsRef<str> for GlyphText<'_> {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl<'a> From<&'a str> for GlyphText<'a> {
    fn from(text: &'a str) -> Self {
        Self::Borrowed(text)
    }
}

impl PartialEq<&str> for GlyphText<'_> {
    fn eq(
        &self,
        other: &&str,
    ) -> bool {
        self.as_str() == *other
    }
}

impl PartialEq<str> for GlyphText<'_> {
    fn eq(
        &self,
        other: &str,
    ) -> bool {
        self.as_str() == other
    }
}

impl fmt::Display for GlyphText<'_> {
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl<'a> FromIterator<GlyphText<'a>> for String {
    fn from_iter<I: IntoIterator<Item = GlyphText<'a>>>(iter: I) -> Self {
        let mut out = String::new();
        for text in iter {
            out.push_str(text.as_str());
        }
        out
    }
}

#[derive(Clone, Copy)]
pub struct Glyph<'a> {
    pub text: GlyphText<'a>,
    pub x: u16,
    /// Total laid-out terminal cell span (already multiplied by `row.scale`).
    pub width: u16,
    /// Unscaled OSC 66 explicit width (`w=`) override when the terminal must
    /// allocate more cells than `unicode-width` reports.
    pub explicit_width: Option<u8>,
    pub offset: usize,
    /// Exclusive raw source byte end of this glyph (not extended across hidden
    /// closing delimiters or trailing hard breaks).
    pub source_end: usize,
    pub modifiers: Effects,
    pub script: Option<Script>,
    pub foreground: ThemeColor,
    pub background: ThemeColor,
    pub underline_color: ThemeColor,
    pub selected: bool,
    pub matched: bool,
    pub misspelled: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum BreakHighlight {
    Selected,
    Matched,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ProseMode {
    #[default]
    FullWidth,
    Centered {
        /// Maximum width in terminal columns for prose lines.
        wrap_width: NonZeroU16,
    },
}

/// Horizontal margins reserved outside the document content area.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PageMargins {
    /// Left sidebar width in terminal columns (`0` when hidden).
    pub left: u16,
    /// Right scrollbar width in terminal columns (`0` when hidden).
    pub right: u16,
}

/// Column geometry derived from the terminal width, optional left/right
/// margins, and [`ProseMode`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ColumnLayout {
    pub screen_width: u16,
    pub gutter_width: u16,
    pub content_width: u16,
    pub full_limit: u16,
    pub prose_limit: u16,
    pub prose_view_width: u16,
    pub prose_margin: u16,
    pub centered: bool,
}

impl ColumnLayout {
    pub fn new(
        screen_width: u16,
        margins: PageMargins,
        prose: ProseMode,
    ) -> Self {
        let right_margin = margins.right.min(screen_width.saturating_sub(1));
        let usable_width = screen_width.saturating_sub(right_margin);
        let gutter_width = margins.left.min(usable_width.saturating_sub(1));
        let content_width = usable_width.saturating_sub(gutter_width);
        let full_limit = content_width.saturating_sub(1).max(1);
        match prose {
            ProseMode::FullWidth => Self {
                screen_width,
                gutter_width,
                content_width,
                full_limit,
                prose_limit: full_limit,
                prose_view_width: content_width,
                prose_margin: gutter_width,
                centered: false,
            },
            ProseMode::Centered { wrap_width } => {
                let target = wrap_width.get();
                let prose_limit = target.min(full_limit).max(1);
                let prose_view_width = target.saturating_add(1).min(content_width);
                let prose_margin =
                    gutter_width.saturating_add(content_width.saturating_sub(target) / 2);
                let centered = content_width > target;
                Self {
                    screen_width,
                    gutter_width,
                    content_width,
                    full_limit,
                    prose_limit,
                    prose_view_width,
                    prose_margin,
                    centered,
                }
            }
        }
    }

    /// Computes the left screen column for a prose row of width `width`,
    /// applying an optional HTML `align` override within the prose column.
    pub fn prose_row_x(
        self,
        width: u16,
        align: Option<HtmlAlign>,
    ) -> u16 {
        match align {
            None | Some(HtmlAlign::Left) => self.prose_margin,
            Some(HtmlAlign::Center) => {
                self.prose_margin + self.prose_limit.saturating_sub(width) / 2
            }
            Some(HtmlAlign::Right) => self.prose_margin + self.prose_limit.saturating_sub(width),
        }
    }

    /// Computes the left screen column for a wide block (table, code block, or
    /// block image). Narrow blocks align with the prose left margin; wider
    /// blocks center across the content area while keeping the trailing caret
    /// column in bounds.
    pub fn wide_block_x(
        self,
        content_width: u16,
    ) -> u16 {
        if !self.centered {
            return self.gutter_width;
        }
        if content_width <= self.prose_limit {
            self.prose_margin
        } else {
            self.gutter_width.saturating_add(
                self.content_width
                    .saturating_sub(content_width)
                    .min(self.content_width.saturating_sub(1))
                    / 2,
            )
        }
    }

    /// Computes the left screen column for a wide block with an optional HTML
    /// `align` override.
    pub fn wide_block_aligned_x(
        self,
        content_width: u16,
        align: Option<HtmlAlign>,
    ) -> u16 {
        let Some(align) = align else {
            return self.wide_block_x(content_width);
        };
        if content_width <= self.prose_limit {
            self.prose_row_x(content_width, Some(align))
        } else {
            match align {
                HtmlAlign::Left => self.gutter_width,
                HtmlAlign::Center => {
                    self.gutter_width + self.full_limit.saturating_sub(content_width) / 2
                }
                HtmlAlign::Right => {
                    self.gutter_width + self.full_limit.saturating_sub(content_width)
                }
            }
        }
    }
}

pub struct Row<'a> {
    pub glyphs: Vec<Glyph<'a>>,
    pub scale: u16,
    pub heading: Option<usize>,
    /// Source byte span of the physical line(s) represented by this primary
    /// visual row, or `None` for wrapped continuations and preview-only rows.
    pub source_line_range: Option<Range<usize>>,
    // Source offset where a continuation row begins (may precede the first
    // visible glyph when hidden opening delimiters start the wrapped word).
    wrap_start: Option<usize>,
    pub(super) end: usize,
    /// Left screen column where this row starts (`0` in full-width mode).
    pub x: u16,
    pub(super) width: u16,
    wrapped: bool,
    // On a wrapped table line the insertion point can precede the border.
    table_end_x: Option<u16>,
    pub break_highlight: Option<(u16, BreakHighlight)>,
    pub block_image: Option<BlockImageRow>,
    pub details_row: Option<DetailsRow>,
    pub table_separator: Option<Arc<str>>,
    pub inline_images: Vec<InlineImageSpan>,
    pub preview_only: bool,
}

pub(super) fn row_scale(
    heading: Option<usize>,
    view: View,
) -> u16 {
    let scale = match heading {
        Some(1) => 3,
        Some(_) => 2,
        None => 1,
    };
    let effective_width =
        ColumnLayout::new(view.width, PageMargins::default(), view.prose).prose_view_width;
    if view.kitty && effective_width > scale * 2 && view.height >= scale {
        scale
    } else {
        1
    }
}

impl Row<'_> {
    pub(super) fn new(
        heading: Option<usize>,
        kitty: bool,
        width: u16,
        height: u16,
    ) -> Self {
        let scale = row_scale(
            heading,
            View {
                width,
                height,
                kitty,
                explicit_width: false,
                prose: ProseMode::FullWidth,
            },
        );
        Self {
            glyphs: Vec::new(),
            scale,
            heading,
            source_line_range: None,
            wrap_start: None,
            end: 0,
            x: 0,
            width: 0,
            wrapped: false,
            table_end_x: None,
            break_highlight: None,
            block_image: None,
            details_row: None,
            table_separator: None,
            inline_images: Vec::new(),
            preview_only: false,
        }
    }

    pub fn end_x(&self) -> u16 {
        self.x.saturating_add(self.width)
    }

    pub fn contains_column(
        &self,
        column: u16,
    ) -> bool {
        column >= self.x && column < self.end_x()
    }

    pub(super) fn is_table_separator(&self) -> bool {
        self.table_separator.is_some()
    }

    pub(super) fn shift_x(
        &mut self,
        dx: u16,
    ) {
        if dx == 0 {
            return;
        }
        self.set_x(self.x.saturating_add(dx));
    }

    pub(super) fn set_x(
        &mut self,
        new_x: u16,
    ) {
        let old_x = self.x;
        if new_x == old_x {
            return;
        }
        self.x = new_x;
        for glyph in &mut self.glyphs {
            glyph.x = glyph.x.saturating_sub(old_x).saturating_add(new_x);
        }
        for inline in &mut self.inline_images {
            inline.x = inline.x.saturating_sub(old_x).saturating_add(new_x);
        }
        if let Some((x, _)) = &mut self.break_highlight {
            *x = x.saturating_sub(old_x).saturating_add(new_x);
        }
        if let Some(end_x) = &mut self.table_end_x {
            *end_x = end_x.saturating_sub(old_x).saturating_add(new_x);
        }
    }

    pub fn home(&self) -> usize {
        self.wrap_start.unwrap_or_else(|| self.hit(0))
    }

    pub fn end(&self) -> usize {
        self.end
    }

    pub fn hit(
        &self,
        column: u16,
    ) -> usize {
        if column >= self.end_x() {
            return self.end;
        }
        self.glyphs
            .iter()
            .rev()
            .find(|g| g.x <= column)
            // A row without an opening pipe may have a one-column indent
            // to align it with neighbouring rows that have one.
            .or_else(|| self.glyphs.first())
            .map_or(self.end, |g| g.offset)
    }

    /// Exclusive interior source offset for a selection ending at `column` on
    /// this row, stopping before hidden closing delimiters and hard breaks.
    pub fn hit_end(
        &self,
        column: u16,
    ) -> usize {
        if self.preview_only || self.glyphs.is_empty() {
            return self.end;
        }
        if self.block_image.is_some() || self.details_row.is_some() {
            return if column >= self.end_x() {
                self.end
            } else {
                self.hit(column)
            };
        }
        let at_or_past_end = column >= self.end_x();
        let limit = if at_or_past_end {
            self.table_end_x.unwrap_or(column)
        } else {
            column
        };
        for g in self.glyphs.iter().rev() {
            if g.x.saturating_add(g.width) > limit {
                continue;
            }
            if g.source_end == g.offset {
                // On wrapped table rows, repeated cell dividers have zero
                // source span (`source_end == offset`) and non-space text;
                // stop at the cell boundary instead of crossing into a
                // preceding cell.
                if self.table_end_x.is_some() && g.text != " " {
                    return if at_or_past_end {
                        self.end
                    } else {
                        self.hit(column)
                    };
                }
                continue;
            }
            if !at_or_past_end || g.source_end <= self.end {
                return g.source_end;
            }
        }
        if self.table_end_x.is_some() {
            if at_or_past_end {
                self.end
            } else {
                self.hit(column)
            }
        } else {
            self.home()
        }
    }
}

/// A collapsed standalone HTML container tag line positioned at a visual row
/// boundary so Up/Down navigation can stop on it and reveal its tags.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct HiddenContainerStop {
    /// Visual row index immediately after this hidden line (between
    /// `row_slot - 1` and `row_slot`, or `rows.len()` at EOF).
    pub(super) row_slot: usize,
    /// Source byte start of the hidden tag line.
    pub(super) start: usize,
    /// Exclusive source byte end of the hidden tag line's content (before any
    /// trailing newline).
    pub(super) content_end: usize,
}

/// Result of moving one visual step vertically (`Up` or `Down`) from a row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VerticalStep {
    /// Landed on an existing visible row at `(row, offset)`.
    Row { row: usize, offset: usize },
    /// Landed on a collapsed standalone HTML container tag line at `offset` so
    /// the next layout frame reveals its tags.
    HiddenLine { offset: usize },
}

pub struct Page<'a> {
    pub source: &'a str,
    pub start: usize,
    links: Vec<Link>,
    tasks: Vec<Task>,
    image_hits: Vec<ImageHit>,
    decode_keys: Vec<DecodeKey>,
    pub rows: Vec<Row<'a>>,
    pub caret: (usize, u16),
    active_match_rows: Option<(usize, usize)>,
    active_preview_rows: Option<(usize, usize)>,
    leading_reveal_content_start: Option<usize>,
    revealed_details_headers: Vec<(usize, Range<usize>)>,
    hidden_container_stops: Vec<HiddenContainerStop>,
    prose_margin: u16,
    explicit_width: bool,
    groups: Vec<(usize, usize)>,
    pub contains_cursor: bool,
    pub active_block_preview: Option<StableBlockPreview>,
    pub misspellings: Vec<Range<usize>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum AnchorKind {
    Row(usize),
    SourceOffset,
    PreviewRow(usize),
    TableSeparator,
}

impl Default for AnchorKind {
    fn default() -> Self {
        Self::Row(0)
    }
}

// A line or reflowed table can occupy several rows. Local row numbers
// change as the window moves, so remember the source and row within it.
#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub struct Anchor {
    pub offset: usize,
    pub(super) kind: AnchorKind,
}

impl Anchor {
    pub fn at_offset(offset: usize) -> Self {
        Self {
            offset,
            kind: AnchorKind::Row(0),
        }
    }
}

// Preserves which side of a shared wrap boundary or repeated table border was
// targeted, even if revealing Markdown markers inserts earlier rows in the
// same source line.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CaretHint {
    anchor: Anchor,
    column: u16,
    wrap_end: bool,
}

#[derive(Clone, Copy)]
pub struct View {
    pub width: u16,
    pub height: u16,
    pub kitty: bool,
    pub explicit_width: bool,
    pub prose: ProseMode,
}

pub struct Window {
    pub text: String,
    pub start: usize,
}

fn line_end_byte(
    text: &crop::Rope,
    line: usize,
) -> usize {
    if line < text.line_len() {
        text.byte_of_line(line) + text.line(line).byte_len()
    } else {
        text.byte_len()
    }
}

/// Returns the vertical line margin used by [`View::window_with_state`] above
/// and below the active focus line.
pub(crate) fn window_margin(height: u16) -> usize {
    usize::from(height).max(24).saturating_mul(2) + 8
}

impl View {
    #[cfg(test)]
    pub fn window(
        self,
        text: &crop::Rope,
        tree: &DocumentTree,
        focus: usize,
    ) -> Window {
        let empty = HashMap::new();
        self.window_with_state(text, tree, focus, None, &empty)
    }

    #[cfg(test)]
    pub fn window_with_stable(
        self,
        text: &crop::Rope,
        tree: &DocumentTree,
        focus: usize,
        stable_preview: Option<&StableBlockPreview>,
    ) -> Window {
        let empty = HashMap::new();
        self.window_with_state(text, tree, focus, stable_preview, &empty)
    }

    pub fn window_with_state(
        self,
        text: &crop::Rope,
        tree: &DocumentTree,
        focus: usize,
        stable_preview: Option<&StableBlockPreview>,
        details_open: &HashMap<usize, bool>,
    ) -> Window {
        // Leave generous vertical margin (at least 2x 24-row minimum screen
        // height + 8 lines) so scrolling and back-to-back Setext headings stay
        // covered without extra per-Setext window probes. Include whole tables
        // because column widths depend on every row, and extend past collapsed
        // `<details>` blocks and multi-line image/math spans so consecutive
        // collapsed tags cannot underfill the viewport.
        let margin = window_margin(self.height);
        let center_table = markdown::table_at(tree, focus);
        let center_image = markdown::image_at(tree, focus);
        let center_details = markdown::details_at(tree, focus, details_open);
        let mut center_start = center_table
            .start
            .min(center_image.start)
            .min(center_details.start);
        let mut center_end = center_table
            .end
            .max(center_image.end)
            .max(center_details.end);
        // Keep the full source range of an active multi-line block image in the
        // editing window even if deleting its closing delimiter drops it from
        // the Markdown tree.
        if let Some(stable) = stable_preview
            && stable.line_start <= stable.line_end
            && (stable.line_start..=stable.line_end).contains(&focus)
        {
            let max_byte = text.byte_len();
            center_start = center_start.min(stable.line_start.min(max_byte));
            center_end = center_end.max(stable.line_end.min(max_byte));
        }
        let center_first = text.line_of_byte(center_start);
        let center_last = text.line_of_byte(center_end);
        let max_line = text.line_len();
        let mut first = center_first.saturating_sub(margin);
        let mut last = (center_last + margin).min(max_line);
        // Collapsed multi-line images, `<details>` blocks, and standalone HTML
        // container lines produce fewer displayed rows than source lines.
        // Extend the window incrementally so each collapsed span is counted
        // once.
        let mut extra_above = 0usize;
        let mut extra_below = 0usize;
        let mut scanned_above = center_start;
        let mut scanned_below = center_end;
        loop {
            let start_byte = text.byte_of_line(first);
            let end_byte = line_end_byte(text, last);
            if start_byte < scanned_above {
                extra_above +=
                    markdown::extra_image_lines_ending_in(tree, text, start_byte..scanned_above);
                extra_above += markdown::extra_details_lines_ending_in(
                    tree,
                    text,
                    start_byte..scanned_above,
                    details_open,
                );
                extra_above += markdown::extra_container_lines_in(
                    tree,
                    start_byte..scanned_above,
                    details_open,
                );
                scanned_above = start_byte;
            }
            if end_byte > scanned_below {
                extra_below +=
                    markdown::extra_image_lines_starting_in(tree, text, scanned_below..end_byte);
                extra_below += markdown::extra_details_lines_starting_in(
                    tree,
                    text,
                    scanned_below..end_byte,
                    details_open,
                );
                extra_below +=
                    markdown::extra_container_lines_in(tree, scanned_below..end_byte, details_open);
                scanned_below = end_byte;
            }
            let want_first = center_first.saturating_sub(margin + extra_above);
            let want_last = (center_last + margin + extra_below).min(max_line);
            if want_first == first && want_last == last {
                break;
            }
            first = want_first;
            last = want_last;
        }
        let start = text.byte_of_line(first);
        // Exclude the last terminator so layout does not start another row
        // that could belong to a table outside the window.
        let end = line_end_byte(text, last);
        let table_start = markdown::table_at(tree, start).start;
        let image_start = markdown::image_at(tree, start).start;
        let details_start = markdown::details_at(tree, start, details_open).start;
        let mut start = if image_start < table_start {
            text.byte_of_line(text.line_of_byte(image_start))
        } else {
            table_start
        };
        if details_start < start {
            start = text.byte_of_line(text.line_of_byte(details_start));
        }
        let table_end = markdown::table_at(tree, end).end;
        let image_end = markdown::image_at(tree, end).end;
        let details_end = markdown::details_at(tree, end, details_open).end;
        let mut end = if image_end > table_end {
            let line = text.line_of_byte(image_end);
            line_end_byte(text, line).max(image_end)
        } else {
            table_end
        };
        if details_end > end {
            let line = text.line_of_byte(details_end);
            end = line_end_byte(text, line).max(details_end);
        }
        // Extend the window when it intersects an active incomplete multiline
        // block image so scrolling back upward renders its preview rows before
        // jumping into its source lines.
        if let Some(stable) = stable_preview
            && stable.line_start <= stable.line_end
        {
            let max_byte = text.byte_len();
            let s_start = stable.line_start.min(max_byte);
            let s_end = stable.line_end.min(max_byte);
            if s_start <= end && start <= s_end {
                start = start.min(text.byte_of_line(text.line_of_byte(s_start)));
                end = end.max(line_end_byte(text, text.line_of_byte(s_end)).max(s_end));
            }
        }
        Window {
            text: text.byte_slice(start..end).to_string(),
            start,
        }
    }

    #[cfg(test)]
    pub fn page<'a>(
        self,
        window: &'a Window,
        tree: &DocumentTree,
        selection: Selection,
        highlights: Highlights<'_>,
    ) -> Page<'a> {
        self.page_with_images(window, tree, selection, highlights, None)
    }

    #[cfg(test)]
    pub fn page_with_images<'a>(
        self,
        window: &'a Window,
        tree: &DocumentTree,
        selection: Selection,
        highlights: Highlights<'_>,
        images: Option<&mut ImageContext<'_>>,
    ) -> Page<'a> {
        self.page_with_state(window, tree, selection, highlights, images, None, None)
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub fn page_with_state<'a>(
        self,
        window: &'a Window,
        tree: &DocumentTree,
        selection: Selection,
        highlights: Highlights<'_>,
        images: Option<&mut ImageContext<'_>>,
        details: Option<&DetailsContext<'_>>,
        spell: Option<&mut SpellChecker>,
    ) -> Page<'a> {
        let syntax = SyntaxCache::default();
        self.page_with_theme(
            window,
            tree,
            Some(&syntax),
            selection,
            highlights,
            images,
            details,
            spell,
            &DEFAULT_THEME,
        )
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub fn page_with_theme<'a>(
        self,
        window: &'a Window,
        tree: &DocumentTree,
        syntax: Option<&SyntaxCache>,
        selection: Selection,
        highlights: Highlights<'_>,
        images: Option<&mut ImageContext<'_>>,
        details: Option<&DetailsContext<'_>>,
        spell: Option<&mut SpellChecker>,
        theme: &Theme,
    ) -> Page<'a> {
        self.page_with_margins(
            window,
            tree,
            syntax,
            selection,
            highlights,
            images,
            details,
            spell,
            theme,
            PageMargins::default(),
        )
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub fn page_with_gutter<'a>(
        self,
        window: &'a Window,
        tree: &DocumentTree,
        syntax: Option<&SyntaxCache>,
        selection: Selection,
        highlights: Highlights<'_>,
        images: Option<&mut ImageContext<'_>>,
        details: Option<&DetailsContext<'_>>,
        spell: Option<&mut SpellChecker>,
        theme: &Theme,
        gutter_width: u16,
    ) -> Page<'a> {
        self.page_with_margins(
            window,
            tree,
            syntax,
            selection,
            highlights,
            images,
            details,
            spell,
            theme,
            PageMargins {
                left: gutter_width,
                right: 0,
            },
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn page_with_margins<'a>(
        self,
        window: &'a Window,
        tree: &DocumentTree,
        syntax: Option<&SyntaxCache>,
        selection: Selection,
        highlights: Highlights<'_>,
        images: Option<&mut ImageContext<'_>>,
        details: Option<&DetailsContext<'_>>,
        spell: Option<&mut SpellChecker>,
        theme: &Theme,
        margins: PageMargins,
    ) -> Page<'a> {
        let range = window.start..window.start + window.text.len();
        rows(
            &window.text,
            selection,
            highlights,
            self,
            margins,
            tree,
            syntax,
            range,
            images,
            details,
            spell,
            theme,
        )
    }
}

#[cfg(test)]
pub fn layout<'a>(
    text: &'a str,
    selection: Selection,
    highlights: Highlights<'_>,
    width: u16,
    height: u16,
    kitty: bool,
    cache: &mut crate::markdown::SyntaxCache,
) -> Page<'a> {
    layout_with_images(
        text, selection, highlights, width, height, kitty, cache, None,
    )
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub fn layout_with_images<'a>(
    text: &'a str,
    selection: Selection,
    highlights: Highlights<'_>,
    width: u16,
    height: u16,
    kitty: bool,
    cache: &mut crate::markdown::SyntaxCache,
    mut images: Option<&mut ImageContext<'_>>,
) -> Page<'a> {
    let tree = DocumentTree::from_str(text, markdown::md_syntax_options());
    let page = rows(
        text,
        selection,
        highlights,
        View {
            width,
            height,
            kitty,
            explicit_width: kitty,
            prose: ProseMode::FullWidth,
        },
        PageMargins::default(),
        &tree,
        Some(cache),
        0..text.len(),
        images.as_deref_mut(),
        None,
        None,
        &DEFAULT_THEME,
    );
    if let Some(ctx) = images {
        let top = page.follow(0, height);
        page.prepare_visible_images(ctx.store, top, height);
    }
    page
}

pub(super) fn has_match(
    matches: &[Range<usize>],
    range: Range<usize>,
) -> bool {
    let index = matches.partition_point(|m| m.end <= range.start);
    matches.get(index).is_some_and(|m| m.start < range.end)
}

pub(super) fn is_breakable_whitespace(text: &str) -> bool {
    !text.is_empty()
        && text.chars().all(|c| {
            c.is_whitespace()
                && !c.is_control()
                && !matches!(c, '\u{00A0}' | '\u{2007}' | '\u{202F}' | '\u{FEFF}')
        })
}

pub(crate) fn printable(raw: &str) -> &str {
    // Never allow input bytes to terminate an OSC sequence or issue commands.
    match raw {
        "\t" => "    ",
        s if s.len() > 4096 || s.chars().any(char::is_control) || !(1..=7).contains(&s.width()) => {
            "?"
        }
        s => s,
    }
}

#[cfg(test)]
pub(crate) fn test_layout(
    text: &str,
    cursor: usize,
    width: u16,
    height: u16,
    kitty: bool,
) -> Page<'_> {
    let mut cache = crate::markdown::SyntaxCache::default();
    layout(
        text,
        Selection::at(cursor),
        Highlights::default(),
        width,
        height,
        kitty,
        &mut cache,
    )
}

#[cfg(test)]
pub(crate) fn test_layout_with_caps(
    text: &str,
    cursor: usize,
    width: u16,
    height: u16,
    kitty: bool,
    explicit_width: bool,
) -> Page<'_> {
    let cache = crate::markdown::SyntaxCache::default();
    let tree = DocumentTree::from_str(text, markdown::md_syntax_options());
    rows(
        text,
        Selection::at(cursor),
        Highlights::default(),
        View {
            width,
            height,
            kitty,
            explicit_width,
            prose: crate::layout::ProseMode::FullWidth,
        },
        PageMargins::default(),
        &tree,
        Some(&cache),
        0..text.len(),
        None,
        None,
        None,
        &DEFAULT_THEME,
    )
}

#[cfg(test)]
pub(crate) fn test_selected_layout(
    text: &str,
    selection: Selection,
    width: u16,
    height: u16,
    kitty: bool,
) -> Page<'_> {
    let mut cache = crate::markdown::SyntaxCache::default();
    layout(
        text,
        selection,
        Highlights::default(),
        width,
        height,
        kitty,
        &mut cache,
    )
}

#[cfg(test)]
pub(crate) fn test_preview(
    text: &str,
    cursor: usize,
) -> String {
    test_layout(text, cursor, 80, 24, true)
        .rows
        .iter()
        .map(|row| row.glyphs.iter().map(|g| g.text).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
pub(crate) fn row_texts(page: &Page<'_>) -> Vec<String> {
    page.rows
        .iter()
        .map(|row| {
            if let Some(separator) = &row.table_separator {
                separator.to_string()
            } else {
                row.glyphs.iter().map(|g| g.text).collect()
            }
        })
        .collect()
}
