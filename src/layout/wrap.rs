use std::ops::Range;

use unicode_segmentation::UnicodeSegmentation;

use super::BreakHighlight;
use super::DetailsContext;
use super::Glyph;
use super::GlyphText;
use super::ImageContext;
use super::ImageLabelKind;
use super::InlineImageSpan;
use super::Page;
use super::Row;
use super::View;
use super::details::plan_details;
use super::has_match;
use super::image::build_inline_item;
use super::image::plan_images;
use super::is_breakable_whitespace;
use super::printable;
use super::row_scale;
use super::table;
use super::width::measure_glyph;
use crate::find::Highlights;
use crate::markdown::FormatText;
use crate::markdown::Index;
use crate::markdown::Visibility;
use crate::selection::Selection;
use crate::spell::SpellChecker;
use crate::spell::misspellings_in_window;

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
    pub(super) caption: Option<String>,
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
    } else if raw == "\t" || (symbol == raw && is_breakable_whitespace(raw)) {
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
        if visibility.is_closing() {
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
                closing: visibility.is_closing(),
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
pub(super) fn rows<'a>(
    text: &'a str,
    selection: Selection,
    highlights: Highlights<'_>,
    view: View,
    index: &Index,
    window: Range<usize>,
    images: Option<&mut ImageContext<'_>>,
    details: Option<&DetailsContext<'_>>,
    spell: Option<&mut SpellChecker>,
) -> Page<'a> {
    let cursor = selection.cursor;
    let reveal_cursor = selection.drag_reveal.map_or(cursor, |r| r.cursor);
    let reveal_anchor = selection.drag_reveal.map_or(selection.anchor, |r| r.anchor);
    let selected = selection.range();
    let first = highlights
        .matches
        .partition_point(|r| r.end <= window.start);
    let rest = &highlights.matches[first..];
    let count = rest.partition_point(|r| r.start < window.end);
    let window_matches = &rest[..count];
    let markdown = index.formats_for_selection(
        text,
        window.clone(),
        reveal_cursor,
        reveal_anchor,
        highlights.active,
        view.kitty,
    );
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
    let misspellings = match spell {
        Some(checker) if checker.is_enabled() => {
            if planned_details.hidden_ranges.is_empty() {
                misspellings_in_window(text, window.start, index.no_spell(), checker)
            } else {
                let merged = merge_sorted_ranges(index.no_spell(), &planned_details.hidden_ranges);
                misspellings_in_window(text, window.start, &merged, checker)
            }
        }
        _ => Vec::new(),
    };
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
    let mut hidden_lines = markdown.hidden_lines.into_iter().peekable();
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
    let mut skipped_trailing_line = false;
    let mut hard_break_matched = false;
    let mut input = text
        .grapheme_indices(true)
        .map(|(i, s)| (window.start + i, s))
        .peekable();
    while let Some((i, raw)) = input.next() {
        while hidden_lines.next_if(|r| r.start < i).is_some() {}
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
        if let Some(hidden) = hidden_lines.next_if(|r| r.start == i) {
            if hidden.start <= cursor && cursor < hidden.end {
                caret = rows.last().map_or((0, 0), |r| (rows.len() - 1, r.width));
            }
            let mut last_seg = raw;
            while let Some((_, seg)) = input.next_if(|(offset, _)| *offset < hidden.end) {
                last_seg = seg;
            }
            if last_seg.ends_with('\n') {
                if let Some(last_group) = groups.last_mut() {
                    *last_group = (hidden.end, rows.len());
                }
                line.reset(formats[hidden.end].heading, view);
            } else if input.peek().is_none() {
                skipped_trailing_line = true;
            }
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
                &misspellings,
                highlights.active,
                limit,
                view.explicit_width,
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
            if selected.contains(&i) {
                row.break_highlight = Some((row.width, BreakHighlight::Selected));
            } else if hard_break_matched && row.break_highlight.is_none() {
                row.break_highlight = Some((row.width, BreakHighlight::Matched));
            }
            hard_break_matched = false;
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
            if format.visibility == Visibility::HiddenHardBreak
                && has_match(window_matches, i..end_offset)
            {
                hard_break_matched = true;
            }
            line.push_hidden(i, end_offset, format.visibility, cursor == i);
            continue;
        }
        match format.text {
            FormatText::Rule => {
                let cells = line.scale;
                let count = (limit.saturating_sub(line.used) / cells).max(1);
                let matched = has_match(window_matches, i..end_offset);
                for position in 0..count {
                    line.push_glyph(
                        LineGlyph {
                            glyph: Glyph {
                                text: GlyphText::Borrowed("\u{2500}"),
                                x: 0,
                                width: cells,
                                explicit_width: None,
                                offset: i,
                                modifiers: format.modifiers,
                                script: None,
                                foreground: format.foreground,
                                selected: selected.contains(&i),
                                matched,
                                misspelled: false,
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
            FormatText::ListNumber(n) => {
                let number = n.to_string();
                let matched = has_match(window_matches, i..end_offset);
                // Each generated digit wraps like ordinary text but hits the
                // same source marker.
                for (position, b) in number.bytes().enumerate() {
                    let digit = (b - b'0') as usize;
                    let mut text = GlyphText::Borrowed(&"0123456789"[digit..=digit]);
                    let mut cells = line.scale;
                    if cells > limit {
                        text = GlyphText::Borrowed("?");
                        cells = line.scale;
                    }
                    line.push_glyph(
                        LineGlyph {
                            glyph: Glyph {
                                text,
                                x: 0,
                                width: cells,
                                explicit_width: None,
                                offset: i,
                                modifiers: format.modifiers,
                                script: None,
                                foreground: format.foreground,
                                selected: selected.contains(&i),
                                matched,
                                misspelled: false,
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
            _ => {}
        }
        let (glyph_offset, glyph_text, consumed_end, match_range, is_source_text) =
            match format.text {
                FormatText::Source => (
                    i,
                    GlyphText::Borrowed(printable(raw)),
                    end_offset,
                    i..end_offset,
                    true,
                ),
                FormatText::Escaped { prefix_len } => {
                    let escape_start = i.saturating_sub(usize::from(prefix_len));
                    (
                        escape_start,
                        GlyphText::Borrowed(printable(raw)),
                        end_offset,
                        escape_start..end_offset,
                        true,
                    )
                }
                FormatText::Static(s) => (
                    i,
                    GlyphText::Borrowed(printable(s)),
                    end_offset,
                    i..end_offset,
                    false,
                ),
                FormatText::Entity(entity) => {
                    let entity_end = i + usize::from(entity.source_len);
                    let mut consumed = end_offset;
                    while let Some((off, seg)) = input.next_if(|(offset, _)| *offset < entity_end) {
                        consumed = off + seg.len();
                    }
                    (
                        i,
                        GlyphText::Inline(entity.text),
                        consumed,
                        i..consumed,
                        true,
                    )
                }
                FormatText::Rule | FormatText::ListNumber(_) => unreachable!(),
            };
        let mut text = glyph_text;
        let measured = measure_glyph(text.as_str(), view.explicit_width);
        let mut explicit_width = measured.explicit_width;
        let mut cells = u16::from(measured.base_width) * line.scale;
        if cells > limit {
            text = GlyphText::Borrowed("?");
            explicit_width = None;
            cells = line.scale;
        }
        let break_kind = if is_source_text {
            let source_raw = if matches!(format.text, FormatText::Entity(_)) {
                text.as_str()
            } else {
                raw
            };
            break_kind(source_raw, text.as_str())
        } else {
            BreakKind::None
        };
        line.push_glyph(
            LineGlyph {
                glyph: Glyph {
                    text,
                    x: 0,
                    width: cells,
                    explicit_width,
                    offset: glyph_offset,
                    modifiers: format.modifiers,
                    script: is_source_text.then_some(format.script).flatten(),
                    foreground: format.foreground,
                    selected: selected.start < consumed_end && glyph_offset < selected.end,
                    matched: has_match(window_matches, match_range),
                    misspelled: is_source_text
                        && has_match(&misspellings, glyph_offset..consumed_end),
                },
                end_offset: consumed_end,
                cells,
                is_caret: cursor == glyph_offset,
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
    if skipped_trailing_line && !rows.is_empty() {
        if cursor == window.end {
            let last = rows.len() - 1;
            caret = (last, rows[last].width);
        }
        if groups.len() > 1 {
            groups.pop();
        }
    } else {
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
    }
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
        misspellings,
    }
}

fn merge_sorted_ranges(
    a: &[Range<usize>],
    b: &[Range<usize>],
) -> Vec<Range<usize>> {
    let mut all = Vec::with_capacity(a.len() + b.len());
    all.extend(a.iter().cloned());
    all.extend(b.iter().cloned());
    all.sort_unstable_by_key(|r| (r.start, r.end));
    let mut merged: Vec<Range<usize>> = Vec::with_capacity(all.len());
    for range in all {
        if range.is_empty() {
            continue;
        }
        if let Some(last) = merged.last_mut()
            && range.start <= last.end
        {
            last.end = last.end.max(range.end);
        } else {
            merged.push(range);
        }
    }
    merged
}

#[cfg(test)]
mod tests {
    use std::time::Duration;
    use std::time::Instant;

    use crossterm::event::KeyCode;
    use crossterm::event::KeyModifiers;

    use crate::document::Document;
    use crate::editor::Action;
    use crate::editor::key_action;
    use crate::layout::row_texts;
    use crate::layout::test_layout as layout;
    use crate::layout::test_selected_layout as selected_layout;
    use crate::selection::Selection;
    use crate::tabs::Tab;

    #[test]
    fn end_and_click_target_the_same_wrap_boundary() {
        use crossterm::event::Event;
        use crossterm::event::KeyEvent;
        use crossterm::event::MouseButton;
        use crossterm::event::MouseEvent;
        use crossterm::event::MouseEventKind;

        let text = "helloworld!";
        let page = layout(text, 0, 10, 20, true);
        assert_eq!(page.rows[0].hit(9), 9);
        let Action::Move(cursor) = key_action(
            KeyCode::End,
            &page,
            || text,
            Selection::default(),
            "\n",
            KeyModifiers::NONE,
        ) else {
            panic!("End should move the cursor");
        };
        assert_eq!(cursor, 9);
        let hint = page.caret_hint(0, u16::MAX, cursor);
        let mut page = layout(text, cursor, 10, 20, true);
        assert_eq!(page.caret, (1, 0));
        page.prefer_hint(Some(hint), cursor);
        assert_eq!(page.caret, (0, 9));

        // Clicking the wrapped end of a previewed scaled heading preserves that
        // side of the wrap even after releasing reveals "# " and shifts rows
        // down.
        let heading = "# abcdef\n";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("h.md".into(), Document::new(heading.into()))],
            true,
        );
        editor.tabs[0].selection = Selection::at(heading.len());
        let now = Instant::now();
        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
        ] {
            editor.send(
                Event::Mouse(MouseEvent {
                    kind,
                    column: 9,
                    row: 0,
                    modifiers: KeyModifiers::NONE,
                }),
                10,
                20,
                now,
            );
        }
        assert_eq!(editor.tabs[0].selection, Selection::at(5));
        let tab = &editor.tabs[0];
        let index = tab.document.preview(&mut editor.syntax);
        let view = crate::layout::View {
            width: 10,
            height: 19,
            kitty: true,
            explicit_width: true,
        };
        let window = view.window(&tab.document.text, index, tab.selection.cursor);
        let mut page = view.page(&window, index, tab.selection, Default::default());
        page.prefer_hint(tab.preferred_caret, tab.selection.cursor);
        assert_eq!(page.caret, (1, 9));

        // Pressing Home from that preserved wrap end targets the start of
        // "abc", not "def".
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE)),
            10,
            20,
            now,
        );
        assert_eq!(editor.tabs[0].selection, Selection::at(2));

        // Clicking the start of the second preview row ("def") instead keeps
        // the caret at the start of "def" after "# " reveals, rather than
        // snapping to the end of "abc".
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("h.md".into(), Document::new(heading.into()))],
            true,
        );
        editor.tabs[0].selection = Selection::at(heading.len());
        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
        ] {
            editor.send(
                Event::Mouse(MouseEvent {
                    kind,
                    column: 0,
                    row: 3,
                    modifiers: KeyModifiers::NONE,
                }),
                10,
                20,
                now,
            );
        }
        assert_eq!(editor.tabs[0].selection, Selection::at(5));
        let tab = &editor.tabs[0];
        let index = tab.document.preview(&mut editor.syntax);
        let view = crate::layout::View {
            width: 10,
            height: 19,
            kitty: true,
            explicit_width: true,
        };
        let window = view.window(&tab.document.text, index, tab.selection.cursor);
        let mut page = view.page(&window, index, tab.selection, Default::default());
        page.prefer_hint(tab.preferred_caret, tab.selection.cursor);
        assert_eq!(page.caret, (2, 0));
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE)),
            10,
            20,
            now,
        );
        assert_eq!(editor.tabs[0].selection, Selection::at(5));

        // Double-clicking a word that ends at a hard-wrap boundary preserves
        // wrap-end affinity so the caret stays on the selected word's row.
        let mut dbl = crate::editor::Editor::new(
            vec![Tab::new("d.md".into(), Document::new("hello!".into()))],
            false,
        );
        for (step, kind) in [
            (0, MouseEventKind::Down(MouseButton::Left)),
            (1, MouseEventKind::Up(MouseButton::Left)),
            (2, MouseEventKind::Down(MouseButton::Left)),
            (3, MouseEventKind::Up(MouseButton::Left)),
        ] {
            dbl.send(
                Event::Mouse(MouseEvent {
                    kind,
                    column: 1,
                    row: 0,
                    modifiers: KeyModifiers::NONE,
                }),
                6,
                2,
                now + Duration::from_millis(step * 50),
            );
        }
        assert_eq!(dbl.tabs[0].selection.range(), 0..5);
        let tab = &dbl.tabs[0];
        let index = tab.document.preview(&mut dbl.syntax);
        let view = crate::layout::View {
            width: 6,
            height: 1,
            kitty: false,
            explicit_width: false,
        };
        let window = view.window(&tab.document.text, index, tab.selection.cursor);
        let mut page = view.page(&window, index, tab.selection, Default::default());
        page.prefer_hint(tab.preferred_caret, tab.selection.cursor);
        assert_eq!(page.caret, (0, 5));
    }

    #[test]
    fn word_wrap_flows_whole_words_and_handles_exact_width_and_spaces() {
        assert_eq!(
            row_texts(&layout("hello world", 0, 10, 10, false)),
            ["hello", "world"]
        );
        assert_eq!(
            row_texts(&layout("the quick brown fox jumps", 0, 12, 10, false)),
            ["the quick", "brown fox", "jumps"]
        );
        // Exact limit before a space does not leave a stray leading space.
        assert_eq!(
            row_texts(&layout("hello world foo", 0, 12, 10, false)),
            ["hello world", "foo"]
        );
        // Two exact-width words do not produce a blank space-only row between
        // them.
        assert_eq!(
            row_texts(&layout("123456789 abcdefghi", 0, 10, 10, false)),
            ["123456789", "abcdefghi"]
        );
        // A trailing space at the exact line limit moves the insertion point to
        // column 0 of the next visual row.
        let trailing = layout("123456789 ", 10, 10, 10, false);
        assert_eq!(row_texts(&trailing), ["123456789", ""]);
        assert_eq!(trailing.caret, (1, 0));
        assert_eq!(layout("123456789 ", 9, 10, 10, false).caret, (0, 9));
        // Extra spaces before a wrapped word remain visible and editable.
        assert_eq!(
            row_texts(&layout("hello  world", 0, 10, 10, false)),
            ["hello ", "world"]
        );
        assert_eq!(
            row_texts(&layout("hello     world", 0, 10, 10, false)),
            ["hello    ", "world"]
        );
        assert_eq!(
            row_texts(&layout("hello      world", 0, 10, 10, false)),
            ["hello    ", " world"]
        );
    }

    #[test]
    fn word_wrap_breaks_overlong_words_tabs_and_preserves_leading_indentation() {
        assert_eq!(
            row_texts(&layout("hi supercalifragilistic", 0, 10, 10, false)),
            ["hi", "supercali", "fragilist", "ic"]
        );
        // Leading spaces do not create a blank row above an overlong first
        // word, and overflowing indentation is hard-wrapped rather than
        // consumed.
        assert_eq!(
            row_texts(&layout("    abcdefghij", 0, 11, 10, false)),
            ["    abcdef", "ghij"]
        );
        assert_eq!(row_texts(&layout("    x", 0, 5, 10, false)), ["    ", "x"]);
        assert_eq!(
            row_texts(&layout("     x", 0, 5, 10, false)),
            ["    ", " x"]
        );
        assert_eq!(
            row_texts(&layout("  hello world", 0, 11, 10, false)),
            ["  hello", "world"]
        );
        assert_eq!(
            row_texts(&layout("\thello world", 0, 12, 10, false)),
            ["    hello", "world"]
        );
        assert_eq!(
            row_texts(&layout("hello\tworld", 0, 12, 10, false)),
            ["hello    ", "world"]
        );
        assert_eq!(
            row_texts(&layout("hello\tworld", 0, 9, 10, false)),
            ["hello", "    worl", "d"]
        );
        // Non-breaking space keeps words together.
        assert_eq!(
            row_texts(&layout("a hello\u{00A0}world", 0, 13, 10, false)),
            ["a", "hello\u{00A0}world"]
        );
        // Wide CJK characters flow as a word and fall back to grapheme breaks.
        assert_eq!(
            row_texts(&layout("a 界界界", 0, 6, 10, false)),
            ["a", "界界", "界"]
        );
        // Tiny widths never panic, keep every glyph within the line budget, and
        // retain wrap spaces as visible glyphs at width 1 where no break column
        // fits on screen.
        for width in 0..=4 {
            let page = layout("a b\t界 hello", 0, width, 10, false);
            let limit = width.saturating_sub(1).max(1);
            for row in &page.rows {
                for g in &row.glyphs {
                    assert!(g.x < limit, "glyph out of bounds at width {width}");
                }
            }
        }
        let width_one = layout("a b", 1, 1, 10, false);
        assert_eq!(row_texts(&width_one), ["a", " ", "b"]);
        assert_eq!(width_one.caret, (1, 0));
        assert_eq!(width_one.rows[1].hit(0), 1);
        assert_eq!(width_one.rows[0].break_highlight, None);
    }

    #[test]
    fn word_wrap_keeps_inline_markdown_list_numbers_and_scaled_headings_intact() {
        // Hidden delimiters inside a word do not split it.
        assert_eq!(
            row_texts(&layout("aa foo**bar** baz", 0, 10, 10, false)),
            ["aa foobar", "baz"]
        );
        // Hidden opening delimiters stay attached to the wrapped word, and
        // Shift+Home at the wrapped row start does not jump forward over "**".
        let before_bold = layout("hello **world**", 6, 10, 10, false);
        assert_eq!(row_texts(&before_bold), ["hello", "world"]);
        assert_eq!(before_bold.rows[0].hit(u16::MAX), 5);
        assert_eq!(before_bold.caret, (1, 0));
        assert_eq!(layout("hello **world**", 5, 10, 10, false).caret, (0, 5));
        let Action::Move(home_offset) = key_action(
            KeyCode::Home,
            &before_bold,
            || "hello **world**",
            Selection::at(6),
            "\n",
            KeyModifiers::SHIFT,
        ) else {
            panic!("Shift+Home should move cursor");
        };
        assert_eq!(home_offset, 6);

        // Closing delimiters before a wrapped space keep End after the bold
        // span.
        let after_bold = layout("**hello** world", 15, 10, 10, false);
        assert_eq!(row_texts(&after_bold), ["hello", "world"]);
        assert_eq!(after_bold.rows[0].hit(u16::MAX), 9);

        // A closing delimiter right after an overflowing consumed wrap space
        // stays outside the continuation row's Home target.
        let code_space = layout("`abc `def", 6, 4, 10, false);
        assert_eq!(row_texts(&code_space), ["abc", "def"]);
        let Action::Move(code_home) = key_action(
            KeyCode::Home,
            &code_space,
            || "`abc `def",
            Selection::at(6),
            "\n",
            KeyModifiers::SHIFT,
        ) else {
            panic!("Shift+Home should move cursor");
        };
        assert_eq!(code_home, 6);

        // Tab wrap before hidden opening delimiters places End before the
        // markers.
        let tab_bold = layout("hello\t**world**", 0, 12, 10, false);
        assert_eq!(row_texts(&tab_bold), ["hello    ", "world"]);
        assert_eq!(tab_bold.rows[0].hit(u16::MAX), 6);
        let mut tab_end = layout("hello\t**world**", 6, 12, 10, false);
        assert_eq!(tab_end.caret, (1, 0));
        tab_end.prefer_position((0, u16::MAX), 6);
        assert_eq!(tab_end.caret, (0, 9));

        // Tab wrap before hidden closing delimiters places End outside the
        // span.
        let tab_code = layout("`abc\t`def", 0, 8, 10, false);
        assert_eq!(row_texts(&tab_code), ["abc    ", "def"]);
        assert_eq!(tab_code.rows[0].hit(u16::MAX), 6);
        let after_tab_code = layout("`abc\t`def", 6, 8, 10, false);
        assert_eq!(row_texts(&after_tab_code), ["abc    ", "def"]);

        // Adjacent closing and opening delimiters after a tab split between
        // them.
        let tab_both = layout("`abc\t`**def**", 0, 8, 10, false);
        assert_eq!(row_texts(&tab_both), ["abc    ", "def"]);
        assert_eq!(tab_both.rows[0].hit(u16::MAX), 6);
        assert_eq!(
            row_texts(&layout("`abc\t`**def**", 6, 8, 10, false)),
            ["abc    ", "def"]
        );

        // Nested closing delimiters after a tab stay on the first row.
        let tab_nested = layout("**`abc\t`**.def", 0, 8, 10, false);
        assert_eq!(row_texts(&tab_nested), ["abc    ", ".def"]);
        assert_eq!(tab_nested.rows[0].hit(u16::MAX), 10);

        // Renumbered ordered lists wrap cleanly at word boundaries.
        assert_eq!(
            row_texts(&layout("9. a\n1. alpha beta", 0, 10, 10, false)),
            ["9. a", "10. alpha", "beta"]
        );

        // Hard-wrap before hidden opening markers preserves the wrap-end
        // boundary across delimiter hide/reveal (e.g. clicking col 3 inside
        // `abc**def**`).
        let hard_bold = "abc**def**";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("b.md".into(), Document::new(hard_bold.into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(6);
        let now = Instant::now();
        for kind in [
            crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            crossterm::event::MouseEventKind::Up(crossterm::event::MouseButton::Left),
        ] {
            editor.send(
                crossterm::event::Event::Mouse(crossterm::event::MouseEvent {
                    kind,
                    column: 3,
                    row: 0,
                    modifiers: KeyModifiers::NONE,
                }),
                4,
                10,
                now,
            );
        }
        assert_eq!(editor.tabs[0].selection, Selection::at(3));
        editor.send(
            crossterm::event::Event::Key(crossterm::event::KeyEvent::new(
                KeyCode::Home,
                KeyModifiers::NONE,
            )),
            4,
            10,
            now,
        );
        assert_eq!(editor.tabs[0].selection, Selection::at(0));

        // Scaled headings wrap whole words both hidden and revealed.
        let hidden_heading = layout("# Hello world\n", 14, 20, 10, true);
        assert_eq!(row_texts(&hidden_heading), ["Hello", "world", ""]);
        assert_eq!(hidden_heading.rows[0].scale, 3);
        assert_eq!(hidden_heading.rows[1].scale, 3);
        let revealed_heading = layout("# Hello world", 0, 20, 10, true);
        assert_eq!(row_texts(&revealed_heading), ["#", "Hello", "world"]);
    }

    #[test]
    fn word_wrap_navigation_selection_and_find_highlight_consumed_spaces() {
        use crate::render::Screen;
        use crate::style::AnsiColor;

        let text = "hello world";
        let page = layout(text, 0, 10, 10, false);
        let Action::Move(end) = key_action(
            KeyCode::End,
            &page,
            || text,
            Selection::at(0),
            "\n",
            KeyModifiers::NONE,
        ) else {
            panic!("End should move cursor");
        };
        assert_eq!(end, 5);
        assert_eq!(page.hit(8, 0, 0, 10), Some((0, 5)));
        let at_end = layout(text, 5, 10, 10, false);
        assert_eq!(at_end.caret, (0, 5));
        let Action::Move(next) = key_action(
            KeyCode::Right,
            &at_end,
            || text,
            Selection::at(5),
            "\n",
            KeyModifiers::NONE,
        ) else {
            panic!("Right should cross the consumed wrap space");
        };
        assert_eq!(next, 6);
        let on_second = layout(text, 6, 10, 10, false);
        assert_eq!(on_second.caret, (1, 0));
        let Action::Move(prev) = key_action(
            KeyCode::Left,
            &on_second,
            || text,
            Selection::at(6),
            "\n",
            KeyModifiers::NONE,
        ) else {
            panic!("Left should return before the consumed wrap space");
        };
        assert_eq!(prev, 5);
        assert_eq!(on_second.rows[1].hit(0), 6);

        // Selecting across the wrapped space highlights the break cell in blue.
        let selected = selected_layout(
            text,
            Selection {
                anchor: 0,
                cursor: text.len(),
                drag_reveal: None,
            },
            10,
            4,
            false,
        );
        let mut buf = Screen::new(10, 5);
        crate::render::body(
            &mut buf,
            &selected,
            0,
            4,
            &crate::render::Footer::Status(""),
            &Default::default(),
        );
        assert_eq!(
            buf[(5, 0)].style.get_bg_color(),
            Some(AnsiColor::Blue.into())
        );

        // Ctrl-F for " " highlights a consumed wrap space in blue when active
        // and yellow when inactive.
        let multi = "hello world foo";
        let rope = crop::Rope::from(multi);
        let mut find = crate::find::Find::default();
        find.open(&rope, Selection::at(0), None);
        let crate::find::FindOutcome::Jump(first) = find.paste(" ", &rope) else {
            panic!("expected first space match");
        };
        assert_eq!(first, 5..6);
        let page = crate::layout::layout(
            multi,
            Selection {
                anchor: first.start,
                cursor: first.end,
                drag_reveal: None,
            },
            find.highlights(),
            10,
            4,
            false,
            &mut Default::default(),
        );
        let mut buf = Screen::new(10, 5);
        crate::render::body(
            &mut buf,
            &page,
            0,
            4,
            &crate::render::Footer::Status(""),
            &Default::default(),
        );
        assert_eq!(
            buf[(5, 0)].style.get_bg_color(),
            Some(AnsiColor::Blue.into())
        );
        assert_eq!(
            buf[(5, 1)].style.get_bg_color(),
            Some(AnsiColor::Yellow.into())
        );

        let crate::find::FindKey::Handled(crate::find::FindOutcome::Jump(second)) = find
            .handle_key(
                crossterm::event::KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
                &rope,
            )
        else {
            panic!("expected second space match");
        };
        assert_eq!(second, 11..12);
        let page = crate::layout::layout(
            multi,
            Selection {
                anchor: second.start,
                cursor: second.end,
                drag_reveal: None,
            },
            find.highlights(),
            10,
            4,
            false,
            &mut Default::default(),
        );
        let mut buf = Screen::new(10, 5);
        crate::render::body(
            &mut buf,
            &page,
            0,
            4,
            &crate::render::Footer::Status(""),
            &Default::default(),
        );
        assert_eq!(
            buf[(5, 0)].style.get_bg_color(),
            Some(AnsiColor::Yellow.into())
        );
        assert_eq!(
            buf[(5, 1)].style.get_bg_color(),
            Some(AnsiColor::Blue.into())
        );
    }

    #[test]
    fn word_wrap_windowed_scrolling_matches_full_layout_on_wrapped_paragraphs() {
        let text = format!(
            "# Heading words\n\n{}123456789 abcdefghi\n\n{}",
            "The quick brown **fox** jumps over the lazy dog.\n".repeat(12),
            "hello\tworld supercalifragilistic end\n".repeat(8)
        );
        let view = crate::layout::View {
            width: 10,
            height: 5,
            kitty: true,
            explicit_width: true,
        };
        let index = crate::markdown::Preview::new(&text, &mut Default::default());
        let full = layout(&text, 0, view.width, view.height, true);
        let rope = crop::Rope::from(text.as_str());
        for i in (0..full.rows.len()).step_by(2) {
            let anchor = full.anchor(i);
            let window = view.window(&rope, &index, anchor.offset);
            let page = view.page(&window, &index, Selection::default(), Default::default());
            let top = page.resolve(anchor);
            assert_eq!(page.anchor(top), anchor);
            let visible = |p: &crate::layout::Page, start| {
                p.visible(start, view.height)
                    .map(|(_, y, row)| {
                        (
                            y,
                            row.scale,
                            row.hit(0),
                            row.hit(u16::MAX),
                            row.break_highlight,
                            row.glyphs
                                .iter()
                                .map(|g| (g.offset, g.x, g.text.as_str().to_owned()))
                                .collect::<Vec<_>>(),
                        )
                    })
                    .collect::<Vec<_>>()
            };
            assert_eq!(visible(&page, top), visible(&full, i), "row {i}");
        }
    }

    #[test]
    fn word_wrap_backward_find_scrolls_consumed_space_match_into_view() {
        use crossterm::event::Event;
        use crossterm::event::KeyEvent;

        use crate::render::Screen;
        use crate::style::AnsiColor;

        let text = format!("hello world\n{}tail\n", "line\n".repeat(20));
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("note.md".into(), Document::new(text.clone()))],
            false,
        );
        let now = Instant::now();
        // Move to EOF so the viewport scrolls far below row 0.
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::End, KeyModifiers::CONTROL)),
            10,
            6,
            now,
        );
        // Open Find and search for " " which wraps backward to byte 5..6 on row
        // 0.
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL)),
            10,
            6,
            now,
        );
        editor.send(Event::Paste(" ".into()), 10, 6, now);
        assert_eq!(editor.tabs[0].selection.range(), 5..6);

        let tab = &mut editor.tabs[0];
        let view = crate::layout::View {
            width: 10,
            height: 5,
            kitty: false,
            explicit_width: false,
        };
        let index = tab.document.preview(&mut editor.syntax);
        let window = view.window(&tab.document.text, index, tab.selection.cursor);
        let page = view.page(
            &window,
            index,
            tab.selection,
            crate::editor::active_highlights(&editor.find, tab),
        );
        let top = page.follow(page.resolve(tab.top), view.height);
        assert_eq!(top, 0);

        let mut buf = Screen::new(10, 6);
        let find_bar = crate::render::FindBar::new(&editor.find.view(), 10, 2);
        crate::render::body(
            &mut buf,
            &page,
            top,
            view.height,
            &crate::render::Footer::Find(&find_bar),
            &Default::default(),
        );
        assert_eq!(
            buf[(5, 0)].style.get_bg_color(),
            Some(AnsiColor::Blue.into())
        );

        // Short views that fit only one row still prioritize the active
        // consumed space match while Find owns the terminal cursor.
        assert_eq!(page.follow_match(1, 1), 0);
        let scaled_text = "# Hello world\nnext\n";
        let scaled_rope = crop::Rope::from(scaled_text);
        let mut scaled_find = crate::find::Find::default();
        scaled_find.open(&scaled_rope, Selection::at(scaled_text.len()), None);
        let crate::find::FindOutcome::Jump(space) = scaled_find.paste(" ", &scaled_rope) else {
            panic!("expected space in scaled heading");
        };
        let scaled_page = crate::layout::layout(
            scaled_text,
            Selection {
                anchor: space.start,
                cursor: space.end,
                drag_reveal: None,
            },
            scaled_find.highlights(),
            20,
            4,
            true,
            &mut Default::default(),
        );
        assert_eq!(scaled_page.follow_match(2, 4), 0);

        // Multi-row match that fits in the viewport scrolls all matched rows
        // into view even when the caret sits on a following row.
        let multi_text = "go\nhello world foo";
        let multi_rope = crop::Rope::from(multi_text);
        let mut multi_find = crate::find::Find::default();
        multi_find.open(&multi_rope, Selection::at(0), None);
        let crate::find::FindOutcome::Jump(span) = multi_find.paste(" world ", &multi_rope) else {
            panic!("expected ' world ' match");
        };
        let multi_page = crate::layout::layout(
            multi_text,
            Selection {
                anchor: span.start,
                cursor: span.end,
                drag_reveal: None,
            },
            multi_find.highlights(),
            10,
            2,
            false,
            &mut Default::default(),
        );
        assert_eq!(multi_page.follow_match(0, 2), 1);

        // Repeated table borders do not pull follow_match away from matched
        // cell text on a later wrapped row.
        let table_text = "|a|\n|---|\n|abcdefghijklneedle|";
        let table_rope = crop::Rope::from(table_text);
        let mut table_find = crate::find::Find::default();
        table_find.open(&table_rope, Selection::at(0), None);
        let crate::find::FindOutcome::Jump(needle) = table_find.paste("needle|", &table_rope)
        else {
            panic!("expected needle| match");
        };
        let table_page = crate::layout::layout(
            table_text,
            Selection {
                anchor: needle.start,
                cursor: needle.end,
                drag_reveal: None,
            },
            table_find.highlights(),
            9,
            2,
            false,
            &mut Default::default(),
        );
        let top = table_page.follow_match(0, 2);
        assert!(
            table_page
                .visible(top, 2)
                .any(|(_, _, row)| row.glyphs.iter().any(|g| g.text == "n" && g.selected)),
            "expected matched cell text to be visible from top={top}"
        );

        // Multi-column table match below the caret scrolls to show the matched
        // cell text rather than only a repeated pipe border on the caret's row.
        let multi_col = "|a|b|\n|---|---|\n|abcdefghijklneedle|x|";
        let multi_col_rope = crop::Rope::from(multi_col);
        let mut multi_col_find = crate::find::Find::default();
        multi_col_find.open(&multi_col_rope, Selection::at(0), None);
        let crate::find::FindOutcome::Jump(needle_col) =
            multi_col_find.paste("needle|", &multi_col_rope)
        else {
            panic!("expected needle| match in multi-column table");
        };
        let multi_col_page = crate::layout::layout(
            multi_col,
            Selection {
                anchor: needle_col.start,
                cursor: needle_col.end,
                drag_reveal: None,
            },
            multi_col_find.highlights(),
            12,
            2,
            false,
            &mut Default::default(),
        );
        let top = multi_col_page.follow_match(0, 2);
        assert!(
            multi_col_page
                .visible(top, 2)
                .any(|(_, _, row)| row.glyphs.iter().any(|g| g.text == "n" && g.selected)),
            "expected matched cell text to be visible from top={top}"
        );

        // Navigating inside the Find query in a 1-row body and then pressing
        // Esc restores caret visibility, while manual scrolling stays respected
        // even after opening an empty Find bar and pressing Esc.
        let mut short_editor = crate::editor::Editor::new(
            vec![Tab::new("s.md".into(), Document::new("hello world".into()))],
            false,
        );
        short_editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL)),
            10,
            2,
            now,
        );
        short_editor.send(Event::Paste(" ".into()), 10, 2, now);
        short_editor.send(
            Event::Key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE)),
            10,
            2,
            now,
        );
        assert!(!short_editor.follow);
        short_editor.send(
            Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            10,
            2,
            now,
        );
        assert!(short_editor.follow);

        let scrolled_text = "line\n".repeat(12);
        let mut scrolled_editor = crate::editor::Editor::new(
            vec![Tab::new("sc.md".into(), Document::new(scrolled_text))],
            false,
        );
        scrolled_editor.send(
            Event::Mouse(crossterm::event::MouseEvent {
                kind: crossterm::event::MouseEventKind::ScrollDown,
                column: 0,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
            20,
            6,
            now,
        );
        assert!(!scrolled_editor.follow);
        let scrolled_top = scrolled_editor.tabs[0].top;
        scrolled_editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL)),
            20,
            6,
            now,
        );
        scrolled_editor.send(
            Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            20,
            6,
            now,
        );
        assert!(!scrolled_editor.follow);
        assert_eq!(scrolled_editor.tabs[0].top, scrolled_top);
    }

    #[test]
    fn word_wrap_handles_long_single_line_paragraphs() {
        let paragraph = "alpha beta gamma ".repeat(4000);
        let page = layout(&paragraph, paragraph.len(), 40, 20, false);
        assert!(page.rows.len() > 1000);
        for row in &page.rows {
            assert!(row.glyphs.iter().all(|g| g.x < 39));
            let line: String = row.glyphs.iter().map(|g| g.text).collect();
            for word in line.split_whitespace() {
                assert!(
                    matches!(word, "alpha" | "beta" | "gamma"),
                    "word was split unexpectedly: {word:?} in {line:?}"
                );
            }
        }
    }

    #[test]
    fn explicit_width_em_dash_layout_hits_wraps_and_falls_back_when_narrow() {
        let text = "a\u{2014}b";
        let dash = text.find('\u{2014}').unwrap();
        let b = text.find('b').unwrap();

        // Foot-like capabilities: explicit_width enabled, heading scaling off.
        let wide = crate::layout::test_layout_with_caps(text, 0, 20, 5, false, true);
        let row = &wide.rows[0];
        assert_eq!(row.glyphs.len(), 3);
        assert_eq!((row.glyphs[0].x, row.glyphs[0].width), (0, 1));
        assert_eq!(
            (
                row.glyphs[1].x,
                row.glyphs[1].width,
                row.glyphs[1].explicit_width
            ),
            (1, 2, Some(2))
        );
        assert_eq!((row.glyphs[2].x, row.glyphs[2].width), (3, 1));
        assert_eq!(row.width, 4);
        assert_eq!(row.hit(0), 0);
        assert_eq!(row.hit(1), dash);
        assert_eq!(row.hit(2), dash);
        assert_eq!(row.hit(3), b);
        assert_eq!(
            crate::layout::test_layout_with_caps(text, b, 20, 5, false, true).caret,
            (0, 3)
        );

        // Plain mode keeps 1-cell layout and no explicit width override.
        let plain = crate::layout::test_layout_with_caps(text, b, 20, 5, false, false);
        assert_eq!(
            (
                plain.rows[0].glyphs[1].x,
                plain.rows[0].glyphs[1].width,
                plain.rows[0].glyphs[1].explicit_width
            ),
            (1, 1, None)
        );
        assert_eq!(plain.caret, (0, 2));

        // Wrapping respects the 2-cell width of the em-dash (limit = 3 fits
        // "a" + em-dash = 3 cols, pushing "b" to row 1).
        let wrapped = crate::layout::test_layout_with_caps(text, 0, 4, 5, false, true);
        assert_eq!(row_texts(&wrapped), ["a\u{2014}", "b"]);

        // Narrow viewport (width = 2 -> limit = 1) cannot fit a 2-cell glyph,
        // so it falls back to "?" with explicit_width cleared.
        let narrow = crate::layout::test_layout_with_caps(text, 0, 2, 5, false, true);
        assert_eq!(row_texts(&narrow), ["a", "?", "b"]);
        assert_eq!(narrow.rows[1].glyphs[0].width, 1);
        assert_eq!(narrow.rows[1].glyphs[0].explicit_width, None);
    }
}
