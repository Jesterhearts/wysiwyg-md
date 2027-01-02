use std::ops::Range;
use std::sync::Arc;

use unicode_segmentation::UnicodeSegmentation;

use super::BreakHighlight;
use super::Glyph;
use super::GlyphText;
use super::Row;
use super::has_match;
use super::is_breakable_whitespace;
use super::printable;
use super::width::measure_glyph;
use crate::markdown::FormatText;
use crate::markdown::Formats;
use crate::selection::Selection;

pub(super) struct Table<'a> {
    pub rows: Vec<Row<'a>>,
    pub caret: Option<(usize, u16)>,
    pub active_rows: Option<(usize, usize)>,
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

struct Line<'a> {
    start: usize,
    end: usize,
    width: usize,
    cells: Vec<Cell<'a>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CellSpace {
    None,
    /// Literal source whitespace that can be trimmed as pipe padding or broken
    /// across wrapped lines.
    Padding,
    /// Decoded breakable whitespace entity (such as `&#32;`) that can break
    /// across wrapped lines without being trimmed as pipe padding.
    Breakable,
    /// Explicit HTML `<br>` hard break forcing a new visual line inside the
    /// cell.
    HardBreak,
}

struct CellGlyph<'a> {
    glyph: Glyph<'a>,
    active: bool,
    space: CellSpace,
}

struct Cell<'a> {
    range: Range<usize>,
    content_end: usize,
    glyphs: Vec<CellGlyph<'a>>,
}

#[derive(Clone, Copy, PartialEq)]
enum CellLayout {
    Left,
    Center,
    Right,
    Delimiter,
}

fn alignment(delimiter: &Cell<'_>) -> CellLayout {
    let markers = &delimiter.glyphs;
    if markers.last().is_none_or(|g| g.glyph.text != ":") {
        CellLayout::Left
    } else if markers.first().is_some_and(|g| g.glyph.text == ":") {
        CellLayout::Center
    } else {
        CellLayout::Right
    }
}

