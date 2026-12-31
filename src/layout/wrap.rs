use std::ops::Range;

use super::BreakHighlight;
use super::ColumnLayout;
use super::DetailsContext;
use super::Glyph;
use super::GlyphText;
use super::ImageContext;
use super::ImageLabelKind;
use super::InlineImageSpan;
use super::Page;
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
use crate::markdown::Formats;
use crate::markdown::Index;
use crate::markdown::Preview;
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

fn wide_block_shift(
    rows: &[Row<'_>],
    cols: ColumnLayout,
) -> u16 {
    let max_width = rows.iter().map(|r| r.width).max().unwrap_or(0);
    cols.wide_block_x(max_width)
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
    preview: Option<&'a Preview>,
}

/// Mutable output accumulated across Stage 2 block layout functions.
struct LayoutOutput<'a> {
    rows: Vec<Row<'a>>,
    groups: Vec<(usize, usize)>,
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
    mut row: Row<'a>,
    ctx: &LayoutContext<'_>,
    out: &mut LayoutOutput<'a>,
) {
    row.shift_x(ctx.cols.prose_margin);
    out.rows.push(row);
}

fn layout_details<'a>(
    range: Range<usize>,
    mut row: Row<'a>,
    newline: Option<Range<usize>>,
    ctx: &LayoutContext<'_>,
    out: &mut LayoutOutput<'a>,
) {
    row.shift_x(ctx.cols.prose_margin);
    if (range.start..=range.end).contains(&ctx.cursor) {
        out.caret = (out.rows.len(), ctx.cols.prose_margin);
    }
    if overlaps_active(ctx.follow_active, range.start, range.end) {
        record_active_row(&mut out.active_match_rows, out.rows.len());
    }
    finish_block_tail(row, range.end, newline, ctx, out);
}

fn layout_hidden_line<'a>(
    range: Range<usize>,
    ends_with_newline: bool,
    at_eof: bool,
    ctx: &LayoutContext<'_>,
    out: &mut LayoutOutput<'a>,
) {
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
    range_end: usize,
    mut table: table::Table<'a>,
    newline: Option<Range<usize>>,
    ctx: &LayoutContext<'_>,
    out: &mut LayoutOutput<'a>,
) {
    let dx = wide_block_shift(&table.rows, ctx.cols);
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
    finish_block_tail(tail, range_end, newline, ctx, out);
}

