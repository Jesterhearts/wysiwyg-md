use ratatui::style::Modifier;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::Selection;
use crate::markdown::Link;
use crate::markdown::Target;
use crate::markdown::formats;

pub struct Glyph<'a> {
    pub text: &'a str,
    pub x: u16,
    pub offset: usize,
    pub modifiers: Modifier,
    pub selected: bool,
}

pub struct Row<'a> {
    pub glyphs: Vec<Glyph<'a>>,
    pub scale: u16,
    pub heading: Option<usize>,
    end: usize,
    width: u16,
    wrapped: bool,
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
            .map_or(self.end, |g| g.offset)
    }
}

pub struct Page<'a> {
    links: Vec<Link>,
    pub rows: Vec<Row<'a>>,
    pub caret: (usize, u16),
}

pub fn layout(
    text: &str,
    selection: Selection,
    width: u16,
    height: u16,
    kitty: bool,
) -> Page<'_> {
    let cursor = selection.cursor;
    let selected = selection.range();
    let (formats, links) = formats(text, selection.drag_reveal.unwrap_or(cursor));
    let mut rows = Vec::new();
    let mut row = Row::new(formats[0].heading, kitty, width, height);
    let mut caret = (0, 0);
    // Keep the last column free for the insertion point at end of line.
    let limit = width.saturating_sub(1).max(1);
    for (i, raw) in text.grapheme_indices(true) {
        let format = formats[i];
        if raw.ends_with('\n') {
            row.selected_break = selected.contains(&i).then_some(row.width);
            if cursor == i {
                caret = (rows.len(), row.width);
            }
            row.end = i;
            rows.push(row);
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
                selected: selected.contains(&i),
            });
            row.width += cells;
        }
    }
    if cursor == text.len() {
        caret = (rows.len(), row.width);
    }
    row.end = text.len();
    rows.push(row);
    Page { rows, caret, links }
}

fn printable(raw: &str) -> &str {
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

    // A wrap boundary has two visual positions for the same source offset.
    pub fn prefer_row(
        &mut self,
        index: usize,
        cursor: usize,
    ) {
        if let Some(row) = self.rows.get(index)
            && row.wrapped
            && row.end == cursor
        {
            self.caret = (index, row.width);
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