// The parser identifies the table, but its cell events omit the delimiter
// row, extra cells and source padding. Keep those offsets for editing.
#[allow(clippy::too_many_arguments)]
fn parse_line<'a>(
    source: &'a str,
    start: usize,
    formats: &Formats,
    selected: &Range<usize>,
    matches: &[Range<usize>],
    misspellings: &[Range<usize>],
    active_match: Option<&Range<usize>>,
    explicit_width: bool,
) -> Line<'a> {
    let end = start + source.len();
    let mut width = 0;
    let mut cells = Vec::new();
    let mut cell = Cell {
        range: start..end,
        content_end: end,
        glyphs: Vec::new(),
    };
    let mut iter = source.grapheme_indices(true).peekable();
    let mut escaped = false;
    while let Some((i, raw)) = iter.next() {
        let offset = start + i;
        // GFM section 4.10 treats any pipe immediately preceded by `\` as
        // escaped during table cell splitting, even after an even backslash
        // run (`\\|`).
        let pipe = raw == "|" && !escaped;
        escaped = raw == "\\";
        if pipe {
            width += 1;
            cell.range.end = offset;
            cell.content_end = offset;
            if !cells.is_empty() || !source[..i].trim().is_empty() {
                cells.push(cell);
            }
            cell = Cell {
                range: offset + 1..end,
                content_end: end,
                glyphs: Vec::new(),
            };
        } else if !formats[offset].is_hidden() {
            let format = formats[offset];
            if let FormatText::LineBreak(source_len) = format.text {
                let break_end = offset + usize::from(source_len);
                let mut consumed = offset + raw.len();
                while let Some((next_i, next_raw)) =
                    iter.next_if(|(next_i, _)| start + *next_i < break_end)
                {
                    escaped = next_raw == "\\";
                    consumed = start + next_i + next_raw.len();
                }
                let span = offset..consumed;
                cell.glyphs.push(CellGlyph {
                    glyph: Glyph {
                        text: GlyphText::Borrowed(""),
                        x: 0,
                        width: 0,
                        explicit_width: None,
                        offset,
                        source_end: span.end,
                        modifiers: format.modifiers,
                        script: None,
                        foreground: format.foreground,
                        background: format.background,
                        underline_color: format.underline_color,
                        selected: selected.start < span.end && span.start < selected.end,
                        matched: has_match(matches, span.clone()),
                        misspelled: false,
                    },
                    active: active_match.is_some_and(|m| m.start < span.end && span.start < m.end),
                    space: CellSpace::HardBreak,
                });
                continue;
            }
            let (glyph_offset, text, span, match_range, space) = match format.text {
                FormatText::Entity(entity) => {
                    let entity_end = offset + usize::from(entity.source_len);
                    let mut consumed = offset + raw.len();
                    while let Some((next_i, next_raw)) =
                        iter.next_if(|(next_i, _)| start + *next_i < entity_end)
                    {
                        escaped = next_raw == "\\";
                        consumed = start + next_i + next_raw.len();
                    }
                    let space = if is_breakable_whitespace(entity.text.as_str()) {
                        CellSpace::Breakable
                    } else {
                        CellSpace::None
                    };
                    (
                        offset,
                        GlyphText::Inline(entity.text),
                        offset..consumed,
                        offset..consumed,
                        space,
                    )
                }
                FormatText::Escaped { prefix_len } => {
                    let escape_start = offset.saturating_sub(usize::from(prefix_len));
                    let span = escape_start..offset + raw.len();
                    (
                        escape_start,
                        GlyphText::Borrowed(printable(raw)),
                        span.clone(),
                        span,
                        CellSpace::None,
                    )
                }
                FormatText::Static(s) => {
                    let span = offset..offset + raw.len();
                    (
                        offset,
                        GlyphText::Borrowed(s),
                        span.clone(),
                        span,
                        CellSpace::None,
                    )
                }
                FormatText::Source
                | FormatText::ListNumber(_)
                | FormatText::Rule
                | FormatText::LineBreak(_) => {
                    let text = printable(raw);
                    let span = offset..offset + raw.len();
                    let space = if is_breakable_whitespace(text) {
                        CellSpace::Padding
                    } else {
                        CellSpace::None
                    };
                    (offset, GlyphText::Borrowed(text), span.clone(), span, space)
                }
            };
            let measured = measure_glyph(text.as_str(), explicit_width);
            let cell_width = u16::from(measured.base_width);
            width += usize::from(cell_width);
            cell.glyphs.push(CellGlyph {
                glyph: Glyph {
                    text,
                    x: 0,
                    width: cell_width,
                    explicit_width: measured.explicit_width,
                    offset: glyph_offset,
                    source_end: span.end,
                    modifiers: format.modifiers,
                    script: format.script,
                    foreground: format.foreground,
                    background: format.background,
                    underline_color: format.underline_color,
                    selected: selected.start < span.end && span.start < selected.end,
                    matched: has_match(matches, match_range),
                    misspelled: has_match(misspellings, span.clone()),
                },
                active: active_match.is_some_and(|m| m.start < span.end && span.start < m.end),
                space,
            });
        }
    }
    if cells.is_empty() || !source[cell.range.start - start..].trim().is_empty() {
        cells.push(cell);
    }
    Line {
        start,
        end,
        width,
        cells,
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn reflow<'a>(
    text: &'a str,
    mut start: usize,
    formats: &Formats,
    selection: Selection,
    matches: &[Range<usize>],
    misspellings: &[Range<usize>],
    active_match: Option<&Range<usize>>,
    limit: u16,
    explicit_width: bool,
) -> Option<Table<'a>> {
    let table_start = start;
    let table_end = start + text.len();
    let selected = selection.range();
    let mut lines = Vec::new();
    for raw in text.split_inclusive('\n') {
        let source = raw.trim_end_matches(['\r', '\n']);
        lines.push(parse_line(
            source,
            start,
            formats,
            &selected,
            matches,
            misspellings,
            active_match,
            explicit_width,
        ));
        start += raw.len();
    }

    let overflow = lines.iter().any(|line| line.width > usize::from(limit));
    let count = lines.iter().map(|l| l.cells.len()).max()?;
    let left = lines
        .iter()
        .any(|l| l.cells.first().is_some_and(|c| c.range.start > l.start));
    let right = lines
        .iter()
        .any(|l| l.cells.last().is_some_and(|c| c.range.end < l.end));
    let borders = count.checked_sub(1)? + usize::from(left) + usize::from(right);
    let budget = usize::from(limit).checked_sub(borders)?;
    let widths = column_widths(&mut lines, count, budget, overflow)?;
    let alignments: Vec<_> = lines.get(1)?.cells.iter().map(alignment).collect();
    let mut table = Table {
        rows: Vec::new(),
        caret: None,
        active_rows: None,
    };
    let mut border_active_rows = None;
    let line_count = lines.len();
    // Build the decorative body-row separator text once per table so large
    // tables share one allocation across all separator rows instead of
    // allocating a full glyph vector per row.
    let separator = (line_count > 3).then(|| build_row_separator(&widths, left, right));
    for (index, line) in lines.into_iter().enumerate() {
        let first = table.rows.len();
        if (line.start..line.cells[0].range.start).contains(&selection.cursor) {
            // Indentation and spaces after the closing pipe collapse onto
            // the corresponding edge of the table.
            table.caret = Some((first, 0));
        }
        let mut x = u16::from(left);
        let mut dividers = Vec::new();
        if line.cells[0].range.start > line.start {
            dividers.push((0, line.cells[0].range.start - 1));
        }
        // Widths are shared, but only source pipes create cell boundaries.
        // In particular, typing "|a|" starts the next cell just after the pipe.
        let mut final_cell_start = x;
        let mut edge_highlights = Vec::new();
        for (column, (cell, &width)) in line.cells.iter().zip(&widths).enumerate() {
            final_cell_start = x;
            let layout = if index == 1 {
                CellLayout::Delimiter
            } else {
                alignments.get(column).copied().unwrap_or(CellLayout::Left)
            };
            place_cell(
                &mut table,
                first,
                cell,
                x,
                width,
                selection.cursor,
                layout,
                &mut edge_highlights,
            );
            x += width;
            if cell.range.end < line.end {
                // A typed pipe has its own position after any source padding.
                // Keep it on the last visual line of this cell.
                if selection.cursor == cell.range.end
                    && cell.content_end < selection.cursor
                    && let Some((_, column)) = &mut table.caret
                {
                    *column = x;
                }
                dividers.push((x, cell.range.end));
                x += 1;
            }
        }
        let closed = line.cells.last()?.range.end < line.end;
        let last = table.rows.len() - 1;
        if let Some(first_row) = table.rows.get_mut(first) {
            first_row.source_line_range = Some(line.start..line.end);
        }
        for (i, row) in table.rows[first..].iter_mut().enumerate() {
            if closed && first + i == last {
                row.end = line.end;
                row.width = x;
            } else if !closed && row.width < final_cell_start {
                // The open cell has fewer lines than a neighbouring cell.
                row.end = line.end;
                row.width = final_cell_start;
            }
            row.table_end_x = Some(row.width);
            if closed {
                row.width = x;
            }
            // A cell can finish before its neighbours. Its blank lines
            // still belong to that cell when clicking or moving vertically.
            let mut start = u16::from(left);
            let mut cells = row.glyphs.iter().peekable();
            let mut blanks = Vec::new();
            for (cell, &width) in line.cells.iter().zip(&widths) {
                if cells.peek().is_none_or(|g| g.x > start) {
                    // Leading padding targets the first glyph on this line.
                    let offset = cells
                        .peek()
                        .filter(|g| g.x < start + width)
                        .map_or(cell.content_end, |g| g.offset);
                    blanks.push(Glyph {
                        text: GlyphText::Borrowed(" "),
                        x: start,
                        width: 1,
                        explicit_width: None,
                        offset,
                        source_end: offset,
                        modifiers: Default::default(),
                        script: None,
                        foreground: Default::default(),
                        background: Default::default(),
                        underline_color: Default::default(),
                        selected: false,
                        matched: false,
                        misspelled: false,
                    });
                }
                while cells.next_if(|g| g.x < start + width).is_some() {}
                start += width + 1;
            }
            row.glyphs.extend(blanks);
            for &(column, offset) in &dividers {
                let is_closing = closed && column + 1 == x;
                let repeated = if is_closing { first + i < last } else { i > 0 };
                if offset < line.end
                    && active_match.is_some_and(|m| m.start <= offset && offset < m.end)
                {
                    record_active_row(&mut border_active_rows, first + i);
                }
                row.glyphs.push(Glyph {
                    text: GlyphText::Borrowed(match (index, column) {
                        (1, 0) => "┣",
                        (1, c) if c + 1 == x => "┫",
                        (1, _) => "╋",
                        _ => "┃",
                    }),
                    x: column,
                    width: 1,
                    explicit_width: None,
                    offset,
                    source_end: if !repeated && offset < line.end {
                        offset + 1
                    } else {
                        offset
                    },
                    modifiers: Default::default(),
                    script: None,
                    foreground: Default::default(),
                    background: Default::default(),
                    underline_color: Default::default(),
                    selected: selected.contains(&offset) && offset < line.end,
                    matched: offset < line.end && has_match(matches, offset..offset + 1),
                    misspelled: false,
                });
            }
            row.glyphs.sort_by_key(|g| g.x);
        }
        if (line.cells.last()?.range.end + 1..=line.end).contains(&selection.cursor) {
            table.caret = Some((last, x));
        }
        table.rows[last].break_highlight = selected
            .contains(&line.end)
            .then_some((table.rows[last].width, BreakHighlight::Selected));
        // Full-width wrapped table cells have no spare cell inside the column
        // to show a consumed space's selection or match state; highlight the
        // column divider (or right edge) instead of altering wrap positions.
        for (row_idx, edge_x, edge_selected, edge_matched) in edge_highlights {
            let row = &mut table.rows[row_idx];
            if let Some(glyph) = row.glyphs.iter_mut().find(|g| g.x == edge_x) {
                glyph.selected |= edge_selected;
                glyph.matched |= edge_matched;
            } else if edge_selected {
                row.break_highlight = Some((edge_x, BreakHighlight::Selected));
            } else if edge_matched && row.break_highlight.is_none() {
                row.break_highlight = Some((edge_x, BreakHighlight::Matched));
            }
        }
        if index >= 2
            && index + 1 < line_count
            && let Some((ref text, width)) = separator
        {
            table.rows.push(row_separator(text, width, line.end));
        }
    }
    // Prefer rows with matched cell text over repeated pipe borders so a match
    // ending in `|` scrolls to the cell text rather than an earlier border
    // copy.
    table.active_rows = table.active_rows.or(border_active_rows);
    // Fall back to the source layout if reflow discarded every glyph of the
    // active find match (for example, trimmed cell padding or wrapped spaces).
    // Check against active_match directly so mouse-down collapsing selection
    // does not change the layout mid-click.
    if let Some(active) = active_match
        && active.start < table_end
        && table_start < active.end
        && table.active_rows.is_none()
    {
        return None;
    }
    Some(table)
}

