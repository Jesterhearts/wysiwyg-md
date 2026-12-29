use std::collections::HashMap;
use std::fmt;
use std::ops::Deref;
use std::ops::Range;

use unicode_width::UnicodeWidthStr;

use crate::find::Highlights;
use crate::images::DecodeKey;
use crate::markdown::DecodedText;
use crate::markdown::Link;
use crate::markdown::Preview;
use crate::markdown::Script;
use crate::markdown::Task;
use crate::selection::Selection;
use crate::spell::SpellChecker;
use crate::style::Color;
use crate::style::Effects;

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
    pub modifiers: Effects,
    pub script: Option<Script>,
    pub foreground: Option<Color>,
    pub selected: bool,
    pub matched: bool,
    pub misspelled: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum BreakHighlight {
    Selected,
    Matched,
}

pub struct Row<'a> {
    pub glyphs: Vec<Glyph<'a>>,
    pub scale: u16,
    pub heading: Option<usize>,
    // Source offset where a continuation row begins (may precede the first
    // visible glyph when hidden opening delimiters start the wrapped word).
    wrap_start: Option<usize>,
    pub(super) end: usize,
    pub(super) width: u16,
    wrapped: bool,
    // On a wrapped table line the insertion point can precede the border.
    table_end_x: Option<u16>,
    pub break_highlight: Option<(u16, BreakHighlight)>,
    pub block_image: Option<BlockImageRow>,
    pub details_row: Option<DetailsRow>,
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
    if view.kitty && view.width > scale * 2 && view.height >= scale {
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
            },
        );
        Self {
            glyphs: Vec::new(),
            scale,
            heading,
            wrap_start: None,
            end: 0,
            width: 0,
            wrapped: false,
            table_end_x: None,
            break_highlight: None,
            block_image: None,
            details_row: None,
            inline_images: Vec::new(),
            preview_only: false,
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
        if column >= self.width {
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
}

pub struct Page<'a> {
    pub source: &'a str,
    pub start: usize,
    links: Vec<Link>,
    tasks: Vec<Task>,
    image_hits: Vec<ImageHit>,
    decode_keys: Vec<DecodeKey>,
    active_preview_key: Option<usize>,
    limit: u16,
    pub rows: Vec<Row<'a>>,
    pub caret: (usize, u16),
    active_match_rows: Option<(usize, usize)>,
    active_preview_rows: Option<(usize, usize)>,
    revealed_details_headers: Vec<(usize, Range<usize>)>,
    groups: Vec<(usize, usize)>,
    pub contains_cursor: bool,
    pub active_block_preview: Option<StableBlockPreview>,
    pub misspellings: Vec<Range<usize>>,
}

// A line or reflowed table can occupy several rows. Local row numbers
// change as the window moves, so remember the source and row within it.
#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub struct Anchor {
    pub offset: usize,
    row: usize,
}

