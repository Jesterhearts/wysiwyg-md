use std::ops::Range;
use std::time::Duration;
use std::time::Instant;

use crossterm::event::KeyModifiers;
use crossterm::event::MouseButton;
use crossterm::event::MouseEvent;
use crossterm::event::MouseEventKind;
use unicode_segmentation::UnicodeSegmentation;

#[derive(Clone, Copy, Default)]
pub struct Selection {
    pub anchor: usize,
    pub cursor: usize,
    // Keep Markdown delimiters stationary under the pointer until release.
    pub drag_reveal: Option<usize>,
}

#[derive(Default)]
pub struct Clicks {
    last: Option<Click>,
}

struct Click {
    modifiers: KeyModifiers,
    cell: (u16, u16),
    time: Instant,
    offset: usize,
    kind: ClickKind,
}

#[derive(PartialEq)]
enum ClickKind {
    Single,
    Double,
    Followed,
}

impl Clicks {
    pub fn followed(&mut self) {
        if let Some(click) = &mut self.last {
            click.kind = ClickKind::Followed;
        }
    }

    pub fn released(
        &self,
        m: MouseEvent,
        offset: usize,
    ) -> Option<KeyModifiers> {
        let click = self.last.as_ref()?;
        (m.kind == MouseEventKind::Up(MouseButton::Left)
            && click.kind == ClickKind::Single
            && click.cell == (m.column, m.row)
            && click.offset == offset)
            .then_some(click.modifiers)
    }
}

impl Selection {
    pub fn at(cursor: usize) -> Self {
        Self {
            anchor: cursor,
            cursor,
            drag_reveal: None,
        }
    }

    pub fn range(self) -> Range<usize> {
        self.anchor.min(self.cursor)..self.anchor.max(self.cursor)
    }

    pub fn mouse(
        &mut self,
        m: MouseEvent,
        hit: Option<(usize, usize)>,
        text: &str,
        clicks: &mut Clicks,
        now: Instant,
    ) -> Option<usize> {
        let cell = (m.column, m.row);
        if m.kind == MouseEventKind::Down(MouseButton::Left) {
            let last = clicks.last.take();
            let (index, offset) = hit?;
            if let Some(mut click) = last.filter(|c| {
                c.cell == cell && now.duration_since(c.time) <= Duration::from_millis(400)
            }) {
                // Revealing Markdown after the first click can shift the text.
                click.time = now;
                let range = match click.kind {
                    // The first click may have replaced the entire document.
                    ClickKind::Followed => {
                        clicks.last = Some(click);
                        return None;
                    }
                    ClickKind::Double => paragraph(text, click.offset),
                    ClickKind::Single => {
                        let range = word(text, click.offset);
                        click.kind = ClickKind::Double;
                        clicks.last = Some(click);
                        range
                    }
                };
                *self = Self {
                    anchor: range.start,
                    ..Self::at(range.end)
                };
            } else {
                clicks.last = Some(Click {
                    modifiers: m.modifiers,
                    cell,
                    time: now,
                    offset,
                    kind: ClickKind::Single,
                });
                self.drag_reveal = Some(self.cursor);
                self.anchor = offset;
                self.cursor = offset;
            }
            return Some(index);
        }
        if matches!(m.kind, MouseEventKind::Drag(_))
            || clicks.last.as_ref().is_some_and(|c| c.cell != cell)
        {
            clicks.last = None;
        }
        self.drag_reveal?;
        if m.kind == MouseEventKind::Up(MouseButton::Left) {
            self.drag_reveal = None;
        }
        let (index, offset) = hit?;
        self.cursor = offset;
        Some(index)
    }
}

pub fn word_jump(
    text: &str,
    cursor: usize,
    forward: bool,
) -> usize {
    let mut starts = text.unicode_word_indices().map(|(i, _)| i);
    if forward {
        starts.find(|&i| i > cursor).unwrap_or(text.len())
    } else {
        starts.rfind(|&i| i < cursor).unwrap_or(0)
    }
}

fn word(
    text: &str,
    offset: usize,
) -> Range<usize> {
    text.split_word_bound_indices()
        .map(|(start, part)| start..start + part.len())
        .find(|range| range.contains(&offset))
        .unwrap_or(offset..offset)
}

fn paragraph(
    text: &str,
    offset: usize,
) -> Range<usize> {
    let mut start = 0;
    let mut end = 0;
    let mut pos = 0;
    for line in text.split_inclusive('\n') {
        let next = pos + line.len();
        let body = line.trim_end_matches(['\r', '\n']);
        if body.trim().is_empty() {
            if offset < pos {
                return start..end;
            }
            if offset < next {
                return pos..next;
            }
            start = next;
        }
        end = pos + body.len();
        pos = next;
    }
    if offset == pos && text.ends_with('\n') {
        return pos..pos;
    }
    start..end
}
