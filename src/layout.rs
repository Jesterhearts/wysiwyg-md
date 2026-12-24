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

pub struct Row<'a> {
    pub glyphs: Vec<Glyph<'a>>,
    pub scale: u16,
    pub heading: Option<usize>,
    end: usize,
    width: u16,
    wrapped: bool,
    // On a wrapped table line the insertion point can precede the border.
    table_end_x: Option<u16>,
    pub selected_break: Option<u16>,
}

impl Row<'_> {
    fn new(
        heading: Option<usize>,
        kitty: bool,
        width: u16,
        height: u16,
    ) -> Self {
        let scale = match heading {
            Some(1) => 3,
            Some(_) => 2,
            None => 1,
        };
        let scale = if kitty && width > scale * 2 && height >= scale {
            scale
        } else {
            1
        };
        Self {
            glyphs: Vec::new(),
            scale,
            heading,
            end: 0,
            width: 0,
            wrapped: false,
            table_end_x: None,
            selected_break: None,
        }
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

fn rows<'a>(
    text: &'a str,
    selection: Selection,
    highlights: Highlights<'_>,
    view: View,
    index: &Index,
    window: Range<usize>,
) -> Page<'a> {
    let View {
        width,
        height,
        kitty,
    } = view;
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
    let mut row = Row::new(formats[window.start].heading, kitty, width, height);
    let mut caret = (0, 0);
    // Keep the last column free for the insertion point at end of line.
    let limit = width.saturating_sub(1).max(1);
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
            if let Some((line, x)) = table.caret {
                caret = (rows.len() + line, x);
            }
            // The regular newline or EOF path finishes the last row.
            row = table.rows.pop().expect("a table has a header");
            rows.extend(table.rows);
            while input.next_if(|(offset, _)| *offset < range.end).is_some() {}
            continue;
        }
        let format = formats[i];
        if raw.ends_with('\n') {
            row.selected_break = selected.contains(&i).then_some(row.width);
            if cursor == i && row.table_end_x.is_none() {
                caret = (rows.len(), row.width);
            }
            row.end = i;
            rows.push(row);
            groups.push((i + raw.len(), rows.len()));
            row = Row::new(formats[i + raw.len()].heading, kitty, width, height);
            continue;
        }
        if format.hidden {
            if cursor == i {
                caret = (rows.len(), row.width);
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
        let original = number.is_none().then_some(raw);
        let matched = has_match(window_matches, i..i + raw.len());
        for (position, symbol) in original.into_iter().chain(digits).enumerate() {
            let mut symbol = printable(symbol);
            let mut cells = symbol.width() as u16 * row.scale;
            if cells > limit {
                symbol = "?";
                cells = row.scale;
            }
            if cells > limit - row.width {
                row.end = i;
                row.wrapped = true;
                rows.push(row);
                row = Row::new(format.heading, kitty, width, height);
            }
            if cursor == i && position == 0 {
                caret = (rows.len(), row.width);
            }
            row.glyphs.push(Glyph {
                text: symbol,
                x: row.width,
                offset: i,
                modifiers: format.modifiers,
                foreground: format.foreground,
                selected: selected.contains(&i),
                matched,
            });
            row.width += cells;
        }
    }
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

    pub fn prefer_anchor(
        &mut self,
        preferred: Option<(Anchor, u16)>,
        cursor: usize,
    ) {
        if let Some((anchor, column)) = preferred {
            let row = self.resolve(anchor);
            if self.anchor(row) == anchor {
                self.prefer_position((row, column), cursor);
            }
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
    ) {
        let Some(row) = self.rows.get(index) else {
            return;
        };
        if row.wrapped && row.end == cursor {
            self.caret = (index, row.width);
        } else if let Some(end_x) = row.table_end_x
            && row.hit(column) == cursor
        {
            if column >= row.width {
                self.caret = (index, end_x);
                return;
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
        top.clamp(self.first_visible_above(self.caret.0, height), self.caret.0)
    }
}
