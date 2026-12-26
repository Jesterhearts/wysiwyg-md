use std::collections::HashMap;
use std::ops::Range;

use ratatui::style::Color;
use ratatui::style::Modifier;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::Selection;
use crate::find::Highlights;
use crate::images::AdmitOutcome;
use crate::images::DecodeKey;
use crate::images::ImageMode;
use crate::images::ImageStore;
use crate::markdown::Index;
use crate::markdown::Link;
use crate::markdown::Preview;
use crate::markdown::Target;
use crate::markdown::Task;
use crate::markdown::Visibility;

mod details;
mod image;
mod table;

pub use details::DetailsContext;
pub use details::DetailsRow;
use details::plan_details;
pub use image::BlockImageRow;
pub use image::ImageContext;
pub use image::ImageHit;
pub use image::ImageLabelKind;
pub use image::InlineImageSpan;
pub use image::StableBlockPreview;
use image::build_inline_item;
use image::plan_images;
use image::truncate_to_width;

pub struct Glyph<'a> {
    pub text: &'a str,
    pub x: u16,
    pub offset: usize,
    pub modifiers: Modifier,
    pub foreground: Color,
    pub selected: bool,
    pub matched: bool,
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

fn row_scale(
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
    fn new(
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
                scanned_above = start_byte;
            }
            if end_byte > scanned_below {
                extra_below += index.extra_image_lines_starting_in(text, scanned_below..end_byte);
                extra_below += index.extra_details_lines_starting_in(
                    text,
                    scanned_below..end_byte,
                    details_open,
                );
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
        self.page_with_state(window, index, selection, highlights, images, None)
    }

    pub fn page_with_state<'a>(
        self,
        window: &'a Window,
        index: &Preview,
        selection: Selection,
        highlights: Highlights<'_>,
        images: Option<&mut ImageContext<'_>>,
        details: Option<&DetailsContext<'_>>,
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
        },
        &index,
        0..text.len(),
        images.as_deref_mut(),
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

#[derive(Clone, Copy, PartialEq)]
pub(super) enum BreakKind {
    None,
    // A single ASCII space is consumed when a line wraps at it so the next
    // visual row starts flush at column 0.
    Space,
    // Other breakable whitespace (such as tabs) stays visible on the row and
    // wraps immediately after it.
    Whitespace,
}

pub(super) struct PendingInlineImage {
    pub(super) cols: u16,
    pub(super) ready: Option<(u32, u32, u32)>,
    pub(super) decode_key: Option<usize>,
    pub(super) caption: String,
    pub(super) label: Option<String>,
    pub(super) kind: ImageLabelKind,
    pub(super) offset: usize,
    pub(super) selected: bool,
    pub(super) matched: bool,
}

pub(super) struct LineGlyph<'a> {
    pub(super) glyph: Glyph<'a>,
    pub(super) end_offset: usize,
    pub(super) cells: u16,
    pub(super) is_caret: bool,
    pub(super) break_kind: BreakKind,
    pub(super) inline_image: Option<PendingInlineImage>,
}

#[derive(Clone, Copy)]
enum WrapBreak {
    ConsumeSpace(usize),
    Before(usize),
}

#[derive(Clone, Copy)]
struct HiddenCaret {
    index: usize,
    closing: bool,
}

fn break_kind(
    raw: &str,
    symbol: &str,
) -> BreakKind {
    if raw == " " {
        BreakKind::Space
    } else if raw == "\t"
        || (symbol == raw
            && !raw.is_empty()
            && raw.chars().all(|c| {
                c.is_whitespace()
                    && !c.is_control()
                    && !matches!(c, '\u{00A0}' | '\u{2007}' | '\u{202F}' | '\u{FEFF}')
            }))
    {
        BreakKind::Whitespace
    } else {
        BreakKind::None
    }
}

fn break_highlight_for(
    glyph: &Glyph<'_>,
    x: u16,
) -> Option<(u16, BreakHighlight)> {
    if glyph.selected {
        Some((x, BreakHighlight::Selected))
    } else if glyph.matched {
        Some((x, BreakHighlight::Matched))
    } else {
        None
    }
}

pub(super) fn overlaps_active(
    active: Option<&Range<usize>>,
    start: usize,
    end: usize,
) -> bool {
    active.is_some_and(|m| m.start < end && start < m.end)
}

fn record_active_row(
    span: &mut Option<(usize, usize)>,
    row: usize,
) {
    match span {
        Some((first, last)) => {
            *first = (*first).min(row);
            *last = (*last).max(row);
        }
        None => *span = Some((row, row)),
    }
}

// Streams glyphs for one source line into wrapped rows while buffering at most
// a single visual row (`<= limit` cells) so long physical lines stay O(limit)
// in extra memory.
struct LineWrapper<'a> {
    pending: Vec<LineGlyph<'a>>,
    used: u16,
    has_non_ws: bool,
    last_break: Option<WrapBreak>,
    hidden_caret: Option<HiddenCaret>,
    wrap_start: Option<usize>,
    heading: Option<usize>,
    scale: u16,
}

impl<'a> LineWrapper<'a> {
    fn new(
        heading: Option<usize>,
        view: View,
    ) -> Self {
        Self {
            pending: Vec::new(),
            used: 0,
            has_non_ws: false,
            last_break: None,
            hidden_caret: None,
            wrap_start: None,
            heading,
            scale: row_scale(heading, view),
        }
    }