fn column_widths(
    lines: &mut [Line<'_>],
    count: usize,
    budget: usize,
    overflow: bool,
) -> Option<Vec<u16>> {
    let mut widths = vec![1; count];
    let mut desired = vec![1; count];
    for (index, line) in lines.iter_mut().enumerate() {
        for (column, cell) in line.cells.iter_mut().enumerate() {
            let glyphs = &mut cell.glyphs;
            while glyphs.last().is_some_and(|g| g.space == CellSpace::Padding) {
                cell.content_end = glyphs.pop()?.glyph.offset;
            }
            let leading = glyphs
                .iter()
                .take_while(|g| g.space == CellSpace::Padding)
                .count();
            glyphs.drain(..leading);
            if index == 1 {
                desired[column] = desired[column].max(if overflow { 3 } else { glyphs.len() });
                continue;
            }
            let mut total = 0;
            let mut max_line = 0;
            for g in glyphs {
                if g.space == CellSpace::HardBreak {
                    max_line = max_line.max(total);
                    total = 0;
                    continue;
                }
                let size = usize::from(g.glyph.width);
                widths[column] = widths[column].max(size);
                total += size;
            }
            max_line = max_line.max(total);
            desired[column] = desired[column].max(max_line);
        }
    }
    if !overflow && desired.iter().sum::<usize>() > budget {
        return None;
    }
    // Reserve room for the widest grapheme in each column. Short columns
    // stop growing as soon as they fit, leaving the rest for longer ones.
    let mut remaining = budget.checked_sub(widths.iter().sum())?;
    while remaining > 0 {
        let before = remaining;
        for (width, &target) in widths.iter_mut().zip(&desired) {
            if *width < target && remaining > 0 {
                *width += 1;
                remaining -= 1;
            }
        }
        if remaining == before {
            break;
        }
    }
    Some(widths.into_iter().map(|w| w as u16).collect())
}

#[allow(clippy::too_many_arguments)]
fn place_cell<'a>(
    table: &mut Table<'a>,
    first: usize,
    cell: &Cell<'a>,
    x: u16,
    width: u16,
    cursor: usize,
    layout: CellLayout,
    edge_highlights: &mut Vec<(usize, u16, bool, bool)>,
) {
    let mut glyphs = cell.glyphs.as_slice();
    let mut y = first;
    let mut pending = (cell.range.start..=cell.range.end).contains(&cursor);
    loop {
        if y == table.rows.len() {
            table.rows.push(Row::new(None, false, 0, 0));
        }
        let row = &mut table.rows[y];
        if layout == CellLayout::Delimiter {
            row.width = x + width;
            row.end = cell.range.end;
            for (marker, active) in delimiter_glyphs(cell, x, width) {
                if active {
                    record_active_row(&mut table.active_rows, y);
                }
                if pending && cursor <= marker.offset {
                    table.caret = Some((y, marker.x));
                    pending = false;
                }
                row.glyphs.push(marker);
            }
            if pending {
                table.caret = Some((y, x + width));
            }
            break;
        }
        let n = wrap_at(glyphs, width);
        let mut column = x;
        if matches!(layout, CellLayout::Center | CellLayout::Right) && n > 0 {
            let used: u16 = glyphs[..n].iter().map(|g| g.glyph.width).sum();
            let spare = width - used;
            column += if layout == CellLayout::Center {
                spare / 2
            } else {
                spare
            };
        }
        for cell_glyph in &glyphs[..n] {
            let glyph = &cell_glyph.glyph;
            if cell_glyph.active {
                record_active_row(&mut table.active_rows, y);
            }
            if pending && cursor <= glyph.offset {
                table.caret = Some((y, column));
                pending = false;
            }
            row.glyphs.push(Glyph {
                x: column,
                ..*glyph
            });
            column += glyph.width;
        }
        glyphs = &glyphs[n..];
        let line_end = glyphs.first().map_or(cell.content_end, |g| g.glyph.offset);
        // The rightmost cell supplies the visual line end unless a pipe
        // closes the row. Padding must not move this insertion point.
        row.width = column;
        row.end = glyphs.first().map_or(cell.range.end, |g| g.glyph.offset);
        let mut consumed_hard_break = false;
        let mut break_selected = false;
        let mut break_matched = false;
        while glyphs
            .first()
            .is_some_and(|g| matches!(g.space, CellSpace::Padding | CellSpace::Breakable))
        {
            if pending && cursor <= glyphs[0].glyph.offset {
                table.caret = Some((y, column));
                pending = false;
            }
            break_selected |= glyphs[0].glyph.selected;
            break_matched |= glyphs[0].glyph.matched;
            glyphs = &glyphs[1..];
        }
        if glyphs
            .first()
            .is_some_and(|g| g.space == CellSpace::HardBreak)
        {
            if pending && cursor <= glyphs[0].glyph.offset {
                table.caret = Some((y, column));
                pending = false;
            }
            break_selected |= glyphs[0].glyph.selected;
            break_matched |= glyphs[0].glyph.matched;
            glyphs = &glyphs[1..];
            consumed_hard_break = true;
        }
        if column < x + width {
            row.glyphs.push(Glyph {
                text: GlyphText::Borrowed(" "),
                x: column,
                width: 1,
                explicit_width: None,
                offset: line_end,
                source_end: line_end,
                modifiers: Default::default(),
                script: None,
                foreground: Default::default(),
                background: Default::default(),
                underline_color: Default::default(),
                selected: break_selected,
                matched: break_matched,
                misspelled: false,
            });
        } else if break_selected || break_matched {
            edge_highlights.push((y, column, break_selected, break_matched));
        }
        if glyphs.is_empty() && !consumed_hard_break {
            if pending {
                table.caret = Some((y, column));
            }
            break;
        }
        y += 1;
    }
}

fn delimiter_glyphs(
    cell: &Cell<'_>,
    x: u16,
    width: u16,
) -> impl Iterator<Item = (Glyph<'static>, bool)> {
    // Spread the original offsets across the rule, keeping alignment
    // markers at its ends even when the rule grows or shrinks.
    (0..width).map(move |i| {
        let index =
            usize::from(i) * cell.glyphs.len().saturating_sub(1) / usize::from((width - 1).max(1));
        let marker = cell.glyphs.get(index);
        let colon = (i == 0 || i + 1 == width) && marker.is_some_and(|g| g.glyph.text == ":");
        (
            Glyph {
                text: GlyphText::Borrowed(if colon { ":" } else { "━" }),
                x: x + i,
                width: 1,
                explicit_width: None,
                offset: marker.map_or(cell.range.end, |g| g.glyph.offset),
                source_end: marker.map_or(cell.range.end, |g| g.glyph.source_end),
                modifiers: Default::default(),
                script: None,
                foreground: Default::default(),
                background: Default::default(),
                underline_color: Default::default(),
                selected: marker.is_some_and(|g| g.glyph.selected),
                matched: marker.is_some_and(|g| g.glyph.matched),
                misspelled: false,
            },
            marker.is_some_and(|g| g.active),
        )
    })
}

