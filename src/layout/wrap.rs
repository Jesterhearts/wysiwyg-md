use std::ops::Range;

use md_syntax::DocumentTree;

use super::BreakHighlight;
use super::ColumnLayout;
use super::DetailsContext;
use super::Glyph;
use super::GlyphText;
use super::HiddenContainerStop;
use super::ImageContext;
use super::ImageLabelKind;
use super::InlineImageSpan;
use super::Page;
use super::PageMargins;
use super::ProseMode;
use super::Row;
use super::View;
use super::blocks::InlineItem;
use super::blocks::LayoutBlock;
use super::blocks::LineTokenizer;
use super::blocks::SourceLine;
use super::blocks::TableReflowInput;
use super::blocks::WideBlockKind;
use super::blocks::partition_blocks;
use super::details::plan_details;
use super::image::plan_images;
use super::row_scale;
use super::table;
use crate::find::Highlights;
use crate::markdown;
use crate::markdown::Formats;
use crate::markdown::HiddenLineKind;
use crate::markdown::HtmlAlign;
use crate::markdown::SyntaxCache;
use crate::markdown::Visibility;
use crate::selection::Selection;
use crate::spell::SpellChecker;
use crate::spell::misspellings_in_window;
use crate::terminal::TerminalTheme;
use crate::theme::Theme;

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
    pub(super) label: Option<String>,
    pub(super) kind: ImageLabelKind,
    pub(super) align: Option<HtmlAlign>,
    pub(super) offset: usize,
    pub(super) selected: bool,
    pub(super) matched: bool,
}

pub(super) struct LineGlyph<'a> {
    pub(super) glyph: Glyph<'a>,
    pub(super) end_offset: usize,
    pub(super) cells: u16,
    pub(super) is_caret: bool,
    pub(super) is_replacement: bool,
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
                if last.is_replacement {
                    // Single-token replacements (checkbox `[ ]`, rule `---`,
                    // list number `99`) hide their trailing source bytes as
                    // HiddenClosing; record the final boundary on the last
                    // glyph in O(1) and sync the run once when it ends.
                    last.glyph.source_end = end_offset;
                }
            } else if self.pending.is_empty() && self.wrap_start == Some(offset) {
                // Keep closing delimiters that immediately follow a consumed
                // wrap space outside the continuation row's Home target.
                self.wrap_start = Some(end_offset);
            }
        } else if visibility == Visibility::HiddenOpening
            && self.pending.is_empty()
            && self.wrap_start.is_none()
        {
            // Keep leading collapsed opening delimiters (such as `[` at the
            // start of a line or wrapped row) inside Home/Shift+Home targets.
            self.wrap_start = Some(offset);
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
                    label: inline.label.clone(),
                    kind: inline.kind,
                    align: inline.align,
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
        if count > 0
            && let Some(last) = self.pending.get(count - 1)
            && last.is_replacement
        {
            let token_offset = last.glyph.offset;
            let token_end = last.glyph.source_end;
            for glyph in row.glyphs.iter_mut().rev() {
                if glyph.offset == token_offset {
                    glyph.source_end = token_end;
                } else {
                    break;
                }
            }
        }
        row
    }

    fn sync_trailing_replacement_end(&mut self) {
        let Some(last) = self.pending.last() else {
            return;
        };
        if !last.is_replacement {
            return;
        }
        let token_offset = last.glyph.offset;
        let token_end = last.glyph.source_end;
        for item in self.pending.iter_mut().rev() {
            if item.is_replacement && item.glyph.offset == token_offset {
                item.glyph.source_end = token_end;
            } else {
                break;
            }
        }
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
        if self
            .pending
            .last()
            .is_some_and(|last| last.is_replacement && last.glyph.offset != item.glyph.offset)
        {
            self.sync_trailing_replacement_end();
        }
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

    // Design decision: literal spaces before `<br>` remain editable raw-text
    // cells and wrap normally rather than implementing browser-style HTML
    // whitespace collapsing. Keeping `LineWrapper` strictly streaming without
    // retroactively erasing wrapped whitespace rows preserves O(limit) memory
    // and 1:1 cursor, selection, and find-match mapping across all whitespace
    // lengths.
    #[allow(clippy::too_many_arguments)]
    fn push_line_break(
        &mut self,
        offset: usize,
        end_offset: usize,
        is_caret: bool,
        selected: bool,
        matched: bool,
        view: View,
        rows: &mut Vec<Row<'a>>,
        caret: &mut (usize, u16),
        active_match: Option<&Range<usize>>,
        active_match_rows: &mut Option<(usize, usize)>,
    ) {
        self.sync_trailing_replacement_end();
        let row_index = rows.len();
        let count = self.pending.len();
        let mut row = self.emit_prefix(
            count,
            view,
            row_index,
            caret,
            active_match,
            active_match_rows,
        );
        if self.hidden_caret.is_some_and(|hc| hc.index == count) || is_caret {
            *caret = (row_index, row.width);
        }
        if overlaps_active(active_match, offset, end_offset) {
            record_active_row(active_match_rows, row_index);
        }
        row.end = offset;
        if selected {
            row.break_highlight = Some((row.width, BreakHighlight::Selected));
        } else if matched {
            row.break_highlight = Some((row.width, BreakHighlight::Matched));
        }
        rows.push(row);
        self.pending.clear();
        self.used = 0;
        self.has_non_ws = false;
        self.last_break = None;
        self.hidden_caret = None;
        self.wrap_start = Some(end_offset);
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

fn shift_rows(
    rows: &mut [Row<'_>],
    range: Range<usize>,
    dx: u16,
    caret: &mut (usize, u16),
) {
    if dx == 0 {
        return;
    }
    for row in &mut rows[range.clone()] {
        row.shift_x(dx);
    }
    if range.contains(&caret.0) {
        caret.1 = caret.1.saturating_add(dx);
    }
}

fn sole_inline_image_align(row: &Row<'_>) -> Option<HtmlAlign> {
    if row.inline_images.len() != 1 {
        return None;
    }
    let img = &row.inline_images[0];
    let img_align = img.align?;
    let only_img = row
        .glyphs
        .iter()
        .all(|g| g.offset == img.offset || g.text.as_str().trim().is_empty());
    only_img.then_some(img_align)
}

fn align_prose_rows(
    rows: &mut [Row<'_>],
    range: Range<usize>,
    cols: ColumnLayout,
    align: Option<HtmlAlign>,
    caret: &mut (usize, u16),
) {
    for row_idx in range {
        let row_align = sole_inline_image_align(&rows[row_idx]).or(align);
        let dx = cols.prose_row_x(rows[row_idx].width, row_align);
        if dx == 0 {
            continue;
        }
        rows[row_idx].shift_x(dx);
        if caret.0 == row_idx {
            caret.1 = caret.1.saturating_add(dx);
        }
    }
}

fn shift_block_image_rows(
    rows: &mut [Row<'_>],
    cols: ColumnLayout,
    align: Option<HtmlAlign>,
) {
    if matches!(align, Some(HtmlAlign::Center | HtmlAlign::Right)) {
        for row in rows {
            let dx = cols.wide_block_aligned_x(row.width, align);
            row.shift_x(dx);
        }
    } else {
        let max_width = rows.iter().map(|r| r.width).max().unwrap_or(0);
        let dx = cols.wide_block_aligned_x(max_width, align);
        for row in rows {
            row.shift_x(dx);
        }
    }
}

fn wide_block_shift(
    rows: &[Row<'_>],
    cols: ColumnLayout,
    align: Option<HtmlAlign>,
) -> u16 {
    let max_width = rows.iter().map(|r| r.width).max().unwrap_or(0);
    cols.wide_block_aligned_x(max_width, align)
}

/// Shared read-only inputs for Stage 2 per-block layout functions.
struct LayoutContext<'a> {
    formats: &'a Formats,
    cols: ColumnLayout,
    full_view: View,
    prose_view: View,
    window_end: usize,
    cursor: usize,
    selected: Range<usize>,
    window_matches: &'a [Range<usize>],
    misspellings: &'a [Range<usize>],
    follow_active: Option<&'a Range<usize>>,
    drag_reveal_active: bool,
    tree: &'a DocumentTree,
}

/// Mutable output accumulated across Stage 2 block layout functions.
struct LayoutOutput<'a> {
    rows: Vec<Row<'a>>,
    groups: Vec<(usize, usize)>,
    hidden_container_stops: Vec<HiddenContainerStop>,
    caret: (usize, u16),
    active_match_rows: Option<(usize, usize)>,
    active_preview_rows: Option<(usize, usize)>,
    wrapper: LineWrapper<'a>,
}

fn finish_block_tail<'a>(
    mut row: Row<'a>,
    range_end: usize,
    newline: Option<Range<usize>>,
    ctx: &LayoutContext<'_>,
    out: &mut LayoutOutput<'a>,
) {
    if let Some(nl) = newline {
        if ctx.selected.contains(&nl.start) {
            row.break_highlight = Some((row.end_x(), BreakHighlight::Selected));
        }
        row.end = nl.start;
        out.rows.push(row);
        out.groups.push((nl.end, out.rows.len()));
    } else {
        row.end = range_end;
        out.rows.push(row);
        if range_end < ctx.window_end {
            out.groups.push((range_end, out.rows.len()));
        }
    }
}

fn layout_details_preview<'a>(
    offset: usize,
    mut row: Row<'a>,
    ctx: &LayoutContext<'_>,
    out: &mut LayoutOutput<'a>,
) {
    let align = ctx.formats[offset].align;
    row.shift_x(ctx.cols.prose_row_x(row.width, align));
    out.rows.push(row);
}

fn layout_details<'a>(
    range: Range<usize>,
    mut row: Row<'a>,
    newline: Option<Range<usize>>,
    ctx: &LayoutContext<'_>,
    out: &mut LayoutOutput<'a>,
) {
    let align = ctx.formats[range.start].align;
    let dx = ctx.cols.prose_row_x(row.width, align);
    row.shift_x(dx);
    row.source_line_range = Some(range.clone());
    if (range.start..=range.end).contains(&ctx.cursor) {
        out.caret = (out.rows.len(), dx);
    }
    if overlaps_active(ctx.follow_active, range.start, range.end) {
        record_active_row(&mut out.active_match_rows, out.rows.len());
    }
    finish_block_tail(row, range.end, newline, ctx, out);
}

fn layout_hidden_line<'a>(
    range: Range<usize>,
    kind: HiddenLineKind,
    ends_with_newline: bool,
    at_eof: bool,
    ctx: &LayoutContext<'_>,
    out: &mut LayoutOutput<'a>,
) {
    if let HiddenLineKind::HtmlContainer { content_end } = kind {
        out.hidden_container_stops.push(HiddenContainerStop {
            row_slot: out.rows.len(),
            start: range.start,
            content_end,
        });
    }
    if ends_with_newline {
        if range.start <= ctx.cursor && ctx.cursor < range.end {
            out.caret = out.rows.last().map_or((0, ctx.cols.prose_margin), |r| {
                (out.rows.len() - 1, r.end_x())
            });
        }
        if let Some(last_group) = out.groups.last_mut() {
            *last_group = (range.end, out.rows.len());
        }
        return;
    }
    if at_eof {
        if out.rows.is_empty() {
            let mut row = Row::new(
                ctx.formats[range.start].heading,
                ctx.prose_view.kitty,
                ctx.prose_view.width,
                ctx.prose_view.height,
            );
            row.end = range.end;
            row.source_line_range = Some(range.clone());
            row.shift_x(ctx.cols.prose_margin);
            if (range.start..=range.end).contains(&ctx.cursor) {
                out.caret = (0, ctx.cols.prose_margin);
            }
            out.rows.push(row);
        } else {
            if (range.start..=range.end).contains(&ctx.cursor) {
                let last = out.rows.len() - 1;
                out.caret = (last, out.rows[last].end_x());
            }
            if out.groups.len() > 1 {
                out.groups.pop();
            }
        }
    } else if range.start <= ctx.cursor && ctx.cursor < range.end {
        out.caret = out.rows.last().map_or((0, ctx.cols.prose_margin), |r| {
            (out.rows.len() - 1, r.end_x())
        });
    }
}