impl Anchor {
    #[cfg(test)]
    pub fn at_offset(offset: usize) -> Self {
        Self { offset, row: 0 }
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

impl View {
    #[cfg(test)]
    pub fn window(
        self,
        text: &crop::Rope,
        index: &Preview,
        focus: usize,
    ) -> Window {
        let empty = HashMap::new();
        self.window_with_state(text, index, focus, None, &empty)
    }

    #[cfg(test)]
    pub fn window_with_stable(
        self,
        text: &crop::Rope,
        index: &Preview,
        focus: usize,
        stable_preview: Option<&StableBlockPreview>,
    ) -> Window {
        let empty = HashMap::new();
        self.window_with_state(text, index, focus, stable_preview, &empty)
    }

    pub fn window_with_state(
        self,
        text: &crop::Rope,
        index: &Preview,
        focus: usize,
        stable_preview: Option<&StableBlockPreview>,
        details_open: &HashMap<usize, bool>,
    ) -> Window {
        // Leave space on both sides for a wheel step and vertical movement.
        // Include whole tables because column widths depend on every row.
        let margin = usize::from(self.height) + 4;
        let center_table = index.table_at(focus);
        let center_image = index.image_at(focus);
        let center_details = index.details_at(focus, details_open);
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
        // the Markdown index.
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
        // Collapsed multi-line images and details blocks produce fewer
        // displayed rows than source lines. Extend the window incrementally so
        // each collapsed block is counted once.
        let mut extra_above = 0usize;
        let mut extra_below = 0usize;
        let mut scanned_above = center_start;
        let mut scanned_below = center_end;
        let count_setext = row_scale(Some(1), self) == 1 || row_scale(Some(2), self) == 1;
        loop {
            let start_byte = text.byte_of_line(first);
            let end_byte = line_end_byte(text, last);
            if start_byte < scanned_above {
                extra_above += index.extra_image_lines_ending_in(text, start_byte..scanned_above);
                extra_above += index.extra_details_lines_ending_in(
                    text,
                    start_byte..scanned_above,
                    details_open,
                );
                if count_setext {
                    extra_above +=
                        index.extra_setext_lines_in(start_byte..scanned_above, details_open);
                }
                scanned_above = start_byte;
            }
            if end_byte > scanned_below {
                extra_below += index.extra_image_lines_starting_in(text, scanned_below..end_byte);
                extra_below += index.extra_details_lines_starting_in(
                    text,
                    scanned_below..end_byte,
                    details_open,
                );
                if count_setext {
                    extra_below +=
                        index.extra_setext_lines_in(scanned_below..end_byte, details_open);
                }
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
        let table_start = index.table_at(start).start;
        let image_start = index.image_at(start).start;
        let details_start = index.details_at(start, details_open).start;
        let mut start = if image_start < table_start {
            text.byte_of_line(text.line_of_byte(image_start))
        } else {
            table_start
        };
        if details_start < start {
            start = text.byte_of_line(text.line_of_byte(details_start));
        }
        let table_end = index.table_at(end).end;
        let image_end = index.image_at(end).end;
        let details_end = index.details_at(end, details_open).end;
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
        index: &Preview,
        selection: Selection,
        highlights: Highlights<'_>,
    ) -> Page<'a> {
        self.page_with_images(window, index, selection, highlights, None)
    }

    #[cfg(test)]
    pub fn page_with_images<'a>(
        self,
        window: &'a Window,
        index: &Preview,
        selection: Selection,
        highlights: Highlights<'_>,
        images: Option<&mut ImageContext<'_>>,
    ) -> Page<'a> {
        self.page_with_state(window, index, selection, highlights, images, None, None)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn page_with_state<'a>(
        self,
        window: &'a Window,
        index: &Preview,
        selection: Selection,
        highlights: Highlights<'_>,
        images: Option<&mut ImageContext<'_>>,
        details: Option<&DetailsContext<'_>>,
        spell: Option<&mut SpellChecker>,
    ) -> Page<'a> {
        let range = window.start..window.start + window.text.len();
        rows(
            &window.text,
            selection,
            highlights,
            self,
            &index.window(range.clone()),
            range,
            images,
            details,
            spell,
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
    let index = crate::markdown::parse(text, cache);
    let mut page = rows(
        text,
        selection,
        highlights,
        View {
            width,
            height,
            kitty,
            explicit_width: kitty,
        },
        &index,
        0..text.len(),
        images.as_deref_mut(),
        None,
        None,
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
    let mut cache = crate::markdown::SyntaxCache::default();
    let index = crate::markdown::parse(text, &mut cache);
    rows(
        text,
        Selection::at(cursor),
        Highlights::default(),
        View {
            width,
            height,
            kitty,
            explicit_width,
        },
        &index,
        0..text.len(),
        None,
        None,
        None,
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
        .map(|row| row.glyphs.iter().map(|g| g.text).collect())
        .collect()
}