fn build_row_separator(
    widths: &[u16],
    left: bool,
    right: bool,
) -> (Arc<str>, u16) {
    let width = u16::from(left)
        + widths.iter().copied().sum::<u16>()
        + (widths.len().saturating_sub(1) as u16)
        + u16::from(right);
    let mut text = String::with_capacity(usize::from(width) * 3);
    if left {
        text.push('┠');
    }
    for (col, &col_width) in widths.iter().enumerate() {
        for _ in 0..col_width {
            text.push('─');
        }
        if col + 1 < widths.len() {
            text.push('╂');
        }
    }
    if right {
        text.push('┨');
    }
    (Arc::from(text), width)
}

fn row_separator(
    separator: &Arc<str>,
    width: u16,
    offset: usize,
) -> Row<'static> {
    let mut row = Row::new(None, false, 0, 0);
    // Decorative row dividers have no source line of their own, so mark them
    // preview-only to keep keyboard vertical navigation and caret placement on
    // editable table rows.
    row.preview_only = true;
    row.end = offset;
    row.width = width;
    row.table_separator = Some(Arc::clone(separator));
    row
}

fn wrap_at(
    glyphs: &[CellGlyph<'_>],
    width: u16,
) -> usize {
    let mut used = 0;
    let mut word = None;
    for (i, cell_glyph) in glyphs.iter().enumerate() {
        if cell_glyph.space == CellSpace::HardBreak {
            return i;
        }
        let glyph = &cell_glyph.glyph;
        used += usize::from(glyph.width);
        if used > usize::from(width) {
            if cell_glyph.space != CellSpace::None {
                return i;
            }
            return word.unwrap_or(i);
        }
        if cell_glyph.space != CellSpace::None && i > 0 {
            word = Some(i);
        }
    }
    glyphs.len()
}

#[cfg(test)]
mod tests {
    use crate::editor::Action;
    use crate::editor::key_action;
    use crate::layout::test_layout as layout;
    use crate::layout::test_selected_layout as selected_layout;
    use crate::markdown::Target;
    use crate::selection::Selection;
    use crate::style::Effects;
    use crate::terminal::event::KeyCode;
    use crate::terminal::event::KeyModifiers;

    #[test]
    fn table_alignment_positions_headers_and_body_by_display_width() {
        let text = "|L|C|R|\n| :--- | :---: | ---: |\n|a|b|界|";
        let wide = text.find('界').unwrap();
        let page = layout(text, wide, 80, 24, false);
        for (y, expected) in [
            (0, [("L", 1), ("C", 8), ("R", 15)]),
            (2, [("a", 1), ("b", 8), ("界", 14)]),
        ] {
            for (letter, x) in expected {
                assert!(
                    page.rows[y]
                        .glyphs
                        .iter()
                        .any(|g| g.text == letter && g.x == x)
                );
            }
        }
        assert_eq!(page.caret, (2, 14));
        assert_eq!(page.rows[2].hit(12), wide);
        assert_eq!(page.rows[2].hit(15), wide);
        assert_eq!(page.rows[2].hit(6), text.find('b').unwrap());
        assert_eq!(page.rows[2].hit(10), text.find('b').unwrap() + 1);
    }

    #[test]
    fn table_alignment_applies_to_each_wrapped_line() {
        let text = "|a|b|\n|:---:|---:|\n|alpha x|bravo yz|";
        let yz = text.find("yz").unwrap();
        let page = layout(text, yz, 14, 24, false);
        assert_eq!(page.caret, (3, 10));
        assert_eq!(page.rows[3].hit(7), yz);
        assert!(
            page.rows[3]
                .glyphs
                .iter()
                .any(|g| g.text == "x" && g.x == 3)
        );
    }

    #[test]
    fn wide_tables_wrap_cells_and_keep_shared_columns() {
        let text = "| ID | Notes |\n| --- | --- |\n| 1 | alpha beta gamma |\n| 2 | end |\n\nafter";
        let beta = text.find("beta").unwrap();
        let page = layout(text, beta, 16, 24, false);
        let lines: Vec<_> = page
            .rows
            .iter()
            .map(|row| {
                if let Some(separator) = &row.table_separator {
                    return separator.to_string();
                }
                let mut line = String::new();
                for g in &row.glyphs {
                    while line.chars().count() < g.x as usize {
                        line.push(' ');
                    }
                    line.push_str(&g.text);
                }
                line
            })
            .collect();
        assert_eq!(
            lines,
            [
                "┃ID ┃Notes    ┃",
                "┣━━━╋━━━━━━━━━┫",
                "┃1  ┃alpha    ┃",
                "┃   ┃beta     ┃",
                "┃   ┃gamma    ┃",
                "┠───╂─────────┨",
                "┃2  ┃end      ┃",
                "",
                "after",
            ]
        );
        assert_eq!(page.caret, (3, 5));
        assert_eq!(page.hit(6, 3, 0, 24), Some((3, beta + 1)));
        let wide = layout(text, beta, 80, 24, false);
        assert_eq!(wide.caret, (2, 11));
        assert_eq!(wide.rows[2].glyphs[0].text, "┃");
    }

    #[test]
    fn table_cells_keep_unicode_styles_and_links() {
        use unicode_width::UnicodeWidthStr;
        let text = "a|b\r\n---|---\r\n**界界界**|[long link](x)\r\nx\\|y|z";
        let page = layout(text, text.len(), 12, 24, false);
        let mut wide = 0;
        let mut links = 0;
        for (y, row) in page.rows.iter().enumerate() {
            for g in &row.glyphs {
                assert!(g.x as usize + g.text.width() <= 11);
                if g.text == "界" {
                    wide += 1;
                    assert!(g.modifiers.contains(Effects::BOLD));
                    assert_eq!(row.hit(g.x + 1), g.offset);
                }
                if g.text == "k" {
                    links += 1;
                    assert_eq!(
                        page.link(g.x, (y, row.hit(g.x))),
                        Some(&Target::Url("x".into()))
                    );
                }
            }
        }
        assert_eq!(wide, 3);
        assert_eq!(links, 1);
        assert_eq!(page.rows.last().unwrap().hit(2), text.find("y|").unwrap());
        assert_eq!(page.caret, (page.rows.len() - 1, 8));
    }

    #[test]
    fn table_layout_preserves_enclosing_markers() {
        for (text, expected) in [
            (
                "> |a|b|\n> |-| -|\n> |1|2|",
                "> |a|b|\u{2502} |-| -|\u{2502} |1|2|",
            ),
            ("- |a|b|\n  |-|-|\n  |1|2|", "- |a|b|  |-|-|  |1|2|"),
            (
                "[^1]: |a|b|\n    |-|-|\n    |1|2|",
                "[^1]: |a|b|    |-|-|    |1|2|",
            ),
            ("|aaaa|b|\n|-|-|\n|c|dddddd|", "|aaaa|b||-|-||c|dddddd|"),
        ] {
            let page = layout(text, 0, 12, 24, false);
            let rendered: String = page
                .rows
                .iter()
                .flat_map(|row| &row.glyphs)
                .map(|g| g.text)
                .collect();
            assert_eq!(rendered, expected);
        }
        // Even when a footnote-prefixed table wraps at a word boundary, it does
        // not turn into box-drawing table borders.
        let wrapped = layout("[^1]: |a|b|\n    |-|-|\n    |1|2|", 0, 11, 24, false);
        assert!(
            wrapped
                .rows
                .iter()
                .flat_map(|row| &row.glyphs)
                .all(|g| g.text != "┃")
        );
    }

    #[test]
    fn end_on_a_closed_table_line_inserts_before_the_next_word() {
        let text = "| ID | Notes |\n| --- | --- |\n| 1 | alpha beta gamma |";
        let beta = text.find("beta").unwrap();
        let page = layout(text, beta, 16, 24, false);
        let Action::Move(offset) = key_action(
            KeyCode::End,
            &page,
            || text,
            Selection::at(beta),
            "\n",
            KeyModifiers::NONE,
        ) else {
            panic!("End should move the cursor")
        };
        assert_eq!(offset, beta + 4);
        assert_eq!(page.hit(15, 3, 0, 24), Some((3, offset)));
        let mut next = layout(text, offset, 16, 24, false);
        next.prefer_position((3, u16::MAX), offset);
        assert_eq!(next.caret, (3, 9));
    }

    #[test]
    fn unfinished_table_rows_only_show_typed_pipes() {
        let header = "|one|two|three|\n|---|---|-----|\n";
        for (source, pipes, x) in [
            ("|a", 1, 2),
            ("|a ", 1, 2),
            ("|a|", 2, 5),
            ("|a| ", 2, 5),
            ("|a|b", 2, 6),
            ("|a|b ", 2, 6),
            ("|a|b|", 3, 9),
            ("|a|b| ", 3, 9),
            ("|a|b|c", 3, 10),
            ("|a|b|c|", 4, 15),
            ("a|b|c", 2, 10),
        ] {
            let text = format!("{header}{source}");
            let mut page = layout(&text, text.len(), 80, 24, false);
            assert_eq!(page.caret, (2, x), "{source}");
            assert_eq!(page.rows[2].hit(0), header.len(), "{source}");
            let borders: Vec<_> = page.rows[2]
                .glyphs
                .iter()
                .filter(|g| g.text == "┃")
                .collect();
            assert_eq!(borders.len(), pipes, "{source}");
            for border in borders {
                assert_eq!(text.as_bytes()[border.offset], b'|');
            }
            let (row, offset) = page.hit(13, 2, 0, 24).unwrap();
            if !source.ends_with("c|") {
                assert_eq!(offset, text.len(), "{source}");
                page.prefer_position((row, 13), offset);
                assert_eq!(page.caret, (2, x), "{source}");
            }
        }
    }

    #[test]
    fn typed_pipe_after_padding_has_its_own_cursor_position() {
        let text = "|one|two|\n|---|---|\n|ab |c|";
        let pipe = text.find("|c|").unwrap();
        assert_eq!(layout(text, pipe - 1, 80, 24, false).caret, (2, 3));
        let page = layout(text, pipe, 80, 24, false);
        assert_eq!(page.caret, (2, 4));
        assert_eq!(page.rows[2].hit(4), pipe);
    }

    #[test]
    fn open_wrapped_cell_ends_at_each_visible_word() {
        let text = "| ID | Notes |\n| --- | --- |\n| 1 | alpha beta gamma";
        let mut page = layout(text, text.len(), 16, 24, false);
        assert_eq!(page.caret, (4, 10));
        for (y, word) in [(2, "alpha"), (3, "beta"), (4, "gamma")] {
            let (row, offset) = page.hit(14, y, 0, 24).unwrap();
            assert_eq!(offset, text.find(word).unwrap() + word.len());
            page.prefer_position((row, 14), offset);
            assert_eq!(page.caret, (row, 5 + word.len() as u16));
        }
    }

    #[test]
    fn table_caret_tracks_cell_ends_and_repeated_borders() {
        let text = "|a|b|\n|---|---|\n|abcdefghij|x|\n|y|z|";
        let first = text.find("abcdefghij").unwrap();
        let end = first + 10;
        // Four columns for the long cell, three for the short one.
        let page = layout(text, end, 11, 24, false);
        assert_eq!(page.caret, (4, 3));
        assert_eq!(page.rows[4].hit(3), end);
        assert_eq!(page.rows[4].hit(7), end + 2);
        for (y, row) in page.rows.iter().enumerate().skip(2).take(3) {
            for x in 0..10 {
                let offset = row.hit(x);
                let mut next = layout(text, offset, 11, 24, false);
                next.prefer_position((y, x), offset);
                assert_eq!(next.caret, (y, x));
            }
        }
    }

    #[test]
    fn table_caret_follows_text_in_a_short_last_column() {
        for suffix in ["", "\n", "\r\n"] {
            let text = format!("a|b\n---|---\nabcdefghij|z{suffix}");
            let end = text.find('z').unwrap() + 1;
            let page = layout(&text, end, 9, 24, false);
            assert_eq!(page.caret, (2, 6));
            assert_eq!(page.rows[2].hit(6), end);
            assert_eq!(page.rows[4].hit(6), end);
        }
    }

    #[test]
    fn table_padding_targets_the_end_of_the_current_cell() {
        let text = "| ID | Notes |\n| --- | --- |\n| 1 | alpha beta gamma |";
        let page = layout(text, 0, 16, 24, false);
        let after_one = text.find("1 ").unwrap() + 1;
        assert_eq!(page.rows[2].hit(3), after_one);
        assert_eq!(page.rows[4].hit(2), after_one);
        assert_eq!(page.rows[2].hit(12), text.find(" beta").unwrap());
        let mut next = layout(text, after_one, 16, 24, false);
        assert_eq!(next.caret, (2, 2));
        next.prefer_position((4, 2), after_one);
        assert_eq!(next.caret, (4, 2));
    }

    #[test]
    fn tall_cells_wrap_independently_before_the_next_record() {
        let text = "|a|b|c|\n|-|-|-|\n|abcdefgh|1234567890|z|\n|d|e|f|";
        let page = layout(text, text.find('9').unwrap(), 16, 24, false);
        // Four separators leave 11 cells, shared as 4, 4 and 3. Row 5 is the
        // light body-row separator between the wrapped first record and row 6.
        assert_eq!(page.caret, (4, 6));
        assert_eq!(page.rows[3].hit(1), text.find("efgh").unwrap());
        assert_eq!(page.rows[3].hit(6), text.find('5').unwrap());
        assert!(page.rows[5].preview_only);
        assert_eq!(page.rows[6].hit(1), text.rfind('d').unwrap());
        assert_eq!(page.rows.len(), 7);
    }

    #[test]
    fn wrapped_table_rows_keep_selection_and_vertical_navigation() {
        let text = "before\n\nA|B\n---|---\nx|abcdefghijk\n\nend";
        let start = text.find("abcdefghijk").unwrap();
        let selection = Selection {
            anchor: start + 4,
            cursor: start + 8,
            drag_reveal: None,
        };
        let page = selected_layout(text, selection, 9, 24, false);
        assert_eq!(page.caret, (6, 4));
        assert_eq!(page.rows[5].hit(4), start + 4);
        let selected: String = page
            .rows
            .iter()
            .flat_map(|r| &r.glyphs)
            .filter(|g| g.selected)
            .map(|g| g.text)
            .collect();
        assert_eq!(selected, "efgh");
        for (row, line) in page.rows.iter().enumerate().skip(4).take(3) {
            let offset = line.hit(0);
            let mut next = layout(text, offset, 9, 24, false);
            next.prefer_position((row, 0), offset);
            assert_eq!(next.caret.0, row);
        }
    }

    #[test]
    fn tiny_screens_and_fenced_tables_keep_normal_wrapping() {
        let text = "|a|b|\n|---|---|\n|long|word|";
        let page = layout(text, 0, 5, 24, false);
        assert_eq!(page.rows[1].hit(0), 4);
        let fenced = format!("```\n{text}\n```");
        let page = layout(&fenced, 0, 10, 24, false);
        assert_eq!(page.rows[4].hit(0), fenced.rfind("d|").unwrap());
    }

    #[test]
    fn table_matches_on_discarded_whitespace_or_delimiters_stay_visible() {
        let text = "| a | b |\n| ----- | ----- |\n| alpha beta | c |";
        let rope = crop::Rope::from(text);

        // Search for a space that reflow trims from "| a | b |".
        let mut find = crate::find::Find::default();
        find.open(&rope, Selection::at(0), None);
        let crate::find::FindOutcome::Jump(space_match) = find.paste(" ", &rope) else {
            panic!("expected space match");
        };
        let selection = Selection {
            anchor: space_match.start,
            cursor: space_match.end,
            drag_reveal: None,
        };
        let page = crate::layout::layout(
            text,
            selection,
            find.highlights(),
            20,
            10,
            false,
            &mut Default::default(),
        );
        assert!(
            page.rows
                .iter()
                .flat_map(|r| &r.glyphs)
                .any(|g| g.selected && g.text == " "),
            "trimmed table space should remain visible as a selected source glyph"
        );

        // Search for a normal cell word keeps the table reflowed with box
        // borders.
        let mut find_word = crate::find::Find::default();
        find_word.open(&rope, Selection::at(0), None);
        let crate::find::FindOutcome::Jump(word_match) = find_word.paste("alpha", &rope) else {
            panic!("expected word match");
        };
        let selection = Selection {
            anchor: word_match.start,
            cursor: word_match.end,
            drag_reveal: None,
        };
        let page = crate::layout::layout(
            text,
            selection,
            find_word.highlights(),
            20,
            10,
            false,
            &mut Default::default(),
        );
        assert!(
            page.rows
                .iter()
                .flat_map(|r| &r.glyphs)
                .any(|g| g.text == "┃"),
            "visible cell match should keep reflowed table borders"
        );

        // Searching "-" across a compressed delimiter row ensures every match
        // (even dashes dropped by rule shrinking) renders a visible selected
        // glyph.
        let compressed = "|a|b|\n|-----|-----|\n|1|2|";
        let comp_rope = crop::Rope::from(compressed);
        let mut find_dash = crate::find::Find::default();
        find_dash.open(&comp_rope, Selection::at(0), None);
        let crate::find::FindOutcome::Jump(mut active) = find_dash.paste("-", &comp_rope) else {
            panic!("expected dash match");
        };
        let total = find_dash.view().total;
        assert_eq!(total, 10);
        for step in 0..total {
            let selection = Selection {
                anchor: active.start,
                cursor: active.end,
                drag_reveal: None,
            };
            let page = crate::layout::layout(
                compressed,
                selection,
                find_dash.highlights(),
                10,
                10,
                false,
                &mut Default::default(),
            );
            assert!(
                page.rows.iter().flat_map(|r| &r.glyphs).any(|g| g.selected),
                "delimiter match {step} ({active:?}) should be visible"
            );
            let crate::find::FindKey::Handled(crate::find::FindOutcome::Jump(next)) = find_dash
                .handle_key(
                    crate::terminal::event::KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
                    &comp_rope,
                )
            else {
                panic!("expected next dash match");
            };
            active = next;
        }
    }

    #[test]
    fn table_reflow_accounts_for_explicit_width_glyphs_alignment_and_links() {
        let text = "| L | R |\n| :--- | ---: |\n| [a\u{2014}b](https://ex) | \u{25CF} |";
        let dash = text.find('\u{2014}').unwrap();
        let circle = text.find('\u{25CF}').unwrap();
        let mut page = crate::layout::test_layout_with_caps(text, circle, 40, 10, false, true);
        let body = &page.rows[2];

        // Column 0: "a" (1) + em-dash (2) + "b" (1) = 4 cells at x=1..5.
        let dash_glyph = body.glyphs.iter().find(|g| g.text == "\u{2014}").unwrap();
        assert_eq!(dash_glyph.x, 2);
        assert_eq!(dash_glyph.width, 2);
        assert_eq!(dash_glyph.explicit_width, Some(2));
        let b_glyph = body.glyphs.iter().find(|g| g.text == "b").unwrap();
        assert_eq!(b_glyph.x, 4);

        // Column 1 is right-aligned with width 4 ("----"): circle (width 2)
        // starts 2 cells before the right border.
        let circle_glyph = body.glyphs.iter().find(|g| g.text == "\u{25CF}").unwrap();
        let circle_x = circle_glyph.x;
        assert_eq!(circle_glyph.width, 2);
        assert_eq!(circle_glyph.explicit_width, Some(2));
        let right_border = body.glyphs.last().unwrap();
        assert_eq!(right_border.text, "┃");
        assert_eq!(circle_x + 2, right_border.x);
        assert_eq!(page.caret, (2, circle_x));

        // Clicking either half of the em-dash hits the link and its offset.
        for col in [dash_glyph.x, dash_glyph.x + 1] {
            assert_eq!(body.hit(col), dash);
            assert_eq!(
                page.link(col, (2, dash)),
                Some(&Target::Url("https://ex".into()))
            );
        }

        // Clicking the right half of the circle hits the circle and snaps the
        // caret to its start column.
        assert_eq!(body.hit(circle_x + 1), circle);
        assert!(page.prefer_position((2, circle_x + 1), circle));
        assert_eq!(page.caret, (2, circle_x));
    }

    #[test]
    fn table_reflow_splits_html_br_within_cells_and_reveals_on_edit() {
        let text = "| Col A | Col B |\n| --- | --- |\n| Top<br>Bot | Right |\n\nend";
        let page = crate::layout::test_layout(text, text.len(), 40, 10, false);
        let texts = crate::layout::row_texts(&page);
        assert_eq!(
            texts,
            vec![
                "┃Col A┃Col B┃",
                "┣━━━━━╋━━━━━┫",
                "┃Top ┃Right┃",
                "┃Bot ┃ ┃",
                "",
                "end",
            ]
        );
        // Column 0 stays 5 cells wide ("Col A"), not widened to "TopBot" (6).
        assert_eq!(page.rows[0].width, 13);

        // Cursor strictly inside `<br>` reveals it inline in the table cell.
        let br = text.find("<br>").unwrap();
        let revealed = crate::layout::test_layout(text, br + 1, 40, 10, false);
        assert!(
            crate::layout::row_texts(&revealed)
                .iter()
                .any(|row| row.contains("Top<br>Bot"))
        );

        // A trailing `<br>` at the end of a cell still emits the continuation
        // row and places a caret immediately after `<br>` on that new row.
        let trailing = "| A | B |\n| - | - |\n| X<br> | Y |\n\nend";
        let after_br = trailing.find("<br>").unwrap() + "<br>".len();
        let tr_page = crate::layout::test_layout(trailing, after_br, 40, 10, false);
        assert_eq!(
            crate::layout::row_texts(&tr_page),
            vec!["┃A┃B┃", "┣━╋━┫", "┃X┃Y┃", "┃ ┃ ┃", "", "end"]
        );
        assert_eq!(tr_page.caret, (3, 1));

        // Space right before `<br>` at a wrap boundary does not produce a
        // spurious blank row before the next line, while consecutive `<br><br>`
        // keeps its intentional blank row.
        let ws_br = "| H1 | H2 |\n| --- | --- |\n| ABC <br>DEF | Z |\n\nend";
        // Width 10 (limit 9): borders take 3 cols -> budget 6, 3 cols per
        // column.
        let ws_page = crate::layout::test_layout(ws_br, ws_br.len(), 10, 10, false);
        assert_eq!(
            crate::layout::row_texts(&ws_page),
            vec!["┃H1 ┃H2 ┃", "┣━━━╋━━━┫", "┃ABC┃Z ┃", "┃DEF┃ ┃", "", "end"]
        );

        let dbl_br = "| H1 | H2 |\n| --- | --- |\n| ABC <br><br>DEF | Z |\n\nend";
        let dbl_page = crate::layout::test_layout(dbl_br, dbl_br.len(), 10, 10, false);
        assert_eq!(
            crate::layout::row_texts(&dbl_page),
            vec![
                "┃H1 ┃H2 ┃",
                "┣━━━╋━━━┫",
                "┃ABC┃Z ┃",
                "┃ ┃ ┃",
                "┃DEF┃ ┃",
                "",
                "end",
            ]
        );

        // A trailing `<br>` inside a hidden wrapper at the end of a pipeless
        // final table cell still emits its continuation row.
        let pipeless = "A | B\n- | -\nL | <span>X<br></span>\n\nend";
        let pl_page = crate::layout::test_layout(pipeless, pipeless.len(), 40, 10, false);
        assert_eq!(
            crate::layout::row_texts(&pl_page),
            vec!["A┃B", "━╋━", "L┃X", " ┃ ", "", "end"]
        );
    }

    #[test]
    fn table_separators_match_pipe_geometry_and_row_counts() {
        let render = |text: &str, width: u16| -> Vec<String> {
            let page = layout(text, 0, width, 24, false);
            page.rows
                .iter()
                .map(|row| {
                    if let Some(separator) = &row.table_separator {
                        return separator.to_string();
                    }
                    let mut line = String::new();
                    for g in &row.glyphs {
                        while line.chars().count() < g.x as usize {
                            line.push(' ');
                        }
                        line.push_str(&g.text);
                    }
                    line
                })
                .collect()
        };

        // Header-only and single-body-row tables emit no light body separator.
        assert_eq!(render("| A | B |\n| - | - |", 20), vec!["┃A┃B┃", "┣━╋━┫"]);
        assert_eq!(
            render("| A | B |\n| - | - |\n| 1 | 2 |", 20),
            vec!["┃A┃B┃", "┣━╋━┫", "┃1┃2┃"]
        );

        // Multiple body rows with alignment markers keep `:` on the heavy
        // header line and separate body rows with light lines.
        assert_eq!(
            render(
                "| L | C | R |\n| :--- | :---: | ---: |\n| a | b | c |\n| d | e | f |\n| g | h | \
                 i |",
                40,
            ),
            vec![
                "┃L   ┃  C  ┃   R┃",
                "┣:━━━╋:━━━:╋━━━:┫",
                "┃a   ┃  b  ┃   c┃",
                "┠────╂─────╂────┨",
                "┃d   ┃  e  ┃   f┃",
                "┠────╂─────╂────┨",
                "┃g   ┃  h  ┃   i┃",
            ]
        );

        // Pipeless, left-only, right-only, and single-column tables match
        // their outer border presence on both heavy and light separators.
        assert_eq!(
            render("A | B\n- | -\n1 | 2\n3 | 4", 20),
            vec!["A┃B", "━╋━", "1┃2", "─╂─", "3┃4"]
        );
        assert_eq!(
            render("| A | B\n| - | -\n| 1 | 2\n| 3 | 4", 20),
            vec!["┃A┃B", "┣━╋━", "┃1┃2", "┠─╂─", "┃3┃4"]
        );
        assert_eq!(
            render("A | B |\n- | - |\n1 | 2 |\n3 | 4 |", 20),
            vec!["A┃B┃", "━╋━┫", "1┃2┃", "─╂─┨", "3┃4┃"]
        );
        assert_eq!(
            render("| Col |\n| --- |\n| 1 |\n| 2 |", 20),
            vec!["┃Col┃", "┣━━━┫", "┃1  ┃", "┠───┨", "┃2  ┃"]
        );
    }

    #[test]
    fn table_row_separators_skip_vertical_navigation_and_keep_sidebar_and_mouse_clean() {
        use std::num::NonZeroU16;
        use std::time::Instant;

        use crate::config::SidebarConfig;
        use crate::document::Document;
        use crate::editor::Editor;
        use crate::layout::ProseMode;
        use crate::layout::View;
        use crate::sidebar;
        use crate::tabs::Tab;
        use crate::terminal::event::Event;
        use crate::terminal::event::MouseButton;
        use crate::terminal::event::MouseEvent;
        use crate::terminal::event::MouseEventKind;
        use crate::theme::Theme;

        let text = "| A | B |\n| --- | --- |\n| [one](https://example.com) | x |\n| two | y |";
        let link_start = text.find("[one]").unwrap();
        let one_pos = text.find("one").unwrap();
        let two_pos = text.find("two").unwrap();
        let row1_end = text.find("\n| two").unwrap();

        let page = layout(text, one_pos, 40, 24, false);
        // Row 0: header, Row 1: heavy delimiter, Row 2: body 1,
        // Row 3: light separator (preview_only), Row 4: body 2.
        assert!(page.rows[3].preview_only);
        assert_eq!(page.rows[3].source_line_range, None);
        assert_eq!(page.row_below(2), Some(4));
        assert_eq!(page.row_above(4), Some(2));
        assert_eq!(page.link(2, (3, page.rows[3].hit(2))), None);

        // Down and Up skip directly between body rows over the separator.
        // With the cursor inside the link, `[` is revealed at column 1 so
        // `one` starts at column 2 and Down lands on `w` (`two_pos + 1`).
        let Action::Move(down_offset) = key_action(
            KeyCode::Down,
            &page,
            || text,
            Selection::at(one_pos),
            "\n",
            KeyModifiers::NONE,
        ) else {
            panic!("Down should move to the next body row");
        };
        assert_eq!(down_offset, two_pos + 1);

        let page_row2 = layout(text, two_pos, 40, 24, false);
        let Action::Move(up_offset) = key_action(
            KeyCode::Up,
            &page_row2,
            || text,
            Selection::at(two_pos),
            "\n",
            KeyModifiers::NONE,
        ) else {
            panic!("Up should move to the previous body row");
        };
        assert_eq!(up_offset, one_pos);

        // Selecting across both body rows never marks separator glyphs as
        // selected.
        let cross_sel = Selection {
            anchor: one_pos,
            cursor: two_pos + 2,
            drag_reveal: None,
        };
        let sel_page = selected_layout(text, cross_sel, 40, 24, false);
        assert!(sel_page.rows[3].glyphs.iter().all(|g| !g.selected));

        // Clicking the separator row moves the cursor to the end of body row 1
        // without opening the link on row 1, and dragging across the separator
        // selects smoothly into body row 2.
        let now = Instant::now();
        let mut editor = Editor::new(
            vec![Tab::new("t.md".into(), Document::new(text.into()))],
            false,
        );
        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
        ] {
            editor.send(
                Event::Mouse(MouseEvent {
                    kind,
                    column: 2,
                    row: 3,
                    modifiers: KeyModifiers::NONE,
                }),
                40,
                12,
                now,
            );
        }
        assert_eq!(editor.tabs[0].selection, Selection::at(row1_end));

        editor.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 1,
                row: 2,
                modifiers: KeyModifiers::NONE,
            }),
            40,
            12,
            now,
        );
        editor.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Drag(MouseButton::Left),
                column: 2,
                row: 3,
                modifiers: KeyModifiers::NONE,
            }),
            40,
            12,
            now,
        );
        assert_eq!(editor.tabs[0].selection.range(), link_start..row1_end);
        editor.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Drag(MouseButton::Left),
                column: 2,
                row: 4,
                modifiers: KeyModifiers::NONE,
            }),
            40,
            12,
            now,
        );
        editor.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column: 2,
                row: 4,
                modifiers: KeyModifiers::NONE,
            }),
            40,
            12,
            now,
        );
        assert_eq!(editor.tabs[0].selection.range(), link_start..two_pos + 1);

        // Sidebar leaves line numbers blank on the separator row, and centered
        // prose mode aligns the separator with the rest of the table.
        let doc = Document::new(text.into());
        let sb_layout = sidebar::compute_layout(
            SidebarConfig {
                enabled: true,
                line_numbers: true,
                diff: false,
            },
            sidebar::total_source_lines(&doc.text),
            50,
        );
        let view = View {
            width: 50,
            height: 12,
            kitty: false,
            explicit_width: false,
            prose: ProseMode::Centered {
                wrap_width: NonZeroU16::new(20).unwrap(),
            },
        };
        let empty = std::collections::HashMap::new();
        let window = view.window_with_state(&doc.text, doc.tree(), two_pos, None, &empty);
        let centered_page = view.page_with_gutter(
            &window,
            doc.tree(),
            None,
            Selection::at(two_pos),
            Default::default(),
            None,
            None,
            None,
            &Theme::default_ansi(),
            sb_layout.total_width,
        );
        assert_eq!(centered_page.rows[3].x, centered_page.rows[0].x);
        assert_eq!(centered_page.rows[3].width, centered_page.rows[0].width);
        let sb_view =
            sidebar::build_view(sb_layout, &doc.text, two_pos, &centered_page, 0, 12, None);
        let line_numbers: Vec<_> = sb_view.rows.iter().map(|r| r.line_number).collect();
        assert_eq!(line_numbers, vec![Some(1), Some(2), Some(3), None, Some(4)]);
        assert!(!sb_view.rows[3].is_current_line);
        assert!(sb_view.rows[4].is_current_line);
    }

    #[test]
    fn table_separator_wrap_anchor_survives_width_changes_and_fallback() {
        let text = "| A | Notes |\n| - | ----- |\n| 1 | short |\n| 2 | alpha beta gamma delta \
                    |\n| 3 | end |";
        let row2_end = text.find("\n| 3").unwrap();

        // At width 40 every body row fits on one line:
        // 0: header, 1: heavy rule, 2: body 1, 3: sep 1, 4: body 2, 5: sep 2,
        // 6: body 3.
        let wide = layout(text, 0, 40, 24, false);
        assert!(wide.rows[3].is_table_separator());
        assert!(wide.rows[5].is_table_separator());
        assert_eq!(wide.rows[5].end, row2_end);
        let anchor_from_wide = wide.wrap_anchor(5);

        // At width 14 body row 2 wraps across multiple lines, shifting sep 2
        // further down from sep 1. Resolving `anchor_from_wide` must still land
        // on sep 2 rather than inside body row 2.
        let narrow = layout(text, 0, 14, 24, false);
        let narrow_sep2 = narrow
            .rows
            .iter()
            .position(|row| row.is_table_separator() && row.end == row2_end)
            .expect("second separator should exist in narrow reflowed table");
        assert!(narrow_sep2 > 5);
        assert_eq!(narrow.resolve(anchor_from_wide), narrow_sep2);

        // Resolving back from narrow to wide restores row 5.
        let anchor_from_narrow = narrow.wrap_anchor(narrow_sep2);
        assert_eq!(wide.resolve(anchor_from_narrow), 5);

        // At width 5 the table cannot reflow and falls back to source lines;
        // resolving the separator anchor lands on the last wrapped row of body
        // row 2 rather than jumping to the top of the table.
        let fallback = layout(text, 0, 5, 24, false);
        assert!(fallback.rows.iter().all(|row| !row.is_table_separator()));
        let resolved_fallback = fallback.resolve(anchor_from_wide);
        assert!(resolved_fallback > 0);
        assert_eq!(fallback.rows[resolved_fallback].end, row2_end);

        // Multiple separator rows in the same table share one string buffer
        // without allocating per-column glyph arrays, and render onto Screen at
        // the shifted table column.
        let sep1 = wide.rows[3].table_separator.as_ref().unwrap();
        let sep2 = wide.rows[5].table_separator.as_ref().unwrap();
        assert!(std::sync::Arc::ptr_eq(sep1, sep2));
        assert!(wide.rows[3].glyphs.is_empty());
        assert!(wide.rows[5].glyphs.is_empty());

        let mut screen = crate::render::Screen::new(0, 0);
        let mut wire = Vec::new();
        crate::render::draw_frame_with_options(
            &mut screen,
            &mut wire,
            crate::style::Size::new(40, 10),
            &wide,
            0,
            9,
            crate::render::Footer::Status(""),
            &crate::render::TabBar::default(),
            crate::render::DrawOptions::default(),
            None,
        )
        .unwrap();
        let screen_row = |y: u16| -> String {
            (0..40)
                .map(|x| screen[(x, y)].symbol())
                .collect::<String>()
                .trim_end()
                .to_owned()
        };
        assert_eq!(screen_row(0), "┃A┃Notes                 ┃");
        assert_eq!(screen_row(1), "┣━╋━━━━━━━━━━━━━━━━━━━━━━┫");
        assert_eq!(screen_row(2), "┃1┃short                 ┃");
        assert_eq!(screen_row(3), "┠─╂──────────────────────┨");
        assert_eq!(screen_row(4), "┃2┃alpha beta gamma delta┃");
        assert_eq!(screen_row(5), "┠─╂──────────────────────┨");
        assert_eq!(screen_row(6), "┃3┃end                   ┃");
    }
}