fn layout_reflowed_table<'a>(
    range: Range<usize>,
    mut table: table::Table<'a>,
    newline: Option<Range<usize>>,
    ctx: &LayoutContext<'_>,
    out: &mut LayoutOutput<'a>,
) {
    let align = ctx.formats[range.start].align;
    let dx = wide_block_shift(&table.rows, ctx.cols, align);
    for row in &mut table.rows {
        row.shift_x(dx);
    }
    if let Some((line_idx, x)) = table.caret {
        out.caret = (out.rows.len() + line_idx, x.saturating_add(dx));
    }
    if ctx.follow_active.is_some()
        && let Some((first_row, last_row)) = table.active_rows
    {
        record_active_row(&mut out.active_match_rows, out.rows.len() + first_row);
        record_active_row(&mut out.active_match_rows, out.rows.len() + last_row);
    }
    let Some(tail) = table.rows.pop() else {
        return;
    };
    out.rows.extend(table.rows);
    finish_block_tail(tail, range.end, newline, ctx, out);
}

fn layout_collapsed_block_image<'a>(
    line_range: Range<usize>,
    align: Option<HtmlAlign>,
    mut rows: Vec<Row<'a>>,
    newline: Option<Range<usize>>,
    ctx: &LayoutContext<'_>,
    out: &mut LayoutOutput<'a>,
) {
    let effective_align = align.or(ctx.formats[line_range.start].align);
    shift_block_image_rows(&mut rows, ctx.cols, effective_align);
    if let Some(first) = rows.first_mut() {
        first.source_line_range = Some(line_range.clone());
    }
    let caret_x = rows.first().map_or(ctx.cols.prose_margin, |r| r.x);
    if (line_range.start..=line_range.end).contains(&ctx.cursor) {
        out.caret = (out.rows.len(), caret_x);
    }
    if overlaps_active(ctx.follow_active, line_range.start, line_range.end) {
        record_active_row(&mut out.active_match_rows, out.rows.len());
        record_active_row(&mut out.active_match_rows, out.rows.len() + rows.len() - 1);
    }
    let Some(tail) = rows.pop() else {
        return;
    };
    out.rows.extend(rows);
    finish_block_tail(tail, line_range.end, newline, ctx, out);
}

fn layout_revealed_block_image<'a>(
    line_range: Range<usize>,
    align: Option<HtmlAlign>,
    lines: Vec<SourceLine<'a>>,
    mut preview_rows: Vec<Row<'a>>,
    ctx: &LayoutContext<'_>,
    out: &mut LayoutOutput<'a>,
) {
    let first_row = out.rows.len();
    let count = lines.len();
    let preview_align = align.or(ctx.formats[line_range.start].align);
    for (idx, line) in lines.into_iter().enumerate() {
        let is_last = idx + 1 == count;
        let line_first = out.rows.len();
        let newline = line.newline.clone();
        let line_end = line.content.end;
        let line_align = ctx.formats[line.content.start].align;
        layout_source_line(line, ctx.prose_view, ctx.cols.prose_limit, true, ctx, out);
        let end_row = out.rows.len();
        align_prose_rows(
            &mut out.rows,
            line_first..end_row,
            ctx.cols,
            line_align,
            &mut out.caret,
        );
        if is_last {
            shift_block_image_rows(&mut preview_rows, ctx.cols, preview_align);
            out.rows.append(&mut preview_rows);
            if !ctx.drag_reveal_active && (line_range.start..=line_range.end).contains(&ctx.cursor)
            {
                out.active_preview_rows = Some((first_row, out.rows.len() - 1));
            }
        }
        if let Some(nl) = newline {
            out.groups.push((nl.end, out.rows.len()));
        } else if line_end < ctx.window_end {
            out.groups.push((line_end, out.rows.len()));
        }
    }
}

fn layout_wide_block<'a>(
    kind: WideBlockKind,
    lines: Vec<SourceLine<'a>>,
    ctx: &LayoutContext<'_>,
    out: &mut LayoutOutput<'a>,
) {
    let align = lines
        .first()
        .and_then(|l| ctx.formats[l.content.start].align);
    let allow_line_breaks = !matches!(kind, WideBlockKind::FallbackTable);
    let first_row = out.rows.len();
    for line in lines {
        let line_end = line.content.end;
        let newline = line.newline.clone();
        layout_source_line(
            line,
            ctx.full_view,
            ctx.cols.full_limit,
            allow_line_breaks,
            ctx,
            out,
        );
        if let Some(nl) = newline {
            out.groups.push((nl.end, out.rows.len()));
        } else if line_end < ctx.window_end {
            out.groups.push((line_end, out.rows.len()));
        }
    }
    let range = first_row..out.rows.len();
    if range.is_empty() {
        return;
    }
    if !ctx.cols.centered && align.is_none() {
        shift_rows(&mut out.rows, range, ctx.cols.gutter_width, &mut out.caret);
        return;
    }
    let window_max = out.rows[range.clone()]
        .iter()
        .map(|r| r.width)
        .max()
        .unwrap_or(0);
    let block_width = match kind {
        WideBlockKind::CodeBlock {
            range: cb_range, ..
        } => {
            // Bounded scan up to MAX_MEASURED_CODE_BLOCK_BYTES with early exit
            // at full_limit (no cache). Code blocks above that byte limit
            // return full_limit so they render at full terminal width (column
            // 0), keeping edits O(viewport) and preventing horizontal shifts
            // on scroll.
            let full_max = markdown::code_block_width(
                ctx.tree.source().as_ref(),
                cb_range,
                ctx.full_view.explicit_width,
                ctx.cols.full_limit,
            );
            full_max.max(window_max).min(ctx.cols.full_limit)
        }
        WideBlockKind::DisplayMath { .. } | WideBlockKind::FallbackTable => {
            window_max.min(ctx.cols.full_limit)
        }
    };
    let dx = ctx.cols.wide_block_aligned_x(block_width, align);
    shift_rows(&mut out.rows, range, dx, &mut out.caret);
}

fn layout_prose_line<'a>(
    line: SourceLine<'a>,
    ctx: &LayoutContext<'_>,
    out: &mut LayoutOutput<'a>,
) {
    let first_row = out.rows.len();
    let line_end = line.content.end;
    let newline = line.newline.clone();
    let align = ctx.formats[line.content.start].align;
    layout_source_line(line, ctx.prose_view, ctx.cols.prose_limit, true, ctx, out);
    let end_row = out.rows.len();
    align_prose_rows(
        &mut out.rows,
        first_row..end_row,
        ctx.cols,
        align,
        &mut out.caret,
    );
    if let Some(nl) = newline {
        out.groups.push((nl.end, out.rows.len()));
    } else if line_end < ctx.window_end {
        out.groups.push((line_end, out.rows.len()));
    }
}

fn layout_source_line<'a>(
    line: SourceLine<'a>,
    line_view: View,
    line_limit: u16,
    allow_line_breaks: bool,
    ctx: &LayoutContext<'_>,
    out: &mut LayoutOutput<'a>,
) {
    let first_row = out.rows.len();
    let line_start = line.content.start;
    let line_end = line.content.end;
    let newline = line.newline.clone();
    out.wrapper
        .reset(ctx.formats[line_start].heading, line_view);
    let scale = out.wrapper.scale;
    let mut hard_break_matched = false;

    for item in LineTokenizer::new(
        line,
        ctx.formats,
        ctx.cursor,
        &ctx.selected,
        ctx.window_matches,
        ctx.misspellings,
        line_limit,
        scale,
        line_view.explicit_width,
        allow_line_breaks,
    ) {
        match item {
            InlineItem::LineBreak {
                offset,
                end_offset,
                is_caret,
                selected,
                matched,
            } => {
                out.wrapper.push_line_break(
                    offset,
                    end_offset,
                    is_caret,
                    selected,
                    matched,
                    line_view,
                    &mut out.rows,
                    &mut out.caret,
                    ctx.follow_active,
                    &mut out.active_match_rows,
                );
            }
            InlineItem::Hidden {
                offset,
                end_offset,
                visibility,
                is_caret,
                hard_break_matched: matched,
            } => {
                if matched {
                    hard_break_matched = true;
                }
                out.wrapper
                    .push_hidden(offset, end_offset, visibility, is_caret);
            }
            InlineItem::Rule {
                offset,
                end_offset,
                format,
                is_caret,
                selected,
                matched,
            } => {
                let cells = out.wrapper.scale;
                let count = (line_limit.saturating_sub(out.wrapper.used) / cells).max(1);
                for position in 0..count {
                    out.wrapper.push_glyph(
                        LineGlyph {
                            glyph: Glyph {
                                text: GlyphText::Borrowed("\u{2500}"),
                                x: 0,
                                width: cells,
                                explicit_width: None,
                                offset,
                                source_end: end_offset,
                                modifiers: format.modifiers,
                                script: None,
                                foreground: format.foreground,
                                background: format.background,
                                underline_color: format.underline_color,
                                selected,
                                matched,
                                misspelled: false,
                            },
                            end_offset,
                            cells,
                            is_caret: is_caret && position == 0,
                            is_replacement: true,
                            break_kind: BreakKind::None,
                            inline_image: None,
                        },
                        line_view,
                        line_limit,
                        &mut out.rows,
                        &mut out.caret,
                        ctx.follow_active,
                        &mut out.active_match_rows,
                    );
                }
            }
            InlineItem::Glyph(glyph) => {
                out.wrapper.push_glyph(
                    glyph,
                    line_view,
                    line_limit,
                    &mut out.rows,
                    &mut out.caret,
                    ctx.follow_active,
                    &mut out.active_match_rows,
                );
            }
        }
    }

    let mut row = out.wrapper.finish(
        line_view,
        out.rows.len(),
        &mut out.caret,
        ctx.follow_active,
        &mut out.active_match_rows,
    );
    if let Some(nl) = newline {
        if ctx.selected.contains(&nl.start) {
            row.break_highlight = Some((row.width, BreakHighlight::Selected));
        } else if hard_break_matched && row.break_highlight.is_none() {
            row.break_highlight = Some((row.width, BreakHighlight::Matched));
        }
    } else if hard_break_matched && row.break_highlight.is_none() {
        row.break_highlight = Some((row.width, BreakHighlight::Matched));
    }
    if ctx.cursor == line_end
        && row.table_end_x.is_none()
        && row.block_image.is_none()
        && row.details_row.is_none()
    {
        out.caret = (out.rows.len(), row.width);
    }
    row.end = line_end;
    out.rows.push(row);
    out.rows[first_row].source_line_range = Some(line_start..line_end);
}