    fn reset(
        &mut self,
        heading: Option<usize>,
        view: View,
    ) {
        self.pending.clear();
        self.used = 0;
        self.has_non_ws = false;
        self.last_break = None;
        self.hidden_caret = None;
        self.wrap_start = None;
        self.heading = heading;
        self.scale = row_scale(heading, view);
    }

    fn push_hidden(
        &mut self,
        offset: usize,
        end_offset: usize,
        visibility: Visibility,
        is_caret: bool,
    ) {
        if visibility == Visibility::HiddenClosing {
            if let Some(last) = self.pending.last_mut()
                && last.end_offset == offset
            {
                // Keep closing delimiters attached to the preceding glyph so
                // rows ending right after it place End outside the formatted
                // span while stopping before any hidden opening delimiter for
                // the next row.
                last.end_offset = end_offset;
            } else if self.pending.is_empty() && self.wrap_start == Some(offset) {
                // Keep closing delimiters that immediately follow a consumed
                // wrap space outside the continuation row's Home target.
                self.wrap_start = Some(end_offset);
            }
        }
        if is_caret {
            self.hidden_caret = Some(HiddenCaret {
                index: self.pending.len(),
                closing: visibility == Visibility::HiddenClosing,
            });
        }
    }

    fn emit_prefix(
        &self,
        count: usize,
        view: View,
        row_index: usize,
        caret: &mut (usize, u16),
        active_match: Option<&Range<usize>>,
        active_match_rows: &mut Option<(usize, usize)>,
    ) -> Row<'a> {
        let mut row = Row::new(self.heading, view.kitty, view.width, view.height);
        row.wrap_start = self.wrap_start;
        for (idx, item) in self.pending[..count].iter().enumerate() {
            if self.hidden_caret.is_some_and(|hc| hc.index == idx) || item.is_caret {
                *caret = (row_index, row.width);
            }
            if overlaps_active(active_match, item.glyph.offset, item.end_offset) {
                record_active_row(active_match_rows, row_index);
            }
            if let Some(inline) = &item.inline_image {
                row.inline_images.push(InlineImageSpan {
                    x: row.width,
                    cols: inline.cols,
                    ready: inline.ready,
                    decode_key: inline.decode_key,
                    caption: inline.caption.clone(),
                    label: inline.label.clone(),
                    kind: inline.kind,
                    offset: inline.offset,
                    selected: inline.selected,
                    matched: inline.matched,
                });
            }
            row.glyphs.push(Glyph {
                x: row.width,
                ..item.glyph
            });
            row.width += item.cells;
        }
        row
    }

    fn hard_wrap_end(
        &self,
        next: &LineGlyph<'_>,
    ) -> usize {
        match self.pending.last() {
            Some(last) if last.glyph.offset != next.glyph.offset => last.end_offset,
            _ => next.glyph.offset,
        }
    }

    fn advance_pending(
        &mut self,
        drained: usize,
    ) {
        self.pending.drain(..drained);
        self.used = self.pending.iter().map(|g| g.cells).sum();
        self.has_non_ws = !self.pending.is_empty();
        self.last_break = None;
        self.hidden_caret = self.hidden_caret.and_then(|hc| {
            hc.index.checked_sub(drained).map(|index| HiddenCaret {
                index,
                closing: hc.closing,
            })
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn push_glyph(
        &mut self,
        item: LineGlyph<'a>,
        view: View,
        limit: u16,
        rows: &mut Vec<Row<'a>>,
        caret: &mut (usize, u16),
        active_match: Option<&Range<usize>>,
        active_match_rows: &mut Option<(usize, usize)>,
    ) {
        while item.cells > limit - self.used {
            let row_index = rows.len();
            match item.break_kind {
                // Consume a word-separating space only when a visible column
                // remains for its break highlight and caret (not at width 1).
                BreakKind::Space if self.has_non_ws && self.used < view.width => {
                    let count = self.pending.len();
                    let mut row = self.emit_prefix(
                        count,
                        view,
                        row_index,
                        caret,
                        active_match,
                        active_match_rows,
                    );
                    if self.hidden_caret.is_some_and(|hc| hc.index == count) || item.is_caret {
                        *caret = (row_index, row.width);
                    }
                    if overlaps_active(active_match, item.glyph.offset, item.end_offset) {
                        record_active_row(active_match_rows, row_index);
                    }
                    row.end = item.glyph.offset;
                    row.break_highlight = break_highlight_for(&item.glyph, row.width);
                    rows.push(row);
                    self.pending.clear();
                    self.used = 0;
                    self.has_non_ws = false;
                    self.last_break = None;
                    self.hidden_caret = None;
                    self.wrap_start = Some(item.end_offset);
                    return;
                }
                BreakKind::Space | BreakKind::Whitespace => {
                    let count = self.pending.len();
                    let mut row = self.emit_prefix(
                        count,
                        view,
                        row_index,
                        caret,
                        active_match,
                        active_match_rows,
                    );
                    if self
                        .hidden_caret
                        .is_some_and(|hc| hc.index == count && hc.closing)
                    {
                        *caret = (row_index, row.width);
                        self.hidden_caret = None;
                    }
                    row.wrapped = true;
                    row.end = self.hard_wrap_end(&item);
                    let next_start = row.end;
                    rows.push(row);
                    self.advance_pending(count);
                    self.wrap_start = Some(next_start);
                }
                BreakKind::None => match self.last_break {
                    Some(WrapBreak::ConsumeSpace(space_idx)) => {
                        let mut row = self.emit_prefix(
                            space_idx,
                            view,
                            row_index,
                            caret,
                            active_match,
                            active_match_rows,
                        );
                        let space = &self.pending[space_idx];
                        if self.hidden_caret.is_some_and(|hc| hc.index == space_idx)
                            || space.is_caret
                        {
                            *caret = (row_index, row.width);
                        }
                        if overlaps_active(active_match, space.glyph.offset, space.end_offset) {
                            record_active_row(active_match_rows, row_index);
                        }
                        row.end = space.glyph.offset;
                        row.break_highlight = break_highlight_for(&space.glyph, row.width);
                        let next_start = space.end_offset;
                        rows.push(row);
                        self.advance_pending(space_idx + 1);
                        self.wrap_start = Some(next_start);
                    }
                    Some(WrapBreak::Before(split_idx)) => {
                        let mut row = self.emit_prefix(
                            split_idx,
                            view,
                            row_index,
                            caret,
                            active_match,
                            active_match_rows,
                        );
                        if self
                            .hidden_caret
                            .is_some_and(|hc| hc.index == split_idx && hc.closing)
                        {
                            *caret = (row_index, row.width);
                            self.hidden_caret = None;
                        }
                        row.wrapped = true;
                        row.end = self.pending[split_idx - 1].end_offset;
                        let next_start = row.end;
                        rows.push(row);
                        self.advance_pending(split_idx);
                        self.wrap_start = Some(next_start);
                    }
                    None => {
                        let count = self.pending.len();
                        let mut row = self.emit_prefix(
                            count,
                            view,
                            row_index,
                            caret,
                            active_match,
                            active_match_rows,
                        );
                        if self
                            .hidden_caret
                            .is_some_and(|hc| hc.index == count && hc.closing)
                        {
                            *caret = (row_index, row.width);
                            self.hidden_caret = None;
                        }
                        row.wrapped = true;
                        row.end = self.hard_wrap_end(&item);
                        let next_start = row.end;
                        rows.push(row);
                        self.advance_pending(count);
                        self.wrap_start = Some(next_start);
                    }
                },
            }
        }
        match item.break_kind {
            BreakKind::None => self.has_non_ws = true,
            // Leading whitespace on a row is not a wrap point so indented
            // lines with a long first word do not leave a blank row above them.
            BreakKind::Space if self.has_non_ws => {
                self.last_break = Some(WrapBreak::ConsumeSpace(self.pending.len()));
            }
            BreakKind::Whitespace if self.has_non_ws => {
                self.last_break = Some(WrapBreak::Before(self.pending.len() + 1));
            }
            BreakKind::Space | BreakKind::Whitespace => {}
        }
        self.used += item.cells;
        self.pending.push(item);
    }

    fn finish(
        &self,
        view: View,
        row_index: usize,
        caret: &mut (usize, u16),
        active_match: Option<&Range<usize>>,
        active_match_rows: &mut Option<(usize, usize)>,
    ) -> Row<'a> {
        let count = self.pending.len();
        let row = self.emit_prefix(
            count,
            view,
            row_index,
            caret,
            active_match,
            active_match_rows,
        );
        if self.hidden_caret.is_some_and(|hc| hc.index == count) {
            *caret = (row_index, row.width);
        }
        row
    }
}

#[allow(clippy::too_many_arguments)]
fn rows<'a>(
    text: &'a str,
    selection: Selection,
    highlights: Highlights<'_>,
    view: View,
    index: &Index,
    window: Range<usize>,
    images: Option<&mut ImageContext<'_>>,
    details: Option<&DetailsContext<'_>>,
) -> Page<'a> {
    let cursor = selection.cursor;
    let reveal_cursor = selection.drag_reveal.unwrap_or(cursor);
    let selected = selection.range();
    let first = highlights
        .matches
        .partition_point(|r| r.end <= window.start);
    let rest = &highlights.matches[first..];
    let count = rest.partition_point(|r| r.start < window.end);
    let window_matches = &rest[..count];
    let markdown = index.formats(text, window.clone(), reveal_cursor, highlights.active);
    let formats = markdown.formats;
    let links = markdown.links;
    let tasks = markdown.tasks;
    // Keep the last column free for the insertion point at end of line.
    let limit = view.width.saturating_sub(1).max(1);
    let planned_details = plan_details(
        &markdown.details,
        &window,
        details,
        reveal_cursor,
        &selected,
        window_matches,
        highlights.active,
        limit,
    );
    let revealed_details_headers = planned_details.revealed_headers;
    let planned = plan_images(
        text,
        &window,
        &markdown.images,
        &markdown.tables,
        &planned_details.hidden_ranges,
        &formats,
        reveal_cursor,
        &selected,
        window_matches,
        highlights.active,
        view,
        limit,
        images,
    );
    let image_hits = planned.hits;
    let decode_keys = planned.decode_keys;
    let active_preview_key = planned.active_preview_key;
    let active_block_preview = planned.active_block_preview;
    let mut details_spans = planned_details.spans.into_iter().peekable();
    let mut block_images = planned.blocks.into_iter().peekable();
    let mut inline_images = planned.inlines.into_iter().peekable();
    let mut tables = markdown.tables.into_iter().peekable();
    let mut rows = Vec::new();
    let mut groups = vec![(window.start, 0)];
    let mut caret = (0, 0);
    let mut active_match_rows = None;
    let mut active_preview_rows = None;
    // During a mouse drag, highlights.active is only retained to keep
    // Markdown delimiters stationary and must not pull the viewport back to
    // the previous match.
    let follow_active = selection
        .drag_reveal
        .is_none()
        .then_some(highlights.active)
        .flatten();
    let mut line = LineWrapper::new(formats[window.start].heading, view);
    let mut block_tail: Option<Row<'a>> = None;
    let mut pending_preview: Option<(Range<usize>, usize, Vec<Row<'a>>)> = None;
    let mut input = text
        .grapheme_indices(true)
        .map(|(i, s)| (window.start + i, s))
        .peekable();
    while let Some((i, raw)) = input.next() {
        while details_spans.next_if(|span| span.range.start < i).is_some() {}
        while let Some(span) =
            details_spans.next_if(|span| span.preview_only && span.range.start == i)
        {
            rows.push(span.row);
        }
        if let Some(span) =
            details_spans.next_if(|span| !span.preview_only && span.range.start == i)
        {
            if (span.range.start..=span.range.end).contains(&cursor) {
                caret = (rows.len(), 0);
            }
            if overlaps_active(follow_active, span.range.start, span.range.end) {
                record_active_row(&mut active_match_rows, rows.len());
            }
            block_tail = Some(span.row);
            while input
                .next_if(|(offset, _)| *offset < span.range.end)
                .is_some()
            {}
            continue;
        }
        while tables.next_if(|range| range.start < i).is_some() {}
        if let Some(range) = tables.next_if(|range| range.start == i)
            && let Some(mut table) = table::reflow(
                &text[range.start - window.start..range.end - window.start],
                range.start,
                &formats,
                selection,
                window_matches,
                highlights.active,
                limit,
            )
        {
            if let Some((line_idx, x)) = table.caret {
                caret = (rows.len() + line_idx, x);
            }
            if follow_active.is_some()
                && let Some((first_row, last_row)) = table.active_rows
            {
                record_active_row(&mut active_match_rows, rows.len() + first_row);
                record_active_row(&mut active_match_rows, rows.len() + last_row);
            }
            // The regular newline or EOF path finishes the last row.
            block_tail = table.rows.pop();
            rows.extend(table.rows);
            while input.next_if(|(offset, _)| *offset < range.end).is_some() {}
            continue;
        }
        while block_images.next_if(|b| b.line_range.start < i).is_some() {}
        if let Some(mut block) = block_images.next_if(|b| b.line_range.start == i) {
            if block.revealed {
                if !block.rows.is_empty() {
                    pending_preview = Some((block.line_range, rows.len(), block.rows));
                }
            } else if !block.rows.is_empty() {
                if (block.line_range.start..=block.line_range.end).contains(&cursor) {
                    caret = (rows.len(), 0);
                }
                if overlaps_active(follow_active, block.line_range.start, block.line_range.end) {
                    record_active_row(&mut active_match_rows, rows.len());
                    record_active_row(&mut active_match_rows, rows.len() + block.rows.len() - 1);
                }
                // The regular newline or EOF path finishes the last row.
                block_tail = block.rows.pop();
                rows.extend(block.rows);
                while input
                    .next_if(|(offset, _)| *offset < block.line_range.end)
                    .is_some()
                {}
                continue;
            }
        }
        while inline_images.next_if(|img| img.range.start < i).is_some() {}
        if let Some(inline) = inline_images.next_if(|img| img.range.start == i) {
            // Keep end_offset on the full consumed grapheme boundary so
            // trailing combining marks are never split by wraps or End/Home.
            let mut consumed_end = i + raw.len();
            while let Some((offset, seg)) = input.next_if(|(offset, _)| *offset < inline.range.end)
            {
                consumed_end = offset + seg.len();
            }
            let item = build_inline_item(&inline, consumed_end, cursor, limit);
            line.push_glyph(
                item,
                view,
                limit,
                &mut rows,
                &mut caret,
                follow_active,
                &mut active_match_rows,
            );
            continue;
        }
        let format = formats[i];
        if raw.ends_with('\n') {
            let mut row = block_tail.take().unwrap_or_else(|| {
                line.finish(
                    view,
                    rows.len(),
                    &mut caret,
                    follow_active,
                    &mut active_match_rows,
                )
            });
            row.break_highlight = selected
                .contains(&i)
                .then_some((row.width, BreakHighlight::Selected));
            if cursor == i
                && row.table_end_x.is_none()
                && row.block_image.is_none()
                && row.details_row.is_none()
            {
                caret = (rows.len(), row.width);
            }
            row.end = i;
            rows.push(row);
            if pending_preview
                .as_ref()
                .is_some_and(|(range, _, _)| range.end == i)
                && let Some((range, first_row, preview_rows)) = pending_preview.take()
            {
                rows.extend(preview_rows);
                if selection.drag_reveal.is_none() && (range.start..=range.end).contains(&cursor) {
                    active_preview_rows = Some((first_row, rows.len() - 1));
                }
            }
            groups.push((i + raw.len(), rows.len()));
            line.reset(formats[i + raw.len()].heading, view);
            continue;
        }
        let end_offset = i + raw.len();
        if format.is_hidden() {
            line.push_hidden(i, end_offset, format.visibility, cursor == i);
            continue;
        }
        if format.rule {
            let cells = line.scale;
            let count = (limit.saturating_sub(line.used) / cells).max(1);
            let matched = has_match(window_matches, i..end_offset);
            for position in 0..count {
                line.push_glyph(
                    LineGlyph {
                        glyph: Glyph {
                            text: "\u{2500}",
                            x: 0,
                            offset: i,
                            modifiers: format.modifiers,
                            foreground: format.foreground,
                            selected: selected.contains(&i),
                            matched,
                        },
                        end_offset,
                        cells,
                        is_caret: cursor == i && position == 0,
                        break_kind: BreakKind::None,
                        inline_image: None,
                    },
                    view,
                    limit,
                    &mut rows,
                    &mut caret,
                    follow_active,
                    &mut active_match_rows,
                );
            }
            continue;
        }
        let number = format.list_number.map(|n| n.to_string());
        let digits = number.iter().flat_map(|s| s.bytes()).map(|b| {
            let digit = (b - b'0') as usize;
            &"0123456789"[digit..=digit]
        });
        // Each generated digit wraps like ordinary text but hits the same
        // source marker.
        let original = number
            .is_none()
            .then_some(format.replacement.unwrap_or(raw));
        let matched = has_match(window_matches, i..end_offset);
        for (position, symbol) in original.into_iter().chain(digits).enumerate() {
            let mut symbol = printable(symbol);
            let mut cells = symbol.width() as u16 * line.scale;
            if cells > limit {
                symbol = "?";
                cells = line.scale;
            }
            let break_kind = if number.is_none() && format.replacement.is_none() {
                break_kind(raw, symbol)
            } else {
                BreakKind::None
            };
            line.push_glyph(
                LineGlyph {
                    glyph: Glyph {
                        text: symbol,
                        x: 0,
                        offset: i,
                        modifiers: format.modifiers,
                        foreground: format.foreground,
                        selected: selected.contains(&i),
                        matched,
                    },
                    end_offset,
                    cells,
                    is_caret: cursor == i && position == 0,
                    break_kind,
                    inline_image: None,
                },
                view,
                limit,
                &mut rows,
                &mut caret,
                follow_active,
                &mut active_match_rows,
            );
        }
    }
    let mut row = block_tail.take().unwrap_or_else(|| {
        line.finish(
            view,
            rows.len(),
            &mut caret,
            follow_active,
            &mut active_match_rows,
        )
    });
    if cursor == window.end
        && row.table_end_x.is_none()
        && row.block_image.is_none()
        && row.details_row.is_none()
    {
        caret = (rows.len(), row.width);
    }
    row.end = window.end;
    rows.push(row);
    if let Some((range, first_row, preview_rows)) = pending_preview.take() {
        rows.extend(preview_rows);
        if selection.drag_reveal.is_none() && (range.start..=range.end).contains(&cursor) {
            active_preview_rows = Some((first_row, rows.len() - 1));
        }
    }
    Page {
        source: text,
        start: window.start,
        rows,
        caret,
        active_match_rows,
        active_preview_rows,
        revealed_details_headers,
        links,
        tasks,
        image_hits,
        decode_keys,
        active_preview_key,
        limit,
        groups,
        contains_cursor: (window.start..=window.end).contains(&cursor),
        active_block_preview,
    }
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

impl Page<'_> {
    /// Admit images into the decode cache in actual displayed-row priority:
    /// images inside `top..top+height` first, then offscreen margin images if
    /// budget remains.
    pub fn prepare_visible_images(
        &mut self,
        store: &mut ImageStore,
        top: usize,
        height: u16,
    ) {
        store.begin_admit();
        if self.decode_keys.is_empty() {
            store.end_frame();
            return;
        }
        let visible_rows: Vec<usize> = self.visible(top, height).map(|(i, _, _)| i).collect();
        let mut order = Vec::with_capacity(self.decode_keys.len());
        let mut seen = vec![false; self.decode_keys.len()];
        let mut collect_row = |row: &Row<'_>, include_labels: bool| {
            if let Some(block) = &row.block_image {
                let key = match block {
                    BlockImageRow::Slice {
                        decode_key: Some(k),
                        ..
                    } => Some(*k),
                    BlockImageRow::Label {
                        decode_key: Some(k),
                        ..
                    } if include_labels => Some(*k),
                    _ => None,
                };
                if let Some(k) = key
                    && !seen[k]
                {
                    seen[k] = true;
                    order.push(k);
                }
            }
            for inline in &row.inline_images {
                if let Some(k) = inline.decode_key
                    && !seen[k]
                {
                    seen[k] = true;
                    order.push(k);
                }
            }
        };
        // Prioritize visible image boxes (block slices and inline images)
        // before label-only rows (captions or loading labels whose image rows
        // have scrolled above the viewport).
        for &row_idx in &visible_rows {
            collect_row(&self.rows[row_idx], false);
        }
        for &row_idx in &visible_rows {
            collect_row(&self.rows[row_idx], true);
        }
        for row in &self.rows {
            collect_row(row, true);
        }

        let mut outcomes: Vec<Option<AdmitOutcome>> = vec![None; self.decode_keys.len()];
        for key_idx in order {
            outcomes[key_idx] = Some(store.admit_and_request(&self.decode_keys[key_idx]));
        }
        store.end_frame();

        let limit = self.limit;
        for row in &mut self.rows {
            match &mut row.block_image {
                Some(BlockImageRow::Slice {
                    image_id,
                    decode_key: Some(k),
                    px_w,
                    px_h,
                    stale,
                    ..
                }) => {
                    // Retained replacement slices carry the replacement's
                    // decode key only for visible-first admission priority;
                    // keep the previous working image's pixels intact until
                    // the replacement finishes decoding and is replanned.
                    if !*stale && let Some(outcome) = &outcomes[*k] {
                        match outcome {
                            AdmitOutcome::Ready {
                                id,
                                px_w: w,
                                px_h: h,
                            } => {
                                *image_id = Some(*id);
                                *px_w = *w;
                                *px_h = *h;
                            }
                            AdmitOutcome::Loading
                            | AdmitOutcome::Deferred
                            | AdmitOutcome::Failed(_) => {
                                *image_id = None;
                            }
                        }
                    }
                }
                Some(BlockImageRow::Label {
                    text,
                    caption,
                    min_width,
                    decode_key: Some(k),
                    kind,
                    ..
                }) => {
                    if let Some(outcome) = &outcomes[*k] {
                        let (t, width) = match outcome {
                            AdmitOutcome::Ready { .. } => {
                                *kind = ImageLabelKind::Caption;
                                truncate_to_width(caption, limit)
                            }
                            AdmitOutcome::Loading => {
                                *kind = ImageLabelKind::Loading;
                                truncate_to_width(&format!("Loading {caption}..."), limit)
                            }
                            AdmitOutcome::Deferred => {
                                *kind = ImageLabelKind::Plain;
                                truncate_to_width(&format!("[Image: {caption}]"), limit)
                            }
                            AdmitOutcome::Failed(reason) => {
                                *kind = ImageLabelKind::Error;
                                truncate_to_width(
                                    &format!("[Unreadable image: {caption} ({reason})]"),
                                    limit,
                                )
                            }
                        };
                        *text = t;
                        row.width = width.max(*min_width).min(limit).max(1);
                        if let Some((x, _)) = &mut row.break_highlight {
                            *x = row.width;
                        }
                    }
                }
                _ => {}
            }
            for inline in &mut row.inline_images {
                let Some(k) = inline.decode_key else {
                    continue;
                };
                let Some(outcome) = &outcomes[k] else {
                    continue;
                };
                match outcome {
                    AdmitOutcome::Ready { id, px_w, px_h } => {
                        inline.ready = Some((*id, *px_w, *px_h));
                        inline.label = None;
                        inline.kind = ImageLabelKind::Caption;
                    }
                    AdmitOutcome::Loading => {
                        inline.ready = None;
                        let (t, _) = truncate_to_width(
                            &format!("Loading {}...", inline.caption),
                            inline.cols,
                        );
                        inline.label = Some(t);
                        inline.kind = ImageLabelKind::Loading;
                    }
                    AdmitOutcome::Deferred => {
                        inline.ready = None;
                        let (t, _) =
                            truncate_to_width(&format!("[img: {}]", inline.caption), inline.cols);
                        inline.label = Some(t);
                        inline.kind = ImageLabelKind::Plain;
                    }
                    AdmitOutcome::Failed(_) => {
                        inline.ready = None;
                        let (t, _) =
                            truncate_to_width(&format!("[err: {}]", inline.caption), inline.cols);
                        inline.label = Some(t);
                        inline.kind = ImageLabelKind::Error;
                    }
                }
            }
        }
        if let Some(k) = self.active_preview_key
            && let Some(AdmitOutcome::Ready { id, px_w, px_h }) = &outcomes[k]
            && let Some(preview) = &mut self.active_block_preview
        {
            preview.image_id = Some(*id);
            preview.px_w = *px_w;
            preview.px_h = *px_h;
        }
    }

    pub fn row_above(
        &self,
        index: usize,
    ) -> Option<usize> {
        (0..index).rev().find(|&i| !self.rows[i].preview_only)
    }

    pub fn row_below(
        &self,
        index: usize,
    ) -> Option<usize> {
        (index + 1..self.rows.len()).find(|&i| !self.rows[i].preview_only)
    }

    pub fn page_jump(
        &self,
        down: bool,
        height: u16,
    ) -> (usize, u16) {
        let (row, x) = self.caret;
        // Keep one row of context unless only one row fits.
        let mut target = if down {
            self.visible(row, height)
                .last()
                .map_or(row, |(i, _, _)| i)
                .max(row + 1)
                .min(self.rows.len() - 1)
        } else {
            self.first_visible_above(row, height)
                .min(row.saturating_sub(1))
        };
        if self.rows[target].preview_only {
            target = if down {
                self.row_below(target)
                    .or_else(|| self.row_above(target))
                    .unwrap_or(row)
            } else {
                self.row_above(target)
                    .or_else(|| self.row_below(target))
                    .unwrap_or(row)
            };
        }
        (target, x)
    }

    pub fn image_at(
        &self,
        column: u16,
        (row_index, offset): (usize, usize),
    ) -> Option<&ImageHit> {
        let row = self.rows.get(row_index)?;
        if column >= row.width {
            return None;
        }
        if row.block_image.is_some() {
            let start = row.glyphs.first()?.offset;
            if offset != start {
                return None;
            }
            return self.image_hits.iter().find(|h| h.range.start == start);
        }
        if let Some(inline) = row
            .inline_images
            .iter()
            .find(|img| (img.x..img.x + img.cols).contains(&column))
        {
            if offset != inline.offset {
                return None;
            }
            return self
                .image_hits
                .iter()
                .find(|h| h.range.start == inline.offset);
        }
        self.image_hits.iter().find(|h| h.range.contains(&offset))
    }

    pub fn keeps_inline_reveal(
        &self,
        start: usize,
        cursor: usize,
    ) -> bool {
        self.image_hits.iter().any(|h| {
            h.mode == ImageMode::Inline
                && h.range.start == start
                && (h.range.start..=h.range.end).contains(&cursor)
        })
    }

    pub fn keeps_details_reveal(
        &self,
        open_tag_start: usize,
        cursor: usize,
    ) -> bool {
        self.revealed_details_headers.iter().any(|(start, range)| {
            *start == open_tag_start && (range.start..=range.end).contains(&cursor)
        })
    }

    pub fn details_header_at(
        &self,
        row_index: usize,
    ) -> Option<(usize, bool, bool)> {
        match self.rows.get(row_index)?.details_row.as_ref()? {
            DetailsRow::Header {
                open_tag_start,
                default_open,
                open,
                ..
            } => Some((*open_tag_start, *default_open, *open)),
            DetailsRow::Footer { .. } => None,
        }
    }

    pub fn anchor(
        &self,
        index: usize,
    ) -> Anchor {
        let group = self.groups.partition_point(|&(_, row)| row <= index) - 1;
        let (offset, first) = self.groups[group];
        Anchor {
            offset,
            row: index - first,
        }
    }

    pub fn resolve(
        &self,
        anchor: Anchor,
    ) -> usize {
        let group = self
            .groups
            .partition_point(|&(offset, _)| offset < anchor.offset);
        if let Some(&(offset, first)) = self.groups.get(group)
            && offset == anchor.offset
        {
            // Clamp within this group's current rows so a collapsing block
            // (for example a loading image turning into a single error row)
            // stays on the block rather than jumping into unrelated lines.
            let last = self
                .groups
                .get(group + 1)
                .map_or(self.rows.len(), |&(_, next)| next)
                .saturating_sub(1);
            return (first + anchor.row).min(last);
        }
        // When a multiline image (block or inline) collapses, its interior
        // source lines no longer start their own groups. Map an anchor from
        // one of those lines onto the collapsed image's group before clamping.
        if let Some(prev_group) = group.checked_sub(1) {
            let &(_, prev_first) = &self.groups[prev_group];
            let prev_last = self
                .groups
                .get(group)
                .map_or(self.rows.len(), |&(_, next)| next)
                .saturating_sub(1);
            let has_collapsed = self.rows[prev_first..=prev_last].iter().any(|row| {
                row.block_image.is_some()
                    || !row.inline_images.is_empty()
                    || row.details_row.is_some()
            });
            if has_collapsed && anchor.offset <= self.rows[prev_last].end {
                return (prev_first + anchor.row).min(prev_last);
            }
        }
        match self.groups.get(group) {
            Some(&(_, first)) => first,
            None => self.rows.len() - 1,
        }
    }

    pub fn caret_hint(
        &self,
        index: usize,
        column: u16,
        cursor: usize,
    ) -> CaretHint {
        let row = &self.rows[index];
        CaretHint {
            anchor: self.anchor(index),
            column,
            wrap_end: row.wrapped
                && row.end == cursor
                && (column >= row.width || row.hit(0) != row.end),
        }
    }

    fn group_rows(
        &self,
        offset: usize,
    ) -> Option<Range<usize>> {
        let group = self.groups.partition_point(|&(start, _)| start < offset);
        let &(start, first) = self.groups.get(group)?;
        if start != offset {
            return None;
        }
        let end = self
            .groups
            .get(group + 1)
            .map_or(self.rows.len(), |&(_, next)| next);
        Some(first..end)
    }

    pub fn prefer_hint(
        &mut self,
        preferred: Option<CaretHint>,
        cursor: usize,
    ) {
        let Some(hint) = preferred else {
            return;
        };
        let row = self.resolve(hint.anchor);
        if self.anchor(row) == hint.anchor {
            if self.rows[row].table_end_x.is_some() {
                self.prefer_position((row, hint.column), cursor);
                return;
            }
            if hint.wrap_end && self.rows[row].wrapped && self.rows[row].end == cursor {
                self.caret = (row, self.rows[row].width);
                return;
            }
        }
        // Revealing Markdown markers can insert earlier visual rows in the same
        // source line. When the user targeted a wrap-end boundary, find that
        // boundary within the reflowed group.
        if hint.wrap_end
            && let Some(range) = self.group_rows(hint.anchor.offset)
            && let Some(index) = range
                .into_iter()
                .find(|&i| self.rows[i].wrapped && self.rows[i].end == cursor)
        {
            self.caret = (index, self.rows[index].width);
        }
    }

    pub fn task_at(
        &self,
        column: u16,
        (row_index, offset): (usize, usize),
    ) -> Option<&Task> {
        let row = self.rows.get(row_index)?;
        if column >= row.width
            || row.preview_only
            || row.block_image.is_some()
            || row.details_row.is_some()
        {
            return None;
        }
        if !row
            .glyphs
            .iter()
            .any(|g| g.offset == offset && (g.x..g.x + g.text.width() as u16).contains(&column))
        {
            return None;
        }
        self.tasks
            .iter()
            .find(|task| !task.revealed && task.range.start == offset)
    }

    pub fn task_at_cursor(
        &self,
        cursor: usize,
    ) -> Option<&Task> {
        self.tasks
            .iter()
            .find(|task| !task.revealed && task.range.start == cursor)
    }

    pub fn link_at_cursor(
        &self,
        cursor: usize,
    ) -> Option<&Target> {
        self.links
            .iter()
            .find(|link| link.range.contains(&cursor))
            .map(|link| &link.target)
    }

    pub fn link(
        &self,
        column: u16,
        (row, offset): (usize, usize),
    ) -> Option<&Target> {
        // A click in the right margin can hit the next wrapped row's first
        // offset.
        if column >= self.rows[row].width {
            return None;
        }
        if self.rows[row].table_end_x.is_some()
            && !self.rows[row].glyphs.iter().any(|g| {
                g.offset == offset
                    && g.modifiers.contains(Modifier::UNDERLINED)
                    && (g.x..g.x + g.text.width() as u16).contains(&column)
            })
        {
            return None;
        }
        self.links
            .iter()
            .find(|link| link.range.contains(&offset))
            .map(|link| &link.target)
    }

    pub fn hit_row(
        &self,
        line: u16,
        top: usize,
        height: u16,
    ) -> Option<usize> {
        if line >= height {
            return None;
        }
        for (index, y, row) in self.visible(top, height) {
            if line < y + row.scale {
                return Some(index);
            }
        }
        None
    }

    pub fn hit(
        &self,
        column: u16,
        line: u16,
        top: usize,
        height: u16,
    ) -> Option<(usize, usize)> {
        if line >= height {
            return None;
        }
        for (index, y, row) in self.visible(top, height) {
            if line < y + row.scale {
                return Some((index, row.hit(column)));
            }
            if index + 1 == self.rows.len() {
                // Dragging into the empty area below the file selects to EOF.
                return Some((index, row.end));
            }
        }
        None
    }

    // Wrap boundaries and repeated borders can share a source offset.
    pub fn prefer_position(
        &mut self,
        (index, column): (usize, u16),
        cursor: usize,
    ) -> bool {
        let Some(row) = self.rows.get(index) else {
            return false;
        };
        if row.wrapped && row.end == cursor && column >= row.width {
            self.caret = (index, row.width);
            true
        } else if let Some(end_x) = row.table_end_x
            && row.hit(column) == cursor
        {
            if column >= row.width {
                self.caret = (index, end_x);
                return true;
            }
            let mut x = column;
            if let Some(first) = row.glyphs.first() {
                x = x.max(first.x);
            }
            if let Some(g) = row.glyphs.iter().rev().find(|g| g.x <= x)
                && x < g.x + g.text.width() as u16
            {
                x = g.x;
            }
            self.caret = (index, x);
            true
        } else {
            false
        }
    }

    pub fn visible(
        &self,
        top: usize,
        height: u16,
    ) -> impl Iterator<Item = (usize, u16, &Row<'_>)> {
        self.rows
            .iter()
            .enumerate()
            .skip(top)
            .scan(0u16, move |y, (index, row)| {
                let start = *y;
                *y = y.checked_add(row.scale)?;
                (*y <= height).then_some((index, start, row))
            })
    }

    pub fn first_visible_above(
        &self,
        bottom: usize,
        height: u16,
    ) -> usize {
        let mut start = bottom;
        let mut used = self.rows[start].scale;
        while start > 0 && self.rows[start - 1].scale <= height.saturating_sub(used) {
            start -= 1;
            used += self.rows[start].scale;
        }
        start
    }

    pub fn follow(
        &self,
        top: usize,
        height: u16,
    ) -> usize {
        let min_top = self.first_visible_above(self.caret.0, height);
        let max_top = self.caret.0;
        if let Some((first, last)) = self.active_match_rows {
            let low = self
                .first_visible_above(last, height)
                .clamp(min_top, max_top);
            let high = first.clamp(low, max_top);
            return top.clamp(low, high);
        }
        if let Some((first, last)) = self.active_preview_rows {
            let low = self
                .first_visible_above(last, height)
                .clamp(min_top, max_top);
            let high = first.clamp(low, max_top);
            return top.clamp(low, high);
        }
        top.clamp(min_top, max_top)
    }

    // While Find owns the terminal cursor, prioritize showing the active match
    // even when a short viewport cannot fit both the match rows and the caret.
    pub fn follow_match(
        &self,
        top: usize,
        height: u16,
    ) -> usize {
        if let Some((first, last)) = self.active_match_rows {
            let combined_first = first.min(self.caret.0);
            let combined_last = last.max(self.caret.0);
            let combined_min = self.first_visible_above(combined_last, height);
            if combined_min <= combined_first {
                return top.clamp(combined_min, combined_first);
            }
            let match_min = self.first_visible_above(last, height);
            return if match_min <= first {
                top.clamp(match_min, first)
            } else {
                top.clamp(first, match_min)
            };
        }
        let min_top = self.first_visible_above(self.caret.0, height);
        top.clamp(min_top, self.caret.0)
    }
}
