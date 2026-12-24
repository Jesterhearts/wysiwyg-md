use std::ops::Range;

use ratatui::style::Color;
use ratatui::style::Modifier;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::Selection;
use crate::find::Highlights;
use crate::markdown::Index;
use crate::markdown::Link;
use crate::markdown::Preview;
use crate::markdown::Target;
use crate::markdown::Visibility;

mod table;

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
    end: usize,
    width: u16,
    wrapped: bool,
    // On a wrapped table line the insertion point can precede the border.
    table_end_x: Option<u16>,
    pub break_highlight: Option<(u16, BreakHighlight)>,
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
        }
    }

    pub fn home(&self) -> usize {
        self.wrap_start.unwrap_or_else(|| self.hit(0))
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
    pub rows: Vec<Row<'a>>,
    pub caret: (usize, u16),
    active_match_rows: Option<(usize, usize)>,
    groups: Vec<(usize, usize)>,
    pub contains_cursor: bool,
}

// A line or reflowed table can occupy several rows. Local row numbers
// change as the window moves, so remember the source and row within it.
#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub struct Anchor {
    pub offset: usize,
    row: usize,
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

impl View {
    pub fn window(
        self,
        text: &crop::Rope,
        index: &Preview,
        focus: usize,
    ) -> Window {
        // Leave space on both sides for a wheel step and vertical movement.
        // Include whole tables because column widths depend on every row.
        let margin = usize::from(self.height) + 4;
        let center = index.table_at(focus);
        let first = text.line_of_byte(center.start).saturating_sub(margin);
        let last = text.line_of_byte(center.end) + margin;
        let start = text.byte_of_line(first);
        // Exclude the last terminator so layout does not start another row
        // that could belong to a table outside the window.
        let end = if last < text.line_len() {
            text.byte_of_line(last) + text.line(last).byte_len()
        } else {
            text.byte_len()
        };
        let start = index.table_at(start).start;
        let end = index.table_at(end).end;
        Window {
            text: text.byte_slice(start..end).to_string(),
            start,
        }
    }

    pub fn page<'a>(
        self,
        window: &'a Window,
        index: &Preview,
        selection: Selection,
        highlights: Highlights<'_>,
    ) -> Page<'a> {
        let range = window.start..window.start + window.text.len();
        rows(
            &window.text,
            selection,
            highlights,
            self,
            &index.window(range.clone()),
            range,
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
    let index = crate::markdown::parse(text, cache);
    rows(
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
    )
}

pub(super) fn has_match(
    matches: &[Range<usize>],
    range: Range<usize>,
) -> bool {
    let index = matches.partition_point(|m| m.end <= range.start);
    matches.get(index).is_some_and(|m| m.start < range.end)
}

#[derive(Clone, Copy, PartialEq)]
enum BreakKind {
    None,
    // A single ASCII space is consumed when a line wraps at it so the next
    // visual row starts flush at column 0.
    Space,
    // Other breakable whitespace (such as tabs) stays visible on the row and
    // wraps immediately after it.
    Whitespace,
}

struct LineGlyph<'a> {
    glyph: Glyph<'a>,
    end_offset: usize,
    cells: u16,
    is_caret: bool,
    break_kind: BreakKind,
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

fn overlaps_active(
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

fn rows<'a>(
    text: &'a str,
    selection: Selection,
    highlights: Highlights<'_>,
    view: View,
    index: &Index,
    window: Range<usize>,
) -> Page<'a> {
    let cursor = selection.cursor;
    let selected = selection.range();
    let first = highlights
        .matches
        .partition_point(|r| r.end <= window.start);
    let rest = &highlights.matches[first..];
    let count = rest.partition_point(|r| r.start < window.end);
    let window_matches = &rest[..count];
    let markdown = index.formats(
        text,
        window.clone(),
        selection.drag_reveal.unwrap_or(cursor),
        highlights.active,
    );
    let formats = markdown.formats;
    let links = markdown.links;
    let mut tables = markdown.tables.into_iter().peekable();
    let mut rows = Vec::new();
    let mut groups = vec![(window.start, 0)];
    let mut caret = (0, 0);
    let mut active_match_rows = None;
    // During a mouse drag, highlights.active is only retained to keep
    // Markdown delimiters stationary and must not pull the viewport back to
    // the previous match.
    let follow_active = selection
        .drag_reveal
        .is_none()
        .then_some(highlights.active)
        .flatten();
    // Keep the last column free for the insertion point at end of line.
    let limit = view.width.saturating_sub(1).max(1);
    let mut line = LineWrapper::new(formats[window.start].heading, view);
    let mut table_tail: Option<Row<'a>> = None;
    let mut input = text
        .grapheme_indices(true)
        .map(|(i, s)| (window.start + i, s))
        .peekable();
    while let Some((i, raw)) = input.next() {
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
            table_tail = table.rows.pop();
            rows.extend(table.rows);
            while input.next_if(|(offset, _)| *offset < range.end).is_some() {}
            continue;
        }
        let format = formats[i];
        if raw.ends_with('\n') {
            let mut row = table_tail.take().unwrap_or_else(|| {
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
            if cursor == i && row.table_end_x.is_none() {
                caret = (rows.len(), row.width);
            }
            row.end = i;
            rows.push(row);
            groups.push((i + raw.len(), rows.len()));
            line.reset(formats[i + raw.len()].heading, view);
            continue;
        }
        let end_offset = i + raw.len();
        if format.is_hidden() {
            line.push_hidden(i, end_offset, format.visibility, cursor == i);
            continue;
        }
        let number = format.list_number.map(|n| n.to_string());
        let digits = number.iter().flat_map(|s| s.bytes()).map(|b| {
            let digit = (b - b'0') as usize;
            &"0123456789"[digit..=digit]
        });
        // Each generated digit wraps like ordinary text but hits the same
        // source marker.
        let original = number.is_none().then_some(raw);
        let matched = has_match(window_matches, i..end_offset);
        for (position, symbol) in original.into_iter().chain(digits).enumerate() {
            let mut symbol = printable(symbol);
            let mut cells = symbol.width() as u16 * line.scale;
            if cells > limit {
                symbol = "?";
                cells = line.scale;
            }
            let break_kind = if number.is_none() {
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
    let mut row = table_tail.take().unwrap_or_else(|| {
        line.finish(
            view,
            rows.len(),
            &mut caret,
            follow_active,
            &mut active_match_rows,
        )
    });
    if cursor == window.end && row.table_end_x.is_none() {
        caret = (rows.len(), row.width);
    }
    row.end = window.end;
    rows.push(row);
    Page {
        source: text,
        start: window.start,
        rows,
        caret,
        active_match_rows,
        links,
        groups,
        contains_cursor: (window.start..=window.end).contains(&cursor),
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
    pub fn page_jump(
        &self,
        down: bool,
        height: u16,
    ) -> (usize, u16) {
        let (row, x) = self.caret;
        // Keep one row of context unless only one row fits.
        let target = if down {
            self.visible(row, height)
                .last()
                .map_or(row, |(i, _, _)| i)
                .max(row + 1)
                .min(self.rows.len() - 1)
        } else {
            self.first_visible_above(row, height)
                .min(row.saturating_sub(1))
        };
        (target, x)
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
        match self.groups.get(group) {
            Some(&(offset, first)) if offset == anchor.offset => {
                (first + anchor.row).min(self.rows.len() - 1)
            }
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