#[allow(clippy::too_many_arguments)]
pub(super) fn rows<'a>(
    text: &'a str,
    selection: Selection,
    highlights: Highlights<'_>,
    view: View,
    margins: PageMargins,
    tree: &DocumentTree,
    syntax: Option<&SyntaxCache>,
    window: Range<usize>,
    images: Option<&mut ImageContext<'_>>,
    details: Option<&DetailsContext<'_>>,
    spell: Option<&mut SpellChecker>,
    theme: &Theme,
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
    let markdown = markdown::viewport_markdown(
        tree,
        text,
        window.clone(),
        reveal_cursor,
        reveal_anchor,
        highlights.active,
        view.kitty,
        syntax,
        theme,
    );
    let formats = markdown.formats;
    let links = markdown.links;
    let tasks = markdown.tasks;
    let code_blocks = markdown.code_blocks;
    let no_spell = markdown.no_spell;
    let cols = ColumnLayout::new(view.width, margins, view.prose);
    let full_view = View {
        width: cols.content_width,
        prose: ProseMode::FullWidth,
        ..view
    };
    let prose_view = View {
        width: cols.prose_view_width,
        prose: ProseMode::FullWidth,
        ..view
    };
    let planned_details = plan_details(
        &markdown.details,
        &window,
        details,
        reveal_cursor,
        &selected,
        window_matches,
        highlights.active,
        cols.prose_limit,
    );
    let misspellings = match spell {
        Some(checker) if checker.is_enabled() => {
            if planned_details.hidden_ranges.is_empty() {
                misspellings_in_window(text, window.start, &no_spell, checker)
            } else {
                let merged = merge_sorted_ranges(&no_spell, &planned_details.hidden_ranges);
                misspellings_in_window(text, window.start, &merged, checker)
            }
        }
        _ => Vec::new(),
    };
    let revealed_details_headers = planned_details.revealed_headers;
    let math_ink = theme.math_ink(images.as_deref().map_or(TerminalTheme::Dark, |c| c.theme));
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
        full_view,
        prose_view,
        cols.full_limit,
        images,
        math_ink,
    );
    let image_hits = planned.hits;
    let decode_keys = planned.decode_keys;
    let active_block_preview = planned.active_block_preview;

    let table_input = TableReflowInput {
        formats: &formats,
        selection,
        window_matches,
        misspellings: &misspellings,
        active_match: highlights.active,
        full_limit: cols.full_limit,
        explicit_width: view.explicit_width,
    };
    let blocks = partition_blocks(
        text,
        window.clone(),
        markdown.tables,
        &code_blocks,
        &planned.plain_display_math,
        markdown.hidden_lines,
        planned_details.spans,
        planned.blocks,
        planned.inlines,
        &table_input,
    );

    // During a mouse drag, highlights.active is only retained to keep
    // Markdown delimiters stationary and must not pull the viewport back to
    // the previous match.
    let follow_active = selection
        .drag_reveal
        .is_none()
        .then_some(highlights.active)
        .flatten();
    let ctx = LayoutContext {
        formats: &formats,
        cols,
        full_view,
        prose_view,
        window_end: window.end,
        cursor,
        selected,
        window_matches,
        misspellings: &misspellings,
        follow_active,
        drag_reveal_active: selection.drag_reveal.is_some(),
        tree,
    };
    let leading_reveal_content_start = (window.start == 0 && selection.drag_reveal.is_none())
        .then_some(markdown.leading_reveal_content_start)
        .flatten();
    let mut out = LayoutOutput {
        rows: Vec::new(),
        groups: vec![(window.start, 0)],
        hidden_container_stops: Vec::new(),
        caret: (0, cols.prose_margin),
        active_match_rows: None,
        active_preview_rows: None,
        wrapper: LineWrapper::new(None, prose_view),
    };

    for block in blocks {
        match block {
            LayoutBlock::DetailsPreview { offset, row } => {
                layout_details_preview(offset, row, &ctx, &mut out);
            }
            LayoutBlock::Details {
                range,
                row,
                newline,
            } => layout_details(range, row, newline, &ctx, &mut out),
            LayoutBlock::HiddenLine {
                range,
                kind,
                ends_with_newline,
                at_eof,
            } => layout_hidden_line(range, kind, ends_with_newline, at_eof, &ctx, &mut out),
            LayoutBlock::ReflowedTable {
                range,
                table,
                newline,
            } => {
                layout_reflowed_table(range, table, newline, &ctx, &mut out);
            }
            LayoutBlock::CollapsedBlockImage {
                line_range,
                align,
                rows,
                newline,
            } => layout_collapsed_block_image(line_range, align, rows, newline, &ctx, &mut out),
            LayoutBlock::RevealedBlockImage {
                line_range,
                align,
                lines,
                preview_rows,
            } => {
                layout_revealed_block_image(line_range, align, lines, preview_rows, &ctx, &mut out)
            }
            LayoutBlock::WideBlock { kind, lines } => {
                layout_wide_block(kind, lines, &ctx, &mut out);
            }
            LayoutBlock::ProseLine(line) => layout_prose_line(line, &ctx, &mut out),
        }
    }

    Page {
        source: text,
        start: window.start,
        rows: out.rows,
        caret: out.caret,
        active_match_rows: out.active_match_rows,
        active_preview_rows: out.active_preview_rows,
        leading_reveal_content_start,
        revealed_details_headers,
        hidden_container_stops: out.hidden_container_stops,
        prose_margin: cols.prose_margin,
        explicit_width: view.explicit_width,
        links,
        tasks,
        image_hits,
        decode_keys,
        groups: out.groups,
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

    use crate::document::Document;
    use crate::editor::Action;
    use crate::editor::key_action;
    use crate::layout::row_texts;
    use crate::layout::test_layout as layout;
    use crate::layout::test_selected_layout as selected_layout;
    use crate::selection::Selection;
    use crate::tabs::Tab;
    use crate::terminal::event::KeyCode;
    use crate::terminal::event::KeyModifiers;

    #[test]
    fn end_and_click_target_the_same_wrap_boundary() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;
        use crate::terminal::event::MouseButton;
        use crate::terminal::event::MouseEvent;
        use crate::terminal::event::MouseEventKind;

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
        let index = tab.document.tree();
        let view = crate::layout::View {
            width: 10,
            height: 19,
            kitty: true,
            explicit_width: true,
            prose: crate::layout::ProseMode::FullWidth,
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
        let index = tab.document.tree();
        let view = crate::layout::View {
            width: 10,
            height: 19,
            kitty: true,
            explicit_width: true,
            prose: crate::layout::ProseMode::FullWidth,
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
        let index = tab.document.tree();
        let view = crate::layout::View {
            width: 6,
            height: 1,
            kitty: false,
            explicit_width: false,
            prose: crate::layout::ProseMode::FullWidth,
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
            crate::terminal::event::MouseEventKind::Down(crate::terminal::event::MouseButton::Left),
            crate::terminal::event::MouseEventKind::Up(crate::terminal::event::MouseButton::Left),
        ] {
            editor.send(
                crate::terminal::event::Event::Mouse(crate::terminal::event::MouseEvent {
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
            crate::terminal::event::Event::Key(crate::terminal::event::KeyEvent::new(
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
                crate::terminal::event::KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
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
            prose: crate::layout::ProseMode::FullWidth,
        };
        let index = crate::markdown::test_tree(&text);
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
        use crate::render::Screen;
        use crate::style::AnsiColor;
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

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
            prose: crate::layout::ProseMode::FullWidth,
        };
        let index = tab.document.tree();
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
            Event::Mouse(crate::terminal::event::MouseEvent {
                kind: crate::terminal::event::MouseEventKind::ScrollDown,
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

    #[test]
    fn centered_prose_wraps_and_centers_prose_rules_headings_and_details() {
        use std::collections::HashMap;
        use std::num::NonZeroU16;

        use crate::layout::DetailsContext;
        use crate::layout::ProseMode;
        use crate::layout::View;

        let wrap = NonZeroU16::new(20).unwrap();
        let view = View {
            width: 60,
            height: 20,
            kitty: true,
            explicit_width: true,
            prose: ProseMode::Centered { wrap_width: wrap },
        };
        // Screen 60, prose wrap 20 -> margin = (60 - 20) / 2 = 20.
        let text = concat!(
            "# Hi\n",
            "12345678901234567890\n",
            "alpha beta gamma delta epsilon\n",
            "\n",
            "---\n",
            "<details>\n<summary>More info</summary>\nHidden body\n</details>\n",
        );
        let preview = crate::markdown::test_tree(text);
        let rope = crop::Rope::from(text);
        let open = HashMap::new();
        let details_ctx = DetailsContext {
            open: &open,
            revealed: None,
        };
        let window = view.window_with_state(&rope, &preview, text.len(), None, &open);
        let page = view.page_with_state(
            &window,
            &preview,
            Selection::at(text.len()),
            Default::default(),
            None,
            Some(&details_ctx),
            None,
        );

        // Row 0: scaled H1 "# Hi" aligns at prose margin 20.
        assert_eq!(page.rows[0].scale, 3);
        assert_eq!(page.rows[0].x, 20);
        assert_eq!(page.rows[0].glyphs[0].x, 20);
        assert_eq!(page.rows[0].glyphs[1].x, 23);

        // Row 1: exact 20-char line fits on 1 row without wrapping.
        let exact_line: String = page.rows[1].glyphs.iter().map(|g| g.text).collect();
        assert_eq!(exact_line, "12345678901234567890");
        assert_eq!(page.rows[1].x, 20);
        assert_eq!(page.rows[1].width, 20);
        assert_eq!(page.rows[1].end_x(), 40);

        // Rows 2..4: prose paragraph wraps at 20 columns and centers at x=20.
        let para_row_1: String = page.rows[2].glyphs.iter().map(|g| g.text).collect();
        let para_row_2: String = page.rows[3].glyphs.iter().map(|g| g.text).collect();
        assert_eq!(para_row_1, "alpha beta gamma");
        assert_eq!(para_row_2, "delta epsilon");
        assert_eq!(page.rows[2].x, 20);
        assert_eq!(page.rows[3].x, 20);

        // Row 4 is blank; row 5: horizontal rule spans prose_limit (20) at
        // x=20.
        assert_eq!(page.rows[5].x, 20);
        assert_eq!(page.rows[5].width, 20);

        // Row 6: collapsed <details> header aligns at x=20.
        assert!(page.rows[6].details_row.is_some());
        assert_eq!(page.rows[6].x, 20);

        // Row 7: trailing empty line at EOF puts caret at (7, 20).
        assert_eq!(page.caret, (7, 20));

        // Narrow terminal (screen_width <= wrap_width) matches full-width mode.
        let narrow_centered = View {
            width: 20,
            height: 20,
            kitty: false,
            explicit_width: false,
            prose: ProseMode::Centered { wrap_width: wrap },
        };
        let narrow_full = View {
            prose: ProseMode::FullWidth,
            ..narrow_centered
        };
        let w1 = narrow_centered.window(&rope, &preview, 0);
        let p1 = narrow_centered.page(&w1, &preview, Selection::at(0), Default::default());
        let p2 = narrow_full.page(&w1, &preview, Selection::at(0), Default::default());
        assert_eq!(row_texts(&p1), row_texts(&p2));
        assert!(p1.rows.iter().all(|r| r.x == 0));

        // Tiny wrap width degrades scaled headings safely.
        let tiny_view = View {
            width: 60,
            height: 20,
            kitty: true,
            explicit_width: true,
            prose: ProseMode::Centered {
                wrap_width: NonZeroU16::new(5).unwrap(),
            },
        };
        let tiny_preview = crate::markdown::test_tree("# Hi");
        let tiny_rope = crop::Rope::from("# Hi");
        let tiny_w = tiny_view.window(&tiny_rope, &tiny_preview, 4);
        let tiny_p = tiny_view.page(&tiny_w, &tiny_preview, Selection::at(4), Default::default());
        assert_eq!(tiny_p.rows[0].scale, 1);
        assert_eq!(tiny_p.rows[0].x, 27);
    }

    #[test]
    fn centered_prose_expands_and_centers_wide_tables_code_blocks_and_images() {
        use std::num::NonZeroU16;

        use crate::images::write_test_png;
        use crate::layout::ProseMode;
        use crate::layout::View;

        let dir = tempfile::tempdir().unwrap();
        // 500x40 px with 10x20 cells -> 50 cols x 2 rows (wider than prose wrap
        // 30).
        write_test_png(&dir.path().join("wide.png"), 500, 40, [40, 100, 200, 255]);
        // 160x40 px with 10x20 cells -> 16 cols x 2 rows (narrower than prose
        // wrap 30).
        write_test_png(&dir.path().join("small.png"), 160, 40, [200, 100, 40, 255]);

        let text = concat!(
            "Intro prose\n\n",
            "```rust\n",
            "let a = 1;\n",
            "\n",
            "let wide_code_line = \"0123456789012345678901234567890123456789\";\n",
            "```\n\n",
            "    let short_indented = 1;\n\n",
            "| ColOne | ColTwo | ColThree | ColFour | ColFive |\n",
            "| --- | --- | --- | --- | --- |\n",
            "| value1 | value2 | value3 | value4 | value5 |\n\n",
            "| A | B |\n",
            "| - | - |\n",
            "| 1 | 2 |\n\n",
            "![Wide](wide.png)\n\n",
            "![Small](small.png)\n",
        );

        let view = View {
            width: 100,
            height: 40,
            kitty: true,
            explicit_width: true,
            prose: ProseMode::Centered {
                wrap_width: NonZeroU16::new(30).unwrap(),
            },
        };
        // Screen 100, prose wrap 30 -> prose margin = (100 - 30) / 2 = 35.
        let preview = crate::markdown::test_tree(text);
        let rope = crop::Rope::from(text);
        let mut store = crate::images::ImageStore::synchronous();
        let mut img_ctx = crate::layout::ImageContext {
            store: &mut store,
            base_dir: Some(dir.path()),
            cell: crate::images::CellSize {
                width: 10,
                height: 20,
            },
            revealed_inline: None,
            stable_preview: None,
            kitty_graphics: true,
            theme: crate::terminal::TerminalTheme::Dark,
        };
        let window = view.window(&rope, &preview, 0);
        let page = view.page_with_images(
            &window,
            &preview,
            Selection::at(0),
            Default::default(),
            Some(&mut img_ctx),
        );
        page.prepare_visible_images(&mut store, 0, view.height);

        // Prose row aligns at margin 35.
        assert_eq!(page.rows[0].x, 35);

        // Wide fenced code block (rows 2..7): max line is 64 chars ->
        // centered at (100 - 64) / 2 = 18 across ALL rows including fence,
        // short line, and blank line, without wrapping at 30.
        let wide_code_len =
            "let wide_code_line = \"0123456789012345678901234567890123456789\";".len() as u16;
        let expected_code_x = (100 - wide_code_len) / 2;
        for (row_idx, row) in page.rows.iter().enumerate().take(7).skip(2) {
            assert_eq!(
                row.x, expected_code_x,
                "fenced code row {row_idx} should share centered x"
            );
        }
        let wide_code_text: String = page.rows[5].glyphs.iter().map(|g| g.text).collect();
        assert_eq!(
            wide_code_text,
            "let wide_code_line = \"0123456789012345678901234567890123456789\";"
        );

        // Narrow indented code block (27 chars <= 30) aligns at prose margin
        // 35.
        let indented_row = page
            .rows
            .iter()
            .find(|r| {
                r.glyphs
                    .iter()
                    .map(|g| g.text)
                    .collect::<String>()
                    .contains("short_indented")
            })
            .expect("indented code row");
        assert_eq!(indented_row.x, 35);

        // Wide table (> 30 cols) expands without wrapping and centers
        // symmetrically across the terminal.
        let wide_table_row = page
            .rows
            .iter()
            .find(|r| {
                r.glyphs
                    .iter()
                    .map(|g| g.text)
                    .collect::<String>()
                    .contains("ColOne")
            })
            .expect("wide table header row");
        assert!(wide_table_row.width > 30);
        assert_eq!(wide_table_row.x, (100 - wide_table_row.width) / 2);

        // Narrow table (<= 30 cols) aligns with prose margin 35.
        let narrow_table_row = page
            .rows
            .iter()
            .find(|r| {
                let text: String = r.glyphs.iter().map(|g| g.text).collect();
                text.contains('A') && text.contains('B')
            })
            .expect("narrow table header row");
        assert!(narrow_table_row.width <= 30);
        assert_eq!(narrow_table_row.x, 35);

        // Wide block image (50 cols > 30) centers at (100 - 50) / 2 = 25,
        // and narrow block image (16 cols <= 30) aligns at prose margin 35.
        let placements = crate::render::collect_kitty_placements(&page, 0, view.height, 0);
        assert_eq!(placements.len(), 2);
        assert_eq!((placements[0].cols, placements[0].screen_x), (50, 25));
        assert_eq!((placements[1].cols, placements[1].screen_x), (16, 35));

        // Verify Screen rendering leaves left margin blank and draws bars full
        // width.
        let mut screen = crate::render::Screen::new(100, 41);
        let bar = crate::render::TabBar::default();
        crate::render::body(
            &mut screen,
            &page,
            0,
            40,
            &crate::render::Footer::Status("ready"),
            &bar,
        );
        for x in 0..35 {
            assert_eq!(screen[(x, 0)].symbol(), " ");
        }
        assert_eq!(screen[(35, 0)].symbol(), "I");
        // Status bar still spans full width (0..100).
        assert!(
            screen[(0, 40)]
                .style
                .get_effects()
                .contains(crate::style::Effects::INVERT)
        );
        assert!(
            screen[(99, 40)]
                .style
                .get_effects()
                .contains(crate::style::Effects::INVERT)
        );
    }

    #[test]
    fn centered_mode_margins_do_not_activate_targets_and_arrows_keep_screen_column() {
        use std::collections::HashMap;
        use std::num::NonZeroU16;

        use crate::layout::DetailsContext;
        use crate::layout::ProseMode;
        use crate::layout::View;

        let text = concat!(
            "[Link](https://example.com) wrdx\n",
            "- [ ] task\n",
            "<details>\n<summary>Info</summary>\nbody\n</details>\n",
            "\n",
            "```\n",
            "01234567890123456789012345678901234567890123456789\n",
            "```\n",
        );
        let view = View {
            width: 80,
            height: 20,
            kitty: false,
            explicit_width: false,
            prose: ProseMode::Centered {
                wrap_width: NonZeroU16::new(20).unwrap(),
            },
        };
        // Prose margin = (80 - 20) / 2 = 30.
        let preview = crate::markdown::test_tree(text);
        let rope = crop::Rope::from(text);
        let open = HashMap::new();
        let details_ctx = DetailsContext {
            open: &open,
            revealed: None,
        };
        let mut checker =
            crate::spell::SpellChecker::with_test_words(["link", "task", "info"], None);
        let window = view.window_with_state(&rope, &preview, text.len(), None, &open);
        let page = view.page_with_state(
            &window,
            &preview,
            Selection::at(text.len()),
            Default::default(),
            None,
            Some(&details_ctx),
            Some(&mut checker),
        );

        // Row 0: "[Link](...) wrdx" renders "Link wrdx" at x = 30..39
        // (opening `[` at byte 0 is hidden so first visible glyph is `L` at
        // byte 1).
        let hit_left_margin = page.hit(10, 0, 0, 20).unwrap();
        assert_eq!(hit_left_margin, (0, 1));
        assert!(page.clickable_link(10, hit_left_margin).is_none());
        assert!(page.misspelling_at(10, hit_left_margin).is_none());

        let hit_link = page.hit(31, 0, 0, 20).unwrap();
        assert!(page.clickable_link(31, hit_link).is_some());

        let hit_word = page.hit(36, 0, 0, 20).unwrap();
        let mis = page.misspelling_at(36, hit_word).unwrap();
        assert_eq!(&text[mis.clone()], "wrdx");
        assert_eq!(page.misspelling_anchor(mis, 0, 20, 0), Some((35, 0)));

        let hit_right_margin = page.hit(60, 0, 0, 20).unwrap();
        assert!(page.clickable_link(60, hit_right_margin).is_none());
        assert!(page.misspelling_at(60, hit_right_margin).is_none());

        // Row 1: "- [ ] task" has checkbox at x = 32 (bullet at 30, space at
        // 31, box at 32).
        let task_left = page.hit(10, 1, 0, 20).unwrap();
        assert!(page.task_at(10, task_left).is_none());
        let task_on = page.hit(32, 1, 0, 20).unwrap();
        assert!(page.task_at(32, task_on).is_some());

        // Row 2: details header at x = 30..36.
        assert!(!page.rows[2].contains_column(29));
        assert!(page.rows[2].contains_column(30));
        assert!(!page.rows[2].contains_column(36));

        // Row 5 (after blank row 3 and opening fence row 4): wide code line
        // (50 chars) centered at x = (80 - 50) / 2 = 15. Moving visually down
        // from screen column 35 lands on character index 35 - 15 = 20.
        let code_row = &page.rows[5];
        assert_eq!(code_row.x, 15);
        let code_line_start = text.find("0123456789").unwrap();
        assert_eq!(code_row.hit(35), code_line_start + 20);
    }

    #[test]
    fn centered_code_block_alignment_stays_stable_across_sliding_windows() {
        use std::num::NonZeroU16;

        use crate::layout::ProseMode;
        use crate::layout::View;

        let mut doc_text = String::from("Lead paragraph\n\n```rust\n");
        for i in 0..55 {
            doc_text.push_str(&format!("let v{i:02} = 1;\n"));
        }
        let wide_line = "let very_wide_code_line = \"01234567890123456789012345678901234567890\";";
        assert_eq!(wide_line.len(), 70);
        doc_text.push_str(wide_line);
        doc_text.push_str("\n```\n");

        let view = View {
            width: 100,
            height: 10,
            kitty: false,
            explicit_width: false,
            prose: ProseMode::Centered {
                wrap_width: NonZeroU16::new(30).unwrap(),
            },
        };
        let mut doc = crate::document::Document::new(doc_text.clone());

        // Full-width layout keeps all code block rows at column 0.
        let full_view = View {
            prose: ProseMode::FullWidth,
            ..view
        };
        {
            let preview = doc.tree();
            let full_window = full_view.window(&doc.text, preview, 0);
            let full_page =
                full_view.page(&full_window, preview, Selection::at(0), Default::default());
            assert_eq!(full_page.rows[2].x, 0);
        }

        let expected_x = (100 - 70) / 2;
        {
            let preview = doc.tree();
            // Top window does not include line 56 (the 70-col line).
            let top_window = view.window(&doc.text, preview, 0);
            assert!(!top_window.text.contains("very_wide_code_line"));
            let top_page = view.page(&top_window, preview, Selection::at(0), Default::default());
            assert_eq!(top_page.rows[2].x, expected_x);
            assert_eq!(top_page.rows[3].x, expected_x);

            // Bottom window focuses on the wide line and excludes the opening
            // lines.
            let wide_offset = doc.source().find("very_wide_code_line").unwrap();
            let bot_window = view.window(&doc.text, preview, wide_offset);
            assert!(bot_window.start > 0);
            let bot_page = view.page(
                &bot_window,
                preview,
                Selection::at(wide_offset),
                Default::default(),
            );
            let bot_wide_row = bot_page
                .rows
                .iter()
                .find(|r| {
                    r.glyphs
                        .iter()
                        .map(|g| g.text)
                        .collect::<String>()
                        .contains("very_wide_code_line")
                })
                .expect("wide code row in bottom window");
            assert_eq!(bot_wide_row.x, expected_x);
            assert!(
                bot_page
                    .rows
                    .iter()
                    .take_while(|r| r.end <= doc.source().rfind("```").unwrap() + 3)
                    .all(|r| r.x == expected_x)
            );
        }

        // Editing prose above the code block preserves centered alignment.
        doc.replace(Selection::at(4), 4..4, " updated", None);
        let preview = doc.tree();
        let shifted_window = view.window(&doc.text, preview, 0);
        let shifted_page = view.page(
            &shifted_window,
            preview,
            Selection::at(0),
            Default::default(),
        );
        assert_eq!(shifted_page.rows[2].x, expected_x);

        // Code blocks larger than 16 KB skip full-block width scanning and
        // render at full terminal width (column 0) across scroll positions.
        let mut giant = String::from("Intro\n\n```rust\n");
        for i in 0..1600 {
            giant.push_str(&format!("let x{i:04} = 1;\n"));
        }
        giant.push_str("```\n");
        assert!(giant.len() > 16 * 1024);
        let giant_doc = crate::document::Document::new(giant);
        let giant_preview = giant_doc.tree();
        let giant_top_window = view.window(&giant_doc.text, giant_preview, 0);
        let giant_top_page = view.page(
            &giant_top_window,
            giant_preview,
            Selection::at(0),
            Default::default(),
        );
        assert_eq!(giant_top_page.rows[0].x, 35);
        assert_eq!(giant_top_page.rows[2].x, 0);
        assert_eq!(giant_top_page.rows[3].x, 0);

        let mid_offset = giant_doc.source().find("let x0800 = 1;").unwrap();
        let giant_mid_window = view.window(&giant_doc.text, giant_preview, mid_offset);
        let giant_mid_page = view.page(
            &giant_mid_window,
            giant_preview,
            Selection::at(mid_offset),
            Default::default(),
        );
        let mid_row = giant_mid_page
            .rows
            .iter()
            .find(|r| {
                r.glyphs
                    .iter()
                    .map(|g| g.text)
                    .collect::<String>()
                    .contains("let x0800")
            })
            .expect("middle row in giant code block");
        assert_eq!(mid_row.x, 0);
    }

    #[test]
    fn centered_details_footer_and_header_clip_to_narrow_prose_width() {
        use std::collections::HashMap;
        use std::num::NonZeroU16;

        use crate::layout::DetailsContext;
        use crate::layout::ProseMode;
        use crate::layout::View;

        let text = "<details open>\n<summary>Info</summary>\n\nab\n</details>\n";
        let view = View {
            width: 20,
            height: 10,
            kitty: false,
            explicit_width: false,
            prose: ProseMode::Centered {
                wrap_width: NonZeroU16::new(2).unwrap(),
            },
        };
        // Screen 20, wrap 2 -> margin = 9, prose_limit = 2 (columns 9..11).
        let preview = crate::markdown::test_tree(text);
        let rope = crop::Rope::from(text);
        let open = HashMap::new();
        let details_ctx = DetailsContext {
            open: &open,
            revealed: None,
        };
        let window = view.window_with_state(&rope, &preview, text.len(), None, &open);
        let page = view.page_with_state(
            &window,
            &preview,
            Selection::at(text.len()),
            Default::default(),
            None,
            Some(&details_ctx),
            None,
        );

        let mut screen = crate::render::Screen::new(20, 11);
        let bar = crate::render::TabBar::default();
        crate::render::body(
            &mut screen,
            &page,
            0,
            10,
            &crate::render::Footer::Status(""),
            &bar,
        );

        let header_y = page
            .rows
            .iter()
            .position(|r| {
                matches!(
                    r.details_row,
                    Some(crate::layout::DetailsRow::Header { .. })
                )
            })
            .expect("details header row") as u16;
        let footer_y = page
            .rows
            .iter()
            .position(|r| {
                matches!(
                    r.details_row,
                    Some(crate::layout::DetailsRow::Footer { .. })
                )
            })
            .expect("details footer row") as u16;

        assert_eq!(screen[(9, footer_y)].symbol(), "└");
        assert_eq!(screen[(10, footer_y)].symbol(), "─");
        for x in 0..9 {
            assert_eq!(screen[(x, header_y)].symbol(), " ");
            assert_eq!(screen[(x, footer_y)].symbol(), " ");
        }
        for x in 11..20 {
            assert_eq!(
                screen[(x, header_y)].symbol(),
                " ",
                "details header painted past prose width at column {x}"
            );
            assert_eq!(
                screen[(x, footer_y)].symbol(),
                " ",
                "details footer painted past prose width at column {x}"
            );
        }
    }

    #[test]
    fn centered_fallback_table_source_stays_at_full_width() {
        use std::num::NonZeroU16;

        use crate::layout::ProseMode;
        use crate::layout::View;

        // Active Find match inside trimmed pipe padding forces table::reflow
        // to return None and fall back to raw Markdown source.
        let text = concat!(
            "Intro prose\n\n",
            "|  ColOne  |  ColTwo  |  ColThree  |  ColFour  |\n",
            "| --- | --- | --- | --- |\n",
            "|  val1    |  val2    |  val3      |  val4     |\n",
        );
        let pad_pos = text.find("  ColOne").unwrap();
        let active_match = pad_pos..pad_pos + 2;
        let matches = [active_match.clone()];
        let highlights = crate::find::Highlights {
            matches: &matches,
            active: Some(&active_match),
        };
        let view = View {
            width: 100,
            height: 20,
            kitty: false,
            explicit_width: false,
            prose: ProseMode::Centered {
                wrap_width: NonZeroU16::new(25).unwrap(),
            },
        };
        let preview = crate::markdown::test_tree(text);
        let rope = crop::Rope::from(text);
        let window = view.window(&rope, &preview, 0);
        let page = view.page(&window, &preview, Selection::at(0), highlights);

        // Prose line aligns at prose margin (100 - 25) / 2 = 37.
        assert_eq!(page.rows[0].x, 37);

        // Fallback table rows stay unwrapped at 48 chars (> 25) and center
        // together at (100 - 48) / 2 = 26.
        let table_header = "|  ColOne  |  ColTwo  |  ColThree  |  ColFour  |";
        let expected_x = (100 - table_header.len() as u16) / 2;
        let row2: String = page.rows[2].glyphs.iter().map(|g| g.text).collect();
        let row3: String = page.rows[3].glyphs.iter().map(|g| g.text).collect();
        let row4: String = page.rows[4].glyphs.iter().map(|g| g.text).collect();
        assert_eq!(row2, table_header);
        assert_eq!(row3, "| --- | --- | --- | --- |");
        assert_eq!(row4, "|  val1    |  val2    |  val3      |  val4     |");
        assert_eq!(page.rows[2].x, expected_x);
        assert_eq!(page.rows[3].x, expected_x);
        assert_eq!(page.rows[4].x, expected_x);
    }

    #[test]
    fn centered_plain_display_math_expands_beyond_prose_width() {
        use std::num::NonZeroU16;

        use crate::layout::ProseMode;
        use crate::layout::View;

        let equation = "a_1 + a_2 + a_3 + a_4 + a_5 + a_6 + a_7 + a_8 + a_9 = S_n";
        let text = format!("Intro prose\n\n$${equation}$$\n\n$$\n{equation}\n$$\n");
        let view = View {
            width: 100,
            height: 20,
            kitty: false,
            explicit_width: false,
            prose: ProseMode::Centered {
                wrap_width: NonZeroU16::new(30).unwrap(),
            },
        };
        let preview = crate::markdown::test_tree(&text);
        let rope = crop::Rope::from(text.as_str());
        let window = view.window(&rope, &preview, 0);
        // Cursor at 0 (outside math) so `$$` delimiters are hidden.
        let page = view.page(&window, &preview, Selection::at(0), Default::default());

        // Prose aligns at (100 - 30) / 2 = 35.
        assert_eq!(page.rows[0].x, 35);

        // Single-line display math (57 cols > 30) stays on one row and centers
        // at (100 - 57) / 2 = 21.
        let eq_len = equation.len() as u16;
        let expected_x = (100 - eq_len) / 2;
        let single_row: String = page.rows[2].glyphs.iter().map(|g| g.text).collect();
        assert_eq!(single_row, equation);
        assert_eq!(page.rows[2].x, expected_x);

        // Multi-line display math block shares the same centered x across all
        // of its rows (opening, body, closing).
        let multi_body_idx = page
            .rows
            .iter()
            .enumerate()
            .skip(3)
            .find(|(_, r)| r.glyphs.iter().map(|g| g.text).collect::<String>() == equation)
            .expect("multi-line display math body row")
            .0;
        assert_eq!(page.rows[multi_body_idx].x, expected_x);
        assert_eq!(page.rows[multi_body_idx - 1].x, expected_x);
        assert_eq!(page.rows[multi_body_idx + 1].x, expected_x);
    }

    #[test]
    fn centered_inline_math_and_images_size_to_prose_width() {
        use std::num::NonZeroU16;

        use crate::layout::ProseMode;
        use crate::layout::View;

        let dir = tempfile::tempdir().unwrap();
        let img = image::RgbaImage::from_pixel(400, 20, image::Rgba([50, 100, 150, 255]));
        img.save(dir.path().join("wide.png")).unwrap();

        let text = concat!(
            "Intro\n\n",
            "Hi ![w](wide.png)\n\n",
            "Eq $a_1 + a_2 + a_3 + a_4 + a_5 + a_6 + a_7 + a_8$\n\n",
            "![Block](wide.png)\n",
        );
        let view = View {
            width: 100,
            height: 20,
            kitty: true,
            explicit_width: true,
            prose: ProseMode::Centered {
                wrap_width: NonZeroU16::new(10).unwrap(),
            },
        };
        let preview = crate::markdown::test_tree(text);
        let rope = crop::Rope::from(text);
        let window = view.window(&rope, &preview, 0);
        let mut store = crate::images::ImageStore::synchronous();
        let cell = crate::images::CellSize {
            width: 10,
            height: 20,
        };
        let page = {
            let mut ctx = crate::layout::ImageContext {
                store: &mut store,
                base_dir: Some(dir.path()),
                cell,
                revealed_inline: None,
                stable_preview: None,
                kitty_graphics: true,
                theme: crate::terminal::TerminalTheme::Dark,
            };
            view.page_with_images(
                &window,
                &preview,
                Selection::at(0),
                Default::default(),
                Some(&mut ctx),
            )
        };
        page.prepare_visible_images(&mut store, 0, view.height);

        let inline_spans: Vec<_> = page
            .rows
            .iter()
            .flat_map(|r| r.inline_images.iter())
            .collect();
        assert_eq!(inline_spans.len(), 2);

        // Both the inline image and inline math must be planned against the
        // 10-column prose width so Kitty never squashes wider textures into
        // clamped cells.
        for span in &inline_spans {
            assert!(
                span.cols <= 10,
                "inline span exceeded prose width: {span:?}"
            );
            let (_, px_w, _) = span.ready.expect("ready inline graphic");
            assert!(
                px_w <= u32::from(span.cols) * u32::from(cell.width),
                "inline graphic pixel width {px_w} exceeds {} cols * {}px",
                span.cols,
                cell.width
            );
        }

        // The standalone block image still expands beyond the 10-column prose
        // width to its full 40-column size and centers at (100 - 40) / 2 = 30.
        let block_row = page
            .rows
            .iter()
            .find(|r| {
                matches!(
                    r.block_image,
                    Some(crate::layout::BlockImageRow::Slice { .. })
                )
            })
            .expect("standalone block image slice row");
        assert_eq!(block_row.x, 30);
        match block_row.block_image {
            Some(crate::layout::BlockImageRow::Slice { cols, px_w, .. }) => {
                assert_eq!(cols, 40);
                assert_eq!(px_w, 400);
            }
            _ => unreachable!(),
        }
    }

    #[test]
    fn html_containers_align_wrapped_elements_and_hide_or_reveal_tags() {
        use std::num::NonZeroU16;

        use crate::layout::ProseMode;
        use crate::layout::View;

        // Single-line `<p align="center">Hello</p>` hides tags when cursor is
        // outside and centers `"Hello"` within `prose_limit` (width 41 -> limit
        // 40).
        let single = "<p align=\"center\">Hello</p>\nend";
        let page = layout(single, single.len(), 41, 10, false);
        assert_eq!(row_texts(&page), vec!["Hello", "end"]);
        assert_eq!(page.rows[0].x, (40 - 5) / 2);
        assert_eq!(page.rows[1].x, 0);

        // Moving cursor inside `<p align="center">Hello</p>` reveals tags while
        // keeping the line centered.
        let inner_pos = single.find("Hello").unwrap();
        let revealed = layout(single, inner_pos, 41, 10, false);
        assert_eq!(row_texts(&revealed)[0], "<p align=\"center\">Hello</p>");
        assert_eq!(revealed.rows[0].x, (40 - 27) / 2);

        // Multi-line `<p align="center">` starting at row 0 hides wrapper tags
        // when the cursor is elsewhere, and reveals them whenever the cursor
        // rests on its first visible source line (row 0) or on either tag.
        let multi = "<p align=\"center\">\nHello\n</p>\nend";
        let page_outside = layout(multi, multi.len(), 41, 10, false);
        assert_eq!(row_texts(&page_outside), vec!["Hello", "end"]);
        assert_eq!(page_outside.rows[0].x, (40 - 5) / 2);
        assert_eq!(page_outside.rows[1].x, 0);

        let hello_pos = multi.find("Hello").unwrap();
        let page_row0 = layout(multi, hello_pos, 41, 10, false);
        assert_eq!(
            row_texts(&page_row0),
            vec!["<p align=\"center\">", "Hello", "</p>", "end"]
        );
        assert_eq!(page_row0.rows[0].x, 0);
        assert_eq!(page_row0.rows[1].x, (40 - 5) / 2);
        assert_eq!(page_row0.caret, (1, (40 - 5) / 2));
        assert_eq!(page_row0.rows[2].x, 0);

        // Multi-line `<p align="center">` below row 0 hides standalone wrapper
        // tag lines while editing inner content and reveals them when the
        // cursor rests on the opening or closing tag line.
        let mid_multi = "before\n<p align=\"center\">\nHello\n</p>\nend";
        let mid_hello = mid_multi.find("Hello").unwrap();
        let page_inner = layout(mid_multi, mid_hello, 41, 10, false);
        assert_eq!(row_texts(&page_inner), vec!["before", "Hello", "end"]);
        assert_eq!(page_inner.rows[1].x, (40 - 5) / 2);
        assert_eq!(page_inner.caret, (1, (40 - 5) / 2));
        assert_eq!(page_inner.rows[2].x, 0);

        let page_open = layout(multi, 0, 41, 10, false);
        assert_eq!(
            row_texts(&page_open),
            vec!["<p align=\"center\">", "Hello", "</p>", "end"]
        );
        assert_eq!(page_open.rows[0].x, 0);
        assert_eq!(page_open.rows[1].x, (40 - 5) / 2);
        assert_eq!(page_open.rows[2].x, 0);

        let close_pos = multi.find("</p>").unwrap();
        let page_close = layout(multi, close_pos, 41, 10, false);
        assert_eq!(
            row_texts(&page_close),
            vec!["<p align=\"center\">", "Hello", "</p>", "end"]
        );
        assert_eq!(page_close.rows[0].x, 0);
        assert_eq!(page_close.rows[1].x, (40 - 5) / 2);
        assert_eq!(page_close.rows[2].x, 0);

        // Multi-block `<div align="center">` aligns wrapped Markdown headings
        // (including scaled Kitty headings), paragraphs, and reflowed tables;
        // nested `<p align="right">` overrides the outer alignment.
        let multi_block = concat!(
            "<div align=\"center\">\n\n",
            "# Hi\n\n",
            "Body\n\n",
            "<p align=\"right\">Right</p>\n\n",
            "| A | B |\n",
            "| - | - |\n",
            "| 1 | 2 |\n\n",
            "</div>\n",
            "After",
        );
        let after_pos = multi_block.find("After").unwrap();
        let mb_page = layout(multi_block, after_pos, 41, 20, true);
        let texts = row_texts(&mb_page);
        let heading_idx = texts.iter().position(|t| t == "Hi").unwrap();
        let body_idx = texts.iter().position(|t| t == "Body").unwrap();
        let right_idx = texts.iter().position(|t| t == "Right").unwrap();
        let table_idx = texts.iter().position(|t| t.contains("┃A┃B┃")).unwrap();
        let after_idx = texts.iter().position(|t| t == "After").unwrap();

        // Scaled H1: "Hi" is 2 chars * scale 3 = 6 cells, centered in 40 cols.
        assert_eq!(mb_page.rows[heading_idx].scale, 3);
        assert_eq!(mb_page.rows[heading_idx].x, (40 - 6) / 2);
        assert_eq!(mb_page.rows[body_idx].x, (40 - 4) / 2);
        assert_eq!(mb_page.rows[right_idx].x, 40 - 5);
        assert_eq!(
            mb_page.rows[table_idx].x,
            (40 - mb_page.rows[table_idx].width) / 2
        );
        assert_eq!(mb_page.rows[after_idx].x, 0);

        // Standalone HTML headings align cleanly (including inside
        // blockquotes).
        let html_h = "<h1 align=\"right\">Title</h1>\n\n> <h2 align=\"center\">Sub</h2>\n\nend";
        let h_page = layout(html_h, html_h.len(), 41, 10, false);
        assert_eq!(
            row_texts(&h_page),
            vec!["Title", "", "\u{2502} Sub", "", "end"]
        );
        assert_eq!(h_page.rows[0].x, 40 - 5);
        assert_eq!(h_page.rows[2].x, (40 - 5) / 2);

        // `<figure>` and `<figcaption>` align within centered prose mode too.
        let fig = "<figure align=\"center\">\n<figcaption \
                   align=\"right\">Cap</figcaption>\n</figure>\nend";
        let view = View {
            width: 80,
            height: 10,
            kitty: false,
            explicit_width: false,
            prose: ProseMode::Centered {
                wrap_width: NonZeroU16::new(40).unwrap(),
            },
        };
        let tree = crate::markdown::test_tree(fig);
        let rope = crop::Rope::from(fig);
        let win = view.window(&rope, &tree, fig.len());
        let fig_page = view.page(&win, &tree, Selection::at(fig.len()), Default::default());
        // Prose column is [20, 60]; right-aligned "Cap" (width 3) starts at 57.
        assert_eq!(row_texts(&fig_page), vec!["Cap", "end"]);
        assert_eq!(fig_page.rows[0].x, 20 + (40 - 3));
        assert_eq!(fig_page.rows[1].x, 20);

        // Empty multi-line container stays visible, and mid-line container does
        // not shift the whole line.
        let edge = "<p align=\"center\">\n</p>\nprefix <p align=\"center\">mid</p>\nend";
        let edge_page = layout(edge, edge.len(), 41, 10, false);
        assert_eq!(
            row_texts(&edge_page),
            vec!["<p align=\"center\">", "</p>", "prefix mid", "end"]
        );
        assert_eq!(edge_page.rows[2].x, 0);
    }

    #[test]
    fn html_aligns_block_images_and_respects_color_and_sanitized_tags() {
        use crate::style::Color;
        use crate::style::RgbColor;
        use crate::theme::ThemeColor;

        let dir = tempfile::tempdir().unwrap();
        let img = image::RgbaImage::from_pixel(100, 40, image::Rgba([40, 80, 120, 255]));
        img.save(dir.path().join("logo.png")).unwrap();

        // Block image inside `<p align="center">` centers both image slices and
        // caption; explicit `<img align="right">` overrides container
        // alignment.
        let text = concat!(
            "<p align=\"center\">\n",
            "  <img src=\"logo.png\" alt=\"Logo\" />\n",
            "</p>\n",
            "<p align=\"center\">\n",
            "  <img src=\"logo.png\" alt=\"R\" align=\"right\" />\n",
            "</p>\n",
            "end",
        );
        let mut store = crate::images::ImageStore::synchronous();
        let mut cache = crate::markdown::SyntaxCache::default();
        let mut ctx = crate::layout::ImageContext {
            store: &mut store,
            base_dir: Some(dir.path()),
            cell: crate::images::CellSize {
                width: 10,
                height: 20,
            },
            revealed_inline: None,
            stable_preview: None,
            kitty_graphics: true,
            theme: crate::terminal::TerminalTheme::Dark,
        };
        let page = crate::layout::layout_with_images(
            text,
            Selection::at(text.len()),
            Default::default(),
            41,
            20,
            true,
            &mut cache,
            Some(&mut ctx),
        );
        let slice_xs: Vec<u16> = page
            .rows
            .iter()
            .filter(|r| {
                matches!(
                    r.block_image,
                    Some(crate::layout::BlockImageRow::Slice { .. })
                )
            })
            .map(|r| r.x)
            .collect();
        // Image is 10 cols wide (100px / 10px) and 2 rows tall in 40-col limit.
        assert_eq!(slice_xs, vec![15, 15, 30, 30]);

        // Editing `<img align="right" />` into temporarily incomplete syntax
        // retains its right-aligned preview box without jumping left.
        let complete_img = "<img src=\"logo.png\" align=\"right\" />\n";
        let revealed_page = crate::layout::layout_with_images(
            complete_img,
            Selection::at(complete_img.len() - 2),
            Default::default(),
            41,
            20,
            true,
            &mut cache,
            Some(&mut ctx),
        );
        let mut stable = revealed_page
            .active_block_preview
            .clone()
            .expect("active block preview");
        assert_eq!(stable.align, Some(crate::markdown::HtmlAlign::Right));
        let incomplete_img = "<img src=\"logo.png\" align=\"right\"\n";
        stable.line_end = incomplete_img.len() - 1;
        ctx.stable_preview = Some(&stable);
        let retained_page = crate::layout::layout_with_images(
            incomplete_img,
            Selection::at(incomplete_img.len() - 1),
            Default::default(),
            41,
            20,
            true,
            &mut cache,
            Some(&mut ctx),
        );
        let retained_slice_x = retained_page
            .rows
            .iter()
            .find(|r| {
                matches!(
                    r.block_image,
                    Some(crate::layout::BlockImageRow::Slice { .. })
                )
            })
            .expect("retained preview slice")
            .x;
        assert_eq!(retained_slice_x, 30);

        // HTML `color` attributes apply exact RGB foregrounds via `palette`,
        // nested colors override outer colors, and `bgcolor` / inline CSS
        // `style` / sanitized tags stay unstyled plain text.
        let styled = concat!(
            "<p color=\"#89b4fa\" bgcolor=\"yellow\">",
            "sky <span color=\"RebeccaPurple\" style=\"color: red\">purp</span>",
            "</p>\n",
            "<a href=\"https://example.com\" color=\"cyan\">link</a> ",
            "<small color=\"#0f0\">note</small>\n",
            "<center>C</center> <font color=\"red\">F</font> ",
            "<u>U</u> <section align=\"center\">S</section>\n",
            "end",
        );
        let s_page = layout(styled, styled.len(), 120, 10, false);
        assert_eq!(
            row_texts(&s_page),
            vec![
                "sky purp",
                "link note",
                "<center>C</center> <font color=\"red\">F</font> <u>U</u> <section \
                 align=\"center\">S</section>",
                "end",
            ]
        );
        let glyph_at = |row: usize, ch: &str| {
            s_page.rows[row]
                .glyphs
                .iter()
                .find(|g| g.text == ch)
                .unwrap()
        };
        assert_eq!(
            glyph_at(0, "s").foreground,
            ThemeColor::Color(Color::Rgb(RgbColor(0x89, 0xb4, 0xfa)))
        );
        assert_eq!(glyph_at(0, "s").background, ThemeColor::Inherit);
        assert_eq!(
            glyph_at(0, "p").foreground,
            ThemeColor::Color(Color::Rgb(RgbColor(102, 51, 153)))
        );
        assert_eq!(
            glyph_at(1, "l").foreground,
            ThemeColor::Color(Color::Rgb(RgbColor(0, 255, 255)))
        );
        assert_eq!(
            glyph_at(1, "o").foreground,
            ThemeColor::Color(Color::Rgb(RgbColor(0, 255, 0)))
        );
        // Sanitized tags keep default alignment and inherit colors.
        assert_eq!(s_page.rows[2].x, 0);
        assert_eq!(glyph_at(2, "F").foreground, ThemeColor::Inherit);

        // Nested multiline colors preserve inner element precedence on
        // continuation lines where clipped segments share a start offset.
        let nested_link = "<a href=\"https://example.com\" color=\"red\"><span \
                           color=\"blue\">one\ntwo</span></a>\nend";
        let nl_page = layout(nested_link, nested_link.len(), 80, 10, false);
        assert_eq!(row_texts(&nl_page), vec!["one", "two", "end"]);
        let blue = ThemeColor::Color(Color::Rgb(RgbColor(0, 0, 255)));
        assert_eq!(nl_page.rows[0].glyphs[0].foreground, blue);
        assert_eq!(nl_page.rows[1].glyphs[0].foreground, blue);

        // Mixed-line container tags hide their standalone tag line without
        // leaving an empty row and stay balanced during selection resolution.
        let mixed = "before\n<p>\nHello</p>\nend";
        let mixed_page = layout(mixed, mixed.len(), 41, 10, false);
        assert_eq!(row_texts(&mixed_page), vec!["before", "Hello", "end"]);
        let mixed_tree = crate::markdown::test_tree(mixed);
        let m_p_start = mixed.find("<p>").unwrap();
        let m_p_end = mixed.find("</p>").unwrap() + "</p>".len();
        let h_start = mixed.find("Hello").unwrap();
        let h_end = h_start + "Hello".len();
        assert_eq!(
            crate::markdown::resolve_hidden_selection(
                &mixed_tree,
                mixed,
                h_start,
                h_end,
                mixed.len(),
                mixed.len(),
                None,
                false,
            ),
            (m_p_start, m_p_end)
        );
        assert_eq!(
            crate::markdown::resolve_hidden_selection(
                &mixed_tree,
                mixed,
                h_start,
                h_start + 3,
                mixed.len(),
                mixed.len(),
                None,
                false,
            ),
            (h_start, h_start + 3)
        );

        let mixed_close = "before\n<p>Hello\n</p>\nend";
        let mc_page = layout(mixed_close, mixed_close.len(), 41, 10, false);
        assert_eq!(row_texts(&mc_page), vec!["before", "Hello", "end"]);
        let mc_tree = crate::markdown::test_tree(mixed_close);
        let mc_start = mixed_close.find("<p>").unwrap();
        let mc_end = mixed_close.find("</p>").unwrap() + "</p>".len();
        let mc_h_start = mixed_close.find("Hello").unwrap();
        let mc_h_end = mc_h_start + "Hello".len();
        assert_eq!(
            crate::markdown::resolve_hidden_selection(
                &mc_tree,
                mixed_close,
                mc_h_start,
                mc_h_end,
                mixed_close.len(),
                mixed_close.len(),
                None,
                false,
            ),
            (mc_start, mc_end)
        );

        // Standalone container wrapper lines stay balanced during selection
        // resolution so cutting across one edge never leaves an orphan tag.
        let wrapped = "before\n<div>\nHello\n</div>\nafter";
        let wrapped_tree = crate::markdown::test_tree(wrapped);
        let div_start = wrapped.find("<div>").unwrap();
        let div_end = wrapped.find("</div>").unwrap() + "</div>".len();
        let wh_start = wrapped.find("Hello").unwrap();
        let wh_end = wh_start + "Hello".len();
        assert_eq!(
            crate::markdown::resolve_hidden_selection(
                &wrapped_tree,
                wrapped,
                0,
                wh_end,
                wrapped.len(),
                wrapped.len(),
                None,
                false,
            ),
            (0, div_end)
        );
        assert_eq!(
            crate::markdown::resolve_hidden_selection(
                &wrapped_tree,
                wrapped,
                wh_start,
                wrapped.len(),
                wrapped.len(),
                wrapped.len(),
                None,
                false,
            ),
            (div_start, wrapped.len())
        );
        assert_eq!(
            crate::markdown::resolve_hidden_selection(
                &wrapped_tree,
                wrapped,
                wh_start,
                wh_start + 3,
                wrapped.len(),
                wrapped.len(),
                None,
                false,
            ),
            (wh_start, wh_start + 3)
        );

        // Deeply nested colored spans flatten into disjoint color runs so
        // formatting stays linear instead of quadratic.
        let depth = 400;
        let mut deep = String::new();
        for _ in 0..depth {
            deep.push_str("<span color=\"red\">");
        }
        deep.push_str("hi");
        for _ in 0..depth {
            deep.push_str("</span>");
        }
        let mut cache = crate::markdown::SyntaxCache::default();
        let idx = crate::markdown::parse(&deep, &mut cache);
        // 400 `Style::Inline` spans + 1 merged `Style::Foreground` span.
        assert_eq!(idx.span_count(), depth + 1);

        // Deeply nested aligned containers flatten into disjoint alignment
        // spans so formatting stays linear while inner alignment still wins.
        let mut deep_align = String::new();
        for _ in 0..depth {
            deep_align.push_str("<div align=\"center\">\n");
        }
        deep_align.push_str("hi\n");
        for _ in 0..depth {
            deep_align.push_str("</div>\n");
        }
        let align_idx = crate::markdown::parse(&deep_align, &mut cache);
        // 400 `Style::ContainerLines` spans + 1 merged `Style::Align` span.
        assert_eq!(align_idx.span_count(), depth + 1);

        let nested_align = "<div align=\"center\">\n<p align=\"right\">hi</p>\n</div>\nend";
        let na_page = layout(nested_align, nested_align.len(), 41, 10, false);
        assert_eq!(row_texts(&na_page), vec!["hi", "end"]);
        assert_eq!(na_page.rows[0].x, 40 - 2);

        // Container `color` inherits into Markdown table cells while inner
        // inline colors still override it.
        let tbl_color = concat!(
            "<div color=\"red\">\n\n",
            "| A | <span color=\"blue\">B</span> |\n",
            "| - | - |\n",
            "| 1 | 2 |\n\n",
            "</div>\n",
            "end",
        );
        let tc_page = layout(tbl_color, tbl_color.len(), 40, 10, false);
        let red = ThemeColor::Color(Color::Rgb(RgbColor(255, 0, 0)));
        let header_row = tc_page
            .rows
            .iter()
            .find(|r| r.glyphs.iter().any(|g| g.text == "A"))
            .expect("table header row");
        assert_eq!(
            header_row
                .glyphs
                .iter()
                .find(|g| g.text == "A")
                .unwrap()
                .foreground,
            red
        );
        assert_eq!(
            header_row
                .glyphs
                .iter()
                .find(|g| g.text == "B")
                .unwrap()
                .foreground,
            blue
        );
    }

    #[test]
    fn html_br_splits_mid_line_hides_trailing_and_reveals_on_edit() {
        // Mid-line `<br>` inside `<p align="center">` splits into two centered
        // rows without duplicate blank lines.
        let src = "<p align=\"center\">First<br>Second</p>\nTrail<br>\nNext";
        let page = layout(src, src.len(), 41, 10, false);
        assert_eq!(row_texts(&page), vec!["First", "Second", "Trail", "Next"]);
        assert_eq!(page.rows[0].x, (40 - 5) / 2);
        assert_eq!(page.rows[1].x, (40 - 6) / 2);
        assert_eq!(page.rows[2].x, 0);
        assert_eq!(page.rows[3].x, 0);

        // Moving cursor inside `<br>` reveals the tag on one line.
        let br_pos = src.find("<br>").unwrap();
        let revealed = layout(src, br_pos + 1, 41, 10, false);
        assert_eq!(
            row_texts(&revealed)[0],
            "<p align=\"center\">First<br>Second</p>"
        );

        // Cursor at end of Row 0 (`br_pos`) or start of Row 1 (`br_pos + 4`)
        // keeps the two rows separated in plain text (outside `<p>`).
        let plain = "First<br>Second";
        let p_br = plain.find("<br>").unwrap();
        let at_end = layout(plain, p_br, 41, 10, false);
        assert_eq!(row_texts(&at_end), vec!["First", "Second"]);
        assert_eq!(at_end.caret, (0, 5));

        let at_next = layout(plain, p_br + 4, 41, 10, false);
        assert_eq!(row_texts(&at_next), vec!["First", "Second"]);
        assert_eq!(at_next.caret, (1, 0));

        let inside_br = layout(plain, p_br + 2, 41, 10, false);
        assert_eq!(row_texts(&inside_br), vec!["First<br>Second"]);

        // Standalone `<br>` keeps a single blank row when outside and reveals
        // when cursor moves onto its line.
        let standalone = "<p>\nA\n<br>\nB\n</p>\nend";
        let st_page = layout(standalone, standalone.len(), 41, 10, false);
        assert_eq!(row_texts(&st_page), vec!["A", "", "B", "end"]);
        let st_br = standalone.find("<br>").unwrap();
        let st_rev = layout(standalone, st_br, 41, 10, false);
        assert_eq!(row_texts(&st_rev), vec!["A", "<br>", "B", "end"]);

        // Hidden trailing `<br>` at the end of a standalone container
        // participates in hidden selection resolution so selecting through
        // `Hello` balances both `<br>` and `</div>`.
        let trail_div = "before\n<div>\nHello<br>\n</div>\nafter";
        let trail_tree = crate::markdown::test_tree(trail_div);
        let hello_end = trail_div.find("Hello").unwrap() + "Hello".len();
        let close_end = trail_div.find("</div>").unwrap() + "</div>".len();
        assert_eq!(
            crate::markdown::resolve_hidden_selection(
                &trail_tree,
                trail_div,
                0,
                hello_end,
                trail_div.len(),
                trail_div.len(),
                None,
                false,
            ),
            (0, close_end)
        );

        // Trailing `<br>` immediately before hidden closing tags (`</p>`,
        // `</span>`, etc.) does not emit an extra blank row, while consecutive
        // `<br><br>` before `</p>` still preserves its intentional blank row.
        let trail_close = "<p>Hello<br></p>\nNext";
        let tc_page = layout(trail_close, trail_close.len(), 41, 10, false);
        assert_eq!(row_texts(&tc_page), vec!["Hello", "Next"]);
        let tc_end = trail_close.find('\n').unwrap();
        let tc_caret = layout(trail_close, tc_end, 41, 10, false);
        assert_eq!(row_texts(&tc_caret), vec!["Hello", "Next"]);
        assert_eq!(tc_caret.caret, (0, 5));

        // Trailing horizontal whitespace before or after hidden closing tags
        // does not prevent a trailing `<br>` from collapsing into a hard
        // break, while preserving the literal spaces on the line.
        let trail_ws = "<p>Hello<br></p>  \nNext";
        let tw_page = layout(trail_ws, trail_ws.len(), 41, 10, false);
        assert_eq!(row_texts(&tw_page), vec!["Hello  ", "Next"]);
        let tw_tree = crate::markdown::test_tree(trail_ws);
        let tw_h_start = trail_ws.find("Hello").unwrap();
        let tw_h_end = tw_h_start + "Hello".len();
        let tw_p_start = trail_ws.find("<p>").unwrap();
        let tw_p_end = trail_ws.find("</p>").unwrap() + "</p>".len();
        assert_eq!(
            crate::markdown::resolve_hidden_selection(
                &tw_tree,
                trail_ws,
                tw_h_start,
                tw_h_end,
                trail_ws.len(),
                trail_ws.len(),
                None,
                false,
            ),
            (tw_p_start, tw_p_end)
        );

        let inner_trail_ws = "<p>Hello<br>  </p>\nNext";
        let itw_page = layout(inner_trail_ws, inner_trail_ws.len(), 41, 10, false);
        assert_eq!(row_texts(&itw_page), vec!["Hello  ", "Next"]);
        let itw_tree = crate::markdown::test_tree(inner_trail_ws);
        let itw_h_start = inner_trail_ws.find("Hello").unwrap();
        let itw_p_start = inner_trail_ws.find("<p>").unwrap();
        let itw_close_start = inner_trail_ws.find("</p>").unwrap();
        let itw_p_end = itw_close_start + "</p>".len();
        assert_eq!(
            crate::markdown::resolve_hidden_selection(
                &itw_tree,
                inner_trail_ws,
                itw_h_start,
                itw_close_start,
                inner_trail_ws.len(),
                inner_trail_ws.len(),
                None,
                false,
            ),
            (itw_p_start, itw_p_end)
        );

        let trail_double = "<p>Hello<br><br></p>\nNext";
        let td_page = layout(trail_double, trail_double.len(), 41, 10, false);
        assert_eq!(row_texts(&td_page), vec!["Hello", "", "Next"]);

        let only_br = "<p><br></p>\nNext";
        let ob_page = layout(only_br, only_br.len(), 41, 10, false);
        assert_eq!(row_texts(&ob_page), vec!["", "Next"]);

        let multi_trail = "<p align=\"center\">First<br>Second<br></p>\nNext";
        let mt_page = layout(multi_trail, multi_trail.len(), 41, 10, false);
        assert_eq!(row_texts(&mt_page), vec!["First", "Second", "Next"]);
        assert_eq!(mt_page.rows[0].x, (40 - 5) / 2);
        assert_eq!(mt_page.rows[1].x, (40 - 6) / 2);

        // Consecutive `<br><br>` at a physical line end preserves its
        // intentional blank row.
        let consec_eol = "Hello<br><br>\nNext";
        let ce_page = layout(consec_eol, consec_eol.len(), 41, 10, false);
        assert_eq!(row_texts(&ce_page), vec!["Hello", "", "Next"]);

        // Visually trailing `<br>` before hidden closing tag(s) participates in
        // hidden selection resolution so dragging through `Hello` balances the
        // full wrapped element (including nested closing tags).
        let trail_p = "before\n<p>Hello<br></p>\nafter";
        let trail_p_tree = crate::markdown::test_tree(trail_p);
        let tp_h_start = trail_p.find("Hello").unwrap();
        let tp_h_end = tp_h_start + "Hello".len();
        let tp_p_start = trail_p.find("<p>").unwrap();
        let tp_p_end = trail_p.find("</p>").unwrap() + "</p>".len();
        assert_eq!(
            crate::markdown::resolve_hidden_selection(
                &trail_p_tree,
                trail_p,
                0,
                tp_h_end,
                trail_p.len(),
                trail_p.len(),
                None,
                false,
            ),
            (0, tp_p_end)
        );
        assert_eq!(
            crate::markdown::resolve_hidden_selection(
                &trail_p_tree,
                trail_p,
                tp_h_start,
                tp_h_end,
                trail_p.len(),
                trail_p.len(),
                None,
                false,
            ),
            (tp_p_start, tp_p_end)
        );

        let nested_trail = "before\n<p><b>Hello<br></b></p>\nafter";
        let nt_page = layout(nested_trail, nested_trail.len(), 41, 10, false);
        assert_eq!(row_texts(&nt_page), vec!["before", "Hello", "after"]);
        let nt_tree = crate::markdown::test_tree(nested_trail);
        let nt_h_end = nested_trail.find("Hello").unwrap() + "Hello".len();
        let nt_p_end = nested_trail.find("</p>").unwrap() + "</p>".len();
        assert_eq!(
            crate::markdown::resolve_hidden_selection(
                &nt_tree,
                nested_trail,
                0,
                nt_h_end,
                nested_trail.len(),
                nested_trail.len(),
                None,
                false,
            ),
            (0, nt_p_end)
        );

        // Literal spaces before `<br>` remain raw editable text rather than
        // collapsing HTML whitespace across wrap boundaries.
        let ws_br = "ABC <br>DEF";
        let ws_page = layout(ws_br, ws_br.len(), 4, 10, false);
        assert_eq!(row_texts(&ws_page), vec!["ABC", "", "DEF"]);

        // When table reflow falls back to raw lines, `<br>` stays literal
        // instead of breaking the table row across visual lines.
        let fallback_tbl = "| ABCDEFGHIJ | B |\n| - | - |\n| X<br>Y | ABCDEFGHIJ |";
        let fb_page = layout(fallback_tbl, 0, 20, 10, false);
        assert_eq!(
            row_texts(&fb_page),
            vec![
                "| ABCDEFGHIJ | B |",
                "| - | - |",
                "| X<br>Y |",
                "ABCDEFGHIJ |"
            ]
        );

        // Same-line HTML wrappers around an aligned `<img>` still respect the
        // image's `align` attribute when the image is the sole visible content
        // on the row, while mixed text keeps the container's alignment.
        let wrapped_img = concat!(
            "<p><img src=\"logo.png\" align=\"right\"></p>\n",
            "<p align=\"left\"><img src=\"logo.png\" align=\"right\"></p>\n",
            "<p><img src=\"logo.png\" align=\"right\"> caption</p>\n",
            "end",
        );
        let img_page = layout(wrapped_img, wrapped_img.len(), 41, 10, false);
        let r0 = &img_page.rows[0];
        assert_eq!(r0.inline_images.len(), 1);
        assert_eq!(r0.x, 40 - r0.width);
        assert_eq!(r0.inline_images[0].x, r0.x);

        let r1 = &img_page.rows[1];
        assert_eq!(r1.inline_images.len(), 1);
        assert_eq!(r1.x, 40 - r1.width);
        assert_eq!(r1.inline_images[0].x, r1.x);

        let r2 = &img_page.rows[2];
        assert_eq!(r2.inline_images.len(), 1);
        assert_eq!(r2.x, 0);

        // Consecutive standalone HTML containers expand the viewport window
        // past hidden tag lines so tall screens never underfill.
        let mut many_divs = String::new();
        for i in 0..90 {
            many_divs.push_str(&format!("<div>\nrow {i}\n</div>\n"));
        }
        let many_tree = crate::markdown::test_tree(&many_divs);
        let rope = crop::Rope::from(many_divs.as_str());
        let tall_view = crate::layout::View {
            width: 40,
            height: 30,
            kitty: false,
            explicit_width: false,
            prose: crate::layout::ProseMode::FullWidth,
        };
        let top_win = tall_view.window(&rope, &many_tree, 0);
        let top_page = tall_view.page(&top_win, &many_tree, Selection::at(0), Default::default());
        assert!(
            top_page.rows.len() >= usize::from(tall_view.height) * 2,
            "expected window to fill past viewport height, got {} rows",
            top_page.rows.len()
        );
        let bot_offset = many_divs.len();
        let bot_win = tall_view.window(&rope, &many_tree, bot_offset);
        let bot_page = tall_view.page(
            &bot_win,
            &many_tree,
            Selection::at(bot_offset),
            Default::default(),
        );
        assert!(
            bot_page.rows.len() >= usize::from(tall_view.height) * 2,
            "expected upward window to fill past viewport height, got {} rows",
            bot_page.rows.len()
        );

        // Explicit HTML `color` on adjacent links (and colored containers)
        // overrides a custom theme's link color even when adjacent color runs
        // are merged.
        let adj_links = concat!(
            "<a href=\"https://a.example\" color=\"red\">one</a>",
            "<a href=\"https://b.example\" color=\"red\">two</a>\n",
            "<div color=\"red\">\n\n",
            "[three](https://c.example)\n\n",
            "</div>\n",
            "end",
        );
        let adj_tree = crate::markdown::test_tree(adj_links);
        let mut themed = crate::theme::Theme::default();
        themed.markdown.link = crate::theme::ThemeColor::Color(crate::style::Color::Ansi(
            crate::style::AnsiColor::Blue,
        ));
        let themed_md = crate::markdown::viewport_markdown(
            &adj_tree,
            adj_links,
            0..adj_links.len(),
            adj_links.len(),
            adj_links.len(),
            None,
            false,
            None,
            &themed,
        );
        let red = crate::theme::ThemeColor::Color(crate::style::Color::Rgb(
            crate::style::RgbColor(255, 0, 0),
        ));
        for word in ["one", "two", "three"] {
            let pos = adj_links.find(word).unwrap();
            assert_eq!(
                themed_md.formats[pos].foreground, red,
                "expected `{word}` to keep explicit red foreground under custom link theme"
            );
        }

        // Quoted and listed tables are excluded from table reflow; `<br>`
        // inside them stays literal instead of splitting the raw table row.
        let quoted_tbl = "> | A<br>B | C |\n> | - | - |\n> | 1 | 2 |";
        let qt_page = layout(quoted_tbl, quoted_tbl.len(), 40, 10, false);
        assert_eq!(
            row_texts(&qt_page),
            vec![
                "\u{2502} | A<br>B | C |",
                "\u{2502} | - | - |",
                "\u{2502} | 1 | 2 |",
            ]
        );

        let listed_tbl = "- | A<br>B | C |\n  | - | - |\n  | 1 | 2 |";
        let lt_page = layout(listed_tbl, listed_tbl.len(), 40, 10, false);
        assert_eq!(
            row_texts(&lt_page),
            vec!["\u{2022} | A<br>B | C |", "  | - | - |", "  | 1 | 2 |",]
        );

        // Partial selections crossing one standalone HTML container boundary
        // reveal both container tags in either direction, while strictly
        // interior and full-container selections keep both tags hidden.
        let partial_div = "before\n<div>\nHello\n</div>\nafter";
        let p_tree = crate::markdown::test_tree(partial_div);
        let p_rope = crop::Rope::from(partial_div);
        let p_view = crate::layout::View {
            width: 40,
            height: 10,
            kitty: false,
            explicit_width: false,
            prose: crate::layout::ProseMode::FullWidth,
        };
        let p_win = p_view.window(&p_rope, &p_tree, 0);
        let hel_end = partial_div.find("Hello").unwrap() + 3;
        let llo_start = partial_div.find("Hello").unwrap() + 2;
        let div_start = partial_div.find("<div>").unwrap();
        let div_end = partial_div.find("</div>").unwrap() + "</div>".len();

        let cross_open = p_view.page(
            &p_win,
            &p_tree,
            Selection {
                anchor: 0,
                cursor: hel_end,
                drag_reveal: None,
            },
            Default::default(),
        );
        assert_eq!(
            row_texts(&cross_open),
            vec!["before", "<div>", "Hello", "</div>", "after"]
        );

        let cross_close = p_view.page(
            &p_win,
            &p_tree,
            Selection {
                anchor: llo_start,
                cursor: partial_div.len(),
                drag_reveal: None,
            },
            Default::default(),
        );
        assert_eq!(
            row_texts(&cross_close),
            vec!["before", "<div>", "Hello", "</div>", "after"]
        );

        let full_div = p_view.page(
            &p_win,
            &p_tree,
            Selection {
                anchor: div_start,
                cursor: div_end,
                drag_reveal: None,
            },
            Default::default(),
        );
        assert_eq!(row_texts(&full_div), vec!["before", "Hello", "after"]);

        // Collapsed `<details>` blocks containing standalone `<div>` tags do
        // not double-count hidden lines during viewport window expansion.
        let mut details_divs = String::new();
        for i in 0..300 {
            details_divs.push_str(&format!(
                "<details>\n<summary>S {i}</summary>\n<div>\nbody {i}\n</div>\n</details>\n"
            ));
        }
        let dd_tree = crate::markdown::test_tree(&details_divs);
        let dd_rope = crop::Rope::from(details_divs.as_str());
        let dd_view = crate::layout::View {
            width: 40,
            height: 24,
            kitty: false,
            explicit_width: false,
            prose: crate::layout::ProseMode::FullWidth,
        };
        let dd_top = dd_view.window(&dd_rope, &dd_tree, 0);
        assert!(
            dd_top.text.len() < details_divs.len() / 2,
            "collapsed details with inner divs should keep top window bounded (got {} of {} bytes)",
            dd_top.text.len(),
            details_divs.len()
        );
        let dd_bot = dd_view.window(&dd_rope, &dd_tree, details_divs.len());
        assert!(
            dd_bot.text.len() < details_divs.len() / 2,
            "collapsed details with inner divs should keep bottom window bounded (got {} of {} \
             bytes)",
            dd_bot.text.len(),
            details_divs.len()
        );
    }
}