fn layout_collapsed_block_image<'a>(
    line_range: Range<usize>,
    mut rows: Vec<Row<'a>>,
    newline: Option<Range<usize>>,
    ctx: &LayoutContext<'_>,
    out: &mut LayoutOutput<'a>,
) {
    let dx = wide_block_shift(&rows, ctx.cols);
    for row in &mut rows {
        row.shift_x(dx);
    }
    if (line_range.start..=line_range.end).contains(&ctx.cursor) {
        out.caret = (out.rows.len(), dx);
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
    lines: Vec<SourceLine<'a>>,
    mut preview_rows: Vec<Row<'a>>,
    ctx: &LayoutContext<'_>,
    out: &mut LayoutOutput<'a>,
) {
    let first_row = out.rows.len();
    let count = lines.len();
    for (idx, line) in lines.into_iter().enumerate() {
        let is_last = idx + 1 == count;
        let line_first = out.rows.len();
        let newline = line.newline.clone();
        let line_end = line.content.end;
        layout_source_line(line, ctx.prose_view, ctx.cols.prose_limit, ctx, out);
        let end_row = out.rows.len();
        shift_rows(
            &mut out.rows,
            line_first..end_row,
            ctx.cols.prose_margin,
            &mut out.caret,
        );
        if is_last {
            let dx = wide_block_shift(&preview_rows, ctx.cols);
            for row in &mut preview_rows {
                row.shift_x(dx);
            }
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
    let first_row = out.rows.len();
    for line in lines {
        let line_end = line.content.end;
        let newline = line.newline.clone();
        layout_source_line(line, ctx.full_view, ctx.cols.full_limit, ctx, out);
        if let Some(nl) = newline {
            out.groups.push((nl.end, out.rows.len()));
        } else if line_end < ctx.window_end {
            out.groups.push((line_end, out.rows.len()));
        }
    }
    let range = first_row..out.rows.len();
    if range.is_empty() || !ctx.cols.centered {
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
            // Bounded scan up to MAX_CACHED_WINDOW_CODE_BYTES with early exit
            // at full_limit (no cache). Code blocks above that byte limit
            // return full_limit so they render at full terminal width (column
            // 0), keeping edits O(viewport) and preventing horizontal shifts
            // on scroll.
            let full_max = ctx.preview.map_or(0, |prev| {
                prev.code_block_width(cb_range, ctx.full_view.explicit_width, ctx.cols.full_limit)
            });
            full_max.max(window_max).min(ctx.cols.full_limit)
        }
        WideBlockKind::DisplayMath { .. } | WideBlockKind::FallbackTable => {
            window_max.min(ctx.cols.full_limit)
        }
    };
    let dx = ctx.cols.wide_block_x(block_width);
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
    layout_source_line(line, ctx.prose_view, ctx.cols.prose_limit, ctx, out);
    let end_row = out.rows.len();
    shift_rows(
        &mut out.rows,
        first_row..end_row,
        ctx.cols.prose_margin,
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
    ctx: &LayoutContext<'_>,
    out: &mut LayoutOutput<'a>,
) {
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
    ) {
        match item {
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
}

#[allow(clippy::too_many_arguments)]
pub(super) fn rows<'a>(
    text: &'a str,
    selection: Selection,
    highlights: Highlights<'_>,
    view: View,
    index: &Index,
    preview: Option<&Preview>,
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
    let markdown = index.formats_for_selection_with_theme(
        text,
        window.clone(),
        reveal_cursor,
        reveal_anchor,
        highlights.active,
        view.kitty,
        theme,
    );
    let formats = markdown.formats;
    let links = markdown.links;
    let tasks = markdown.tasks;
    let code_blocks = markdown.code_blocks;
    let cols = ColumnLayout::new(view.width, view.prose);
    let full_view = View {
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
                misspellings_in_window(text, window.start, index.no_spell(), checker)
            } else {
                let merged = merge_sorted_ranges(index.no_spell(), &planned_details.hidden_ranges);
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
    let active_preview_key = planned.active_preview_key;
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
        preview,
    };
    let mut out = LayoutOutput {
        rows: Vec::new(),
        groups: vec![(window.start, 0)],
        caret: (0, 0),
        active_match_rows: None,
        active_preview_rows: None,
        wrapper: LineWrapper::new(None, prose_view),
    };

    for block in blocks {
        match block {
            LayoutBlock::DetailsPreview { row } => layout_details_preview(row, &ctx, &mut out),
            LayoutBlock::Details {
                range,
                row,
                newline,
            } => layout_details(range, row, newline, &ctx, &mut out),
            LayoutBlock::HiddenLine {
                range,
                ends_with_newline,
                at_eof,
            } => layout_hidden_line(range, ends_with_newline, at_eof, &ctx, &mut out),
            LayoutBlock::ReflowedTable {
                range_end,
                table,
                newline,
            } => {
                layout_reflowed_table(range_end, table, newline, &ctx, &mut out);
            }
            LayoutBlock::CollapsedBlockImage {
                line_range,
                rows,
                newline,
            } => layout_collapsed_block_image(line_range, rows, newline, &ctx, &mut out),
            LayoutBlock::RevealedBlockImage {
                line_range,
                lines,
                preview_rows,
            } => layout_revealed_block_image(line_range, lines, preview_rows, &ctx, &mut out),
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
        revealed_details_headers,
        links,
        tasks,
        image_hits,
        decode_keys,
        active_preview_key,
        cols,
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
        let index = tab.document.preview(&mut editor.syntax);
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
        let index = tab.document.preview(&mut editor.syntax);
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
        let index = tab.document.preview(&mut dbl.syntax);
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
        let mut cache = crate::markdown::SyntaxCache::default();
        let preview = crate::markdown::Preview::new(text, &mut cache);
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
        let tiny_preview = crate::markdown::Preview::new("# Hi", &mut cache);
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
        let mut cache = crate::markdown::SyntaxCache::default();
        let preview = crate::markdown::Preview::new(text, &mut cache);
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
        let mut page = view.page_with_images(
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
        let mut cache = crate::markdown::SyntaxCache::default();
        let preview = crate::markdown::Preview::new(text, &mut cache);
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
        let mut cache = crate::markdown::SyntaxCache::default();
        let mut doc = crate::document::Document::new(doc_text.clone());

        // Full-width layout keeps all code block rows at column 0.
        let full_view = View {
            prose: ProseMode::FullWidth,
            ..view
        };
        {
            let preview = doc.preview(&mut cache);
            let full_window = full_view.window(&doc.text, preview, 0);
            let full_page =
                full_view.page(&full_window, preview, Selection::at(0), Default::default());
            assert_eq!(full_page.rows[2].x, 0);
        }

        let expected_x = (100 - 70) / 2;
        {
            let preview = doc.preview(&mut cache);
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
        let preview = doc.preview(&mut cache);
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
        let giant_preview = giant_doc.preview(&mut cache);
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
        let mut cache = crate::markdown::SyntaxCache::default();
        let preview = crate::markdown::Preview::new(text, &mut cache);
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
        let mut cache = crate::markdown::SyntaxCache::default();
        let preview = crate::markdown::Preview::new(text, &mut cache);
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
        let mut cache = crate::markdown::SyntaxCache::default();
        let preview = crate::markdown::Preview::new(&text, &mut cache);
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
        let mut cache = crate::markdown::SyntaxCache::default();
        let preview = crate::markdown::Preview::new(text, &mut cache);
        let rope = crop::Rope::from(text);
        let window = view.window(&rope, &preview, 0);
        let mut store = crate::images::ImageStore::synchronous();
        let cell = crate::images::CellSize {
            width: 10,
            height: 20,
        };
        let mut page = {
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
}
