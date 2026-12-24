use std::ops::Range;

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::BreakHighlight;
use super::Glyph;
use super::Row;
use super::has_match;
use super::printable;
use crate::Selection;
use crate::markdown::Formats;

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

struct CellGlyph<'a> {
    glyph: Glyph<'a>,
    active: bool,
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
fn parse_line<'a>(
    source: &'a str,
    start: usize,
    formats: &Formats,
    selected: &Range<usize>,
    matches: &[Range<usize>],
    active_match: Option<&Range<usize>>,
) -> Line<'a> {
    let end = start + source.len();
    let mut width = 0;
    let mut cells = Vec::new();
    let mut cell = Cell {
        range: start..end,
        content_end: end,
        glyphs: Vec::new(),
    };
    let mut escaped = false;
    for (i, raw) in source.grapheme_indices(true) {
        let offset = start + i;
        let pipe = raw == "|" && !escaped;
        escaped = raw == "\\" && !escaped;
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
            let text = printable(raw);
            width += text.width();
            let span = offset..offset + raw.len();
            cell.glyphs.push(CellGlyph {
                glyph: Glyph {
                    text,
                    x: 0,
                    offset,
                    modifiers: formats[offset].modifiers,
                    foreground: formats[offset].foreground,
                    selected: selected.contains(&offset),
                    matched: has_match(matches, span.clone()),
                },
                active: active_match.is_some_and(|m| m.start < span.end && span.start < m.end),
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

pub(super) fn reflow<'a>(
    text: &'a str,
    mut start: usize,
    formats: &Formats,
    selection: Selection,
    matches: &[Range<usize>],
    active_match: Option<&Range<usize>>,
    limit: u16,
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
            active_match,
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
        for (column, (cell, &width)) in line.cells.iter().zip(&widths).enumerate() {
            final_cell_start = x;
            let layout = if index == 1 {
                CellLayout::Delimiter
            } else {
                alignments.get(column).copied().unwrap_or(CellLayout::Left)
            };
            place_cell(&mut table, first, cell, x, width, selection.cursor, layout);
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
                        text: " ",
                        x: start,
                        offset,
                        modifiers: Default::default(),
                        foreground: Default::default(),
                        selected: false,
                        matched: false,
                    });
                }
                while cells.next_if(|g| g.x < start + width).is_some() {}
                start += width + 1;
            }
            row.glyphs.extend(blanks);
            for &(column, offset) in &dividers {
                if offset < line.end
                    && active_match.is_some_and(|m| m.start <= offset && offset < m.end)
                {
                    record_active_row(&mut border_active_rows, first + i);
                }
                row.glyphs.push(Glyph {
                    text: match (index, column) {
                        (1, 0) => "├",
                        (1, c) if c + 1 == x => "┤",
                        (1, _) => "┼",
                        _ => "│",
                    },
                    x: column,
                    offset,
                    modifiers: Default::default(),
                    foreground: Default::default(),
                    selected: selected.contains(&offset) && offset < line.end,
                    matched: offset < line.end && has_match(matches, offset..offset + 1),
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
            while glyphs
                .last()
                .is_some_and(|g| g.glyph.text.trim().is_empty())
            {
                cell.content_end = glyphs.pop()?.glyph.offset;
            }
            let leading = glyphs
                .iter()
                .take_while(|g| g.glyph.text.trim().is_empty())
                .count();
            glyphs.drain(..leading);
            if index == 1 {
                desired[column] = desired[column].max(if overflow { 3 } else { glyphs.len() });
                continue;
            }
            let mut total = 0;
            for g in glyphs {
                let size = g.glyph.text.width();
                widths[column] = widths[column].max(size);
                total += size;
            }
            desired[column] = desired[column].max(total);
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

fn place_cell<'a>(
    table: &mut Table<'a>,
    first: usize,
    cell: &Cell<'a>,
    x: u16,
    width: u16,
    cursor: usize,
    layout: CellLayout,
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
            let used: u16 = glyphs[..n]
                .iter()
                .map(|g| g.glyph.text.width() as u16)
                .sum();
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
            column += glyph.text.width() as u16;
        }
        glyphs = &glyphs[n..];
        let line_end = glyphs.first().map_or(cell.content_end, |g| g.glyph.offset);
        // The rightmost cell supplies the visual line end unless a pipe
        // closes the row. Padding must not move this insertion point.
        row.width = column;
        row.end = glyphs.first().map_or(cell.range.end, |g| g.glyph.offset);
        while glyphs
            .first()
            .is_some_and(|g| g.glyph.text.trim().is_empty())
        {
            if pending && cursor <= glyphs[0].glyph.offset {
                table.caret = Some((y, column));
                pending = false;
            }
            glyphs = &glyphs[1..];
        }
        if column < x + width {
            row.glyphs.push(Glyph {
                text: " ",
                x: column,
                offset: line_end,
                modifiers: Default::default(),
                foreground: Default::default(),
                selected: false,
                matched: false,
            });
        }
        if glyphs.is_empty() {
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
                text: if colon { ":" } else { "─" },
                x: x + i,
                offset: marker.map_or(cell.range.end, |g| g.glyph.offset),
                modifiers: Default::default(),
                foreground: Default::default(),
                selected: marker.is_some_and(|g| g.glyph.selected),
                matched: marker.is_some_and(|g| g.glyph.matched),
            },
            marker.is_some_and(|g| g.active),
        )
    })
}

fn wrap_at(
    glyphs: &[CellGlyph<'_>],
    width: u16,
) -> usize {
    let mut used = 0;
    let mut word = None;
    for (i, cell_glyph) in glyphs.iter().enumerate() {
        let glyph = &cell_glyph.glyph;
        used += glyph.text.width();
        if used > usize::from(width) {
            if glyph.text.trim().is_empty() {
                return i;
            }
            return word.unwrap_or(i);
        }
        if glyph.text.trim().is_empty() && i > 0 {
            word = Some(i);
        }
    }
    glyphs.len()
}
