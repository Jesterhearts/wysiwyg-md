use std::ops::Range;
use std::time::Duration;
use std::time::Instant;

use unicode_segmentation::GraphemeCursor;
use unicode_segmentation::UnicodeSegmentation;

use crate::terminal::event::KeyModifiers;
use crate::terminal::event::MouseButton;
use crate::terminal::event::MouseEvent;
use crate::terminal::event::MouseEventKind;

mod drag_scroll;

#[cfg(test)]
pub use drag_scroll::DRAG_EDGE_DELAY;
#[cfg(test)]
pub use drag_scroll::DRAG_SCROLL_INTERVAL;
pub use drag_scroll::DragAction;
pub use drag_scroll::DragScroll;
pub use drag_scroll::ScrollBounds;
pub use drag_scroll::ScrollDirection;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DragMode {
    Character {
        anchor_start: usize,
        anchor_end: usize,
    },
    Word {
        anchor_start: usize,
        anchor_end: usize,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DragReveal {
    pub anchor: usize,
    pub cursor: usize,
    pub mode: DragMode,
}

impl DragReveal {
    #[cfg(test)]
    pub fn character(
        anchor: usize,
        cursor: usize,
    ) -> Self {
        Self::character_with_anchor(anchor, cursor, anchor, anchor)
    }

    pub fn character_with_anchor(
        anchor: usize,
        cursor: usize,
        anchor_start: usize,
        anchor_end: usize,
    ) -> Self {
        Self {
            anchor,
            cursor,
            mode: DragMode::Character {
                anchor_start,
                anchor_end,
            },
        }
    }

    pub fn word(
        anchor: usize,
        cursor: usize,
        range: Range<usize>,
    ) -> Self {
        Self {
            anchor,
            cursor,
            mode: DragMode::Word {
                anchor_start: range.start.min(range.end),
                anchor_end: range.start.max(range.end),
            },
        }
    }
}

#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub struct Selection {
    pub anchor: usize,
    pub cursor: usize,
    // Keep Markdown delimiters stationary under the pointer until release.
    pub drag_reveal: Option<DragReveal>,
}

const MULTI_CLICK_WINDOW: Duration = Duration::from_millis(400);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TripleClickTarget {
    /// Restrict paragraph selection to these byte bounds (for example, a list
    /// item's clicked leaf block).
    Bounds(Range<usize>),
    /// Select this exact byte range without expanding to a paragraph (for
    /// example, a table cell's content, including empty cells).
    Exact(Range<usize>),
}

#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub struct ClickTargets {
    pub image_range: Option<Range<usize>>,
    pub word_range: Option<Range<usize>>,
    pub triple_click: Option<TripleClickTarget>,
    pub reveal_match: Option<Range<usize>>,
    pub window_bounds: Option<Range<usize>>,
    pub anchor_end: Option<usize>,
    pub character_selection: Option<(usize, usize)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DoubleClickContext {
    pub offset: usize,
    pub reveal: DragReveal,
    pub active_match: Option<Range<usize>>,
    pub window_bounds: Option<Range<usize>>,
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
    image_range: Option<Range<usize>>,
    reveal: DragReveal,
    active_match: Option<Range<usize>>,
    window_bounds: Option<Range<usize>>,
    kind: ClickKind,
}

#[derive(PartialEq)]
enum ClickKind {
    Single,
    Double,
    Extend,
    Followed,
}

impl Click {
    fn is_multi_click_continuation(
        &self,
        m: MouseEvent,
        now: Instant,
    ) -> bool {
        if m.kind != MouseEventKind::Down(MouseButton::Left)
            || self.cell != (m.column, m.row)
            || now.duration_since(self.time) > MULTI_CLICK_WINDOW
        {
            return false;
        }
        match self.kind {
            ClickKind::Followed => m.modifiers != KeyModifiers::SHIFT,
            ClickKind::Single | ClickKind::Double => {
                m.modifiers.is_empty() && self.modifiers.is_empty()
            }
            ClickKind::Extend => false,
        }
    }
}

impl Clicks {
    pub fn followed(&mut self) {
        if let Some(click) = &mut self.last {
            click.kind = ClickKind::Followed;
        }
    }

    pub fn is_click_release(
        &self,
        m: MouseEvent,
    ) -> bool {
        let Some(click) = self.last.as_ref() else {
            return false;
        };
        m.kind == MouseEventKind::Up(MouseButton::Left)
            && matches!(click.kind, ClickKind::Single | ClickKind::Extend)
            && click.cell == (m.column, m.row)
    }

    pub fn is_extend_release(
        &self,
        m: MouseEvent,
    ) -> bool {
        let Some(click) = self.last.as_ref() else {
            return false;
        };
        m.kind == MouseEventKind::Up(MouseButton::Left)
            && click.kind == ClickKind::Extend
            && click.cell == (m.column, m.row)
    }

    pub fn is_double_click_release(
        &self,
        m: MouseEvent,
    ) -> bool {
        let Some(click) = self.last.as_ref() else {
            return false;
        };
        m.kind == MouseEventKind::Up(MouseButton::Left)
            && click.kind == ClickKind::Double
            && click.cell == (m.column, m.row)
    }

    pub fn double_click_context(
        &self,
        m: MouseEvent,
        now: Instant,
    ) -> Option<DoubleClickContext> {
        let click = self.last.as_ref()?;
        (click.kind == ClickKind::Single
            && click.image_range.is_none()
            && click.is_multi_click_continuation(m, now))
        .then(|| DoubleClickContext {
            offset: click.offset,
            reveal: click.reveal,
            active_match: click.active_match.clone(),
            window_bounds: click.window_bounds.clone(),
        })
    }

    pub fn triple_click_offset(
        &self,
        m: MouseEvent,
        now: Instant,
    ) -> Option<usize> {
        let click = self.last.as_ref()?;
        (click.kind == ClickKind::Double && click.is_multi_click_continuation(m, now))
            .then_some(click.offset)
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
    pub fn move_to(
        &mut self,
        offset: usize,
        extend: bool,
    ) {
        if extend {
            self.cursor = offset;
        } else {
            *self = Self::at(offset);
        }
    }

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

    pub fn extend_drag(
        &mut self,
        offset: usize,
        target_range: Option<Range<usize>>,
        character_selection: Option<(usize, usize)>,
        text: &str,
    ) {
        let Some(reveal) = self.drag_reveal else {
            return;
        };
        self.apply_drag_mode(reveal.mode, offset, target_range, character_selection, text);
    }

    fn apply_drag_mode(
        &mut self,
        mode: DragMode,
        offset: usize,
        target_range: Option<Range<usize>>,
        character_selection: Option<(usize, usize)>,
        text: &str,
    ) {
        match mode {
            DragMode::Character { anchor_start, .. } => {
                let (anchor, cursor) = character_selection.unwrap_or((anchor_start, offset));
                self.anchor = anchor;
                self.cursor = cursor;
            }
            DragMode::Word {
                anchor_start,
                anchor_end,
            } => {
                let target = resolve_drag_word_range(text, offset, target_range);
                let (anchor, cursor) = extend_word_selection(anchor_start..anchor_end, target);
                self.anchor = anchor;
                self.cursor = cursor;
            }
        }
    }

    #[cfg(test)]
    pub fn mouse(
        &mut self,
        m: MouseEvent,
        hit: Option<(usize, usize)>,
        text: &str,
        clicks: &mut Clicks,
        now: Instant,
    ) -> Option<usize> {
        self.mouse_with_targets(m, hit, ClickTargets::default(), text, clicks, now)
    }

    pub fn mouse_with_targets(
        &mut self,
        m: MouseEvent,
        hit: Option<(usize, usize)>,
        targets: ClickTargets,
        text: &str,
        clicks: &mut Clicks,
        now: Instant,
    ) -> Option<usize> {
        let cell = (m.column, m.row);
        if m.kind == MouseEventKind::Down(MouseButton::Left) {
            let last = clicks.last.take();
            if let Some(mut click) = last.filter(|c| c.is_multi_click_continuation(m, now)) {
                // Revealing Markdown after the first click can shift the text
                // or reflow rows so the original cell no longer has a fresh
                // hit. Resolve same-cell multi-clicks before requiring `hit`.
                click.time = now;
                match click.kind {
                    // The first click may have replaced the entire document.
                    ClickKind::Followed => {
                        clicks.last = Some(click);
                        return None;
                    }
                    ClickKind::Double => {
                        let range = resolve_triple_click(text, click.offset, targets.triple_click);
                        *self = Self {
                            anchor: range.start,
                            ..Self::at(range.end)
                        };
                    }
                    ClickKind::Single => {
                        let range = click
                            .image_range
                            .clone()
                            .or_else(|| targets.word_range.clone())
                            .filter(|r| {
                                r.start <= r.end
                                    && r.end <= text.len()
                                    && text.is_char_boundary(r.start)
                                    && text.is_char_boundary(r.end)
                            })
                            .map(|r| snap_range_to_graphemes(text, r))
                            .unwrap_or_else(|| word(text, click.offset));
                        let reveal = DragReveal::word(self.anchor, self.cursor, range.clone());
                        click.kind = ClickKind::Double;
                        clicks.last = Some(click);
                        *self = Self {
                            anchor: range.start,
                            cursor: range.end,
                            drag_reveal: Some(reveal),
                        };
                    }
                    ClickKind::Extend => unreachable!("extend clicks do not chain multi-clicks"),
                }
                return hit.map(|(index, _)| index);
            }
            let (index, offset) = hit?;
            let shift_extend = m.modifiers == KeyModifiers::SHIFT;
            let (anchor_start, anchor_end) = if shift_extend {
                (self.anchor, self.anchor)
            } else {
                (offset, targets.anchor_end.unwrap_or(offset))
            };
            let reveal = DragReveal::character_with_anchor(
                self.anchor,
                self.cursor,
                anchor_start,
                anchor_end,
            );
            clicks.last = Some(Click {
                modifiers: m.modifiers,
                cell,
                time: now,
                offset,
                image_range: (!shift_extend).then_some(targets.image_range).flatten(),
                reveal,
                active_match: targets.reveal_match,
                window_bounds: targets.window_bounds,
                kind: if shift_extend {
                    ClickKind::Extend
                } else {
                    ClickKind::Single
                },
            });
            self.drag_reveal = Some(reveal);
            if shift_extend {
                let (anchor, cursor) = targets
                    .character_selection
                    .unwrap_or((anchor_start, offset));
                self.anchor = anchor;
                self.cursor = cursor;
            } else {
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
        let reveal = self.drag_reveal?;
        let pure_double_release = clicks.is_double_click_release(m);
        if m.kind == MouseEventKind::Up(MouseButton::Left) {
            self.drag_reveal = None;
        }
        if pure_double_release {
            // Keep the double-click word selection intact on release even if
            // revealing Markdown shifted a different token under the cell.
            return hit.map(|(index, _)| index);
        }
        let (index, offset) = hit?;
        let target_range = targets.image_range.or(targets.word_range);
        self.apply_drag_mode(
            reveal.mode,
            offset,
            target_range,
            targets.character_selection,
            text,
        );
        Some(index)
    }
}

pub fn word_jump(
    text: &str,
    cursor: usize,
    forward: bool,
) -> usize {
    // A newline ends a Unicode word. Keep the complete current line so
    // starting inside a word does not create a new boundary.
    if forward {
        let base = line_start(text, cursor);
        text[base..]
            .unicode_word_indices()
            .map(|(i, _)| base + i)
            .find(|&i| i > cursor)
            .unwrap_or(text.len())
    } else {
        let end = text[cursor..].find('\n').map_or(text.len(), |i| cursor + i);
        text[..end]
            .unicode_word_indices()
            .map(|(i, _)| i)
            .rfind(|&i| i < cursor)
            .unwrap_or(0)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SegmentKind {
    Space,
    Word,
    Punct,
}

fn classify_segment(part: &str) -> SegmentKind {
    if part.chars().all(char::is_whitespace) {
        SegmentKind::Space
    } else if part.chars().any(char::is_alphanumeric) {
        SegmentKind::Word
    } else {
        SegmentKind::Punct
    }
}

fn line_bounds(
    text: &str,
    cursor: usize,
) -> (usize, usize) {
    let start = text[..cursor].rfind(['\n', '\r']).map_or(0, |i| i + 1);
    let end = text[cursor..]
        .find(['\n', '\r'])
        .map_or(text.len(), |i| cursor + i);
    (start, end)
}

fn word_delete_backward_in_line(
    line: &str,
    local: usize,
) -> usize {
    let mut segments = line
        .split_word_bound_indices()
        .rev()
        .map(|(start, part)| (start, start + part.len(), classify_segment(part)))
        .skip_while(|&(start, _, _)| start >= local)
        .peekable();

    while let Some(&(_, _, SegmentKind::Space)) = segments.peek() {
        segments.next();
    }
    let Some((start, _, kind)) = segments.next() else {
        return 0;
    };
    if kind == SegmentKind::Word {
        return start;
    }
    let mut target = start;
    while let Some(&(prev_start, _, SegmentKind::Punct)) = segments.peek() {
        target = prev_start;
        segments.next();
    }
    target
}

fn word_delete_forward_in_line(
    line: &str,
    local: usize,
) -> usize {
    let mut segments = line
        .split_word_bound_indices()
        .map(|(start, part)| (start, start + part.len(), classify_segment(part)))
        .skip_while(|&(_, end, _)| end <= local)
        .peekable();

    while let Some(&(_, _, SegmentKind::Space)) = segments.peek() {
        segments.next();
    }
    let Some((_, end, kind)) = segments.next() else {
        return line.len();
    };
    if kind == SegmentKind::Word {
        return end;
    }
    let mut target = end;
    while let Some(&(_, next_end, SegmentKind::Punct)) = segments.peek() {
        target = next_end;
        segments.next();
    }
    target
}

pub fn word_delete_range(
    text: &str,
    cursor: usize,
    forward: bool,
) -> Range<usize> {
    let cursor = cursor.min(text.len());
    debug_assert!(text.is_char_boundary(cursor));
    let range = if forward {
        if cursor == text.len() {
            return cursor..cursor;
        }
        let after = &text[cursor..];
        if after.starts_with("\r\n") {
            cursor..cursor + 2
        } else if after.starts_with(['\n', '\r']) {
            cursor..cursor + 1
        } else {
            let (start, end) = line_bounds(text, cursor);
            let local_end = word_delete_forward_in_line(&text[start..end], cursor - start);
            cursor..start + local_end
        }
    } else {
        if cursor == 0 {
            return 0..0;
        }
        let before = &text[..cursor];
        if before.ends_with("\r\n") {
            cursor - 2..cursor
        } else if before.ends_with(['\n', '\r']) {
            cursor - 1..cursor
        } else {
            let (start, end) = line_bounds(text, cursor);
            let local_start = word_delete_backward_in_line(&text[start..end], cursor - start);
            start + local_start..cursor
        }
    };
    snap_range_to_graphemes(text, range)
}

fn snap_range_to_graphemes(
    text: &str,
    range: Range<usize>,
) -> Range<usize> {
    snap_boundary(text, range.start, false)..snap_boundary(text, range.end, true)
}

fn snap_boundary(
    text: &str,
    offset: usize,
    forward: bool,
) -> usize {
    let base = line_start(text, offset);
    let stop = text[offset..]
        .find('\n')
        .map_or(text.len(), |i| offset + i + 1);
    let slice = &text[base..stop];
    let mut cursor = GraphemeCursor::new(offset - base, slice.len(), true);
    if cursor.is_boundary(slice, 0).expect("complete slice") {
        offset
    } else if forward {
        base + cursor
            .next_boundary(slice, 0)
            .expect("complete slice")
            .unwrap_or(slice.len())
    } else {
        base + cursor
            .prev_boundary(slice, 0)
            .expect("complete slice")
            .unwrap_or(0)
    }
}

fn line_start(
    text: &str,
    offset: usize,
) -> usize {
    text[..offset].rfind('\n').map_or(0, |i| i + 1)
}

fn resolve_drag_word_range(
    text: &str,
    offset: usize,
    target_range: Option<Range<usize>>,
) -> Range<usize> {
    let offset = offset.min(text.len());
    target_range
        .filter(|r| {
            r.start <= r.end
                && r.end <= text.len()
                && text.is_char_boundary(r.start)
                && text.is_char_boundary(r.end)
        })
        .map(|r| snap_range_to_graphemes(text, r))
        .unwrap_or_else(|| drag_word_range(text, offset))
}

fn drag_word_range(
    text: &str,
    offset: usize,
) -> Range<usize> {
    let offset = offset.min(text.len());
    debug_assert!(text.is_char_boundary(offset));
    // Stop cleanly at line breaks and EOF instead of swallowing a newline when
    // the pointer moves past the end of a line.
    if offset == text.len() || text[offset..].starts_with(['\n', '\r']) {
        return offset..offset;
    }
    word(text, offset)
}

fn extend_word_selection(
    anchor_word: Range<usize>,
    target_word: Range<usize>,
) -> (usize, usize) {
    if target_word.start < anchor_word.start {
        (anchor_word.end.max(target_word.end), target_word.start)
    } else {
        (anchor_word.start, anchor_word.end.max(target_word.end))
    }
}

fn word(
    text: &str,
    offset: usize,
) -> Range<usize> {
    let offset = offset.min(text.len());
    let base = line_start(text, offset);
    let range = text[base..]
        .split_word_bound_indices()
        .map(|(start, part)| base + start..base + start + part.len())
        .find(|range| range.contains(&offset))
        .unwrap_or(offset..offset);
    snap_range_to_graphemes(text, range)
}

fn resolve_triple_click(
    text: &str,
    offset: usize,
    target: Option<TripleClickTarget>,
) -> Range<usize> {
    match target {
        Some(TripleClickTarget::Exact(range))
            if range.start <= range.end
                && range.end <= text.len()
                && text.is_char_boundary(range.start)
                && text.is_char_boundary(range.end) =>
        {
            range
        }
        Some(TripleClickTarget::Bounds(bounds)) => paragraph_in_bounds(text, offset, Some(bounds)),
        _ => paragraph(text, offset),
    }
}

fn paragraph_in_bounds(
    text: &str,
    offset: usize,
    bounds: Option<Range<usize>>,
) -> Range<usize> {
    let Some(bounds) = bounds else {
        return paragraph(text, offset);
    };
    let start = bounds.start.min(text.len());
    let end = bounds.end.min(text.len());
    if start >= end || !text.is_char_boundary(start) || !text.is_char_boundary(end) {
        return paragraph(text, offset);
    }
    let sub = &text[start..end];
    let local = offset.clamp(start, end) - start;
    let range = paragraph(sub, local);
    (start + range.start)..(start + range.end)
}

fn paragraph(
    text: &str,
    offset: usize,
) -> Range<usize> {
    let mut start = line_start(text, offset);
    let mut end = start;
    let mut pos = start;
    for line in text[start..].split_inclusive('\n') {
        let next = pos + line.len();
        let body = line.trim_end_matches(['\r', '\n']);
        if body.trim().is_empty() {
            if offset < pos {
                break;
            }
            if offset < next {
                return pos..next;
            }
            return offset..offset;
        }
        end = pos + body.len();
        pos = next;
    }
    if offset == pos && text.ends_with('\n') {
        return pos..pos;
    }
    while start > 0 {
        let previous = line_start(text, start - 1);
        if text[previous..start].trim().is_empty() {
            break;
        }
        start = previous;
    }
    start..end
}

#[cfg(test)]
mod tests {
    use super::paragraph;

    #[test]
    fn paragraph_at_eof_respects_blank_lines() {
        for newline in ["\n", "\r\n"] {
            let text = format!("first{newline}second");
            assert_eq!(paragraph(&text, text.len()), 0..text.len());
            let blank = format!("{text}{newline}   ");
            let end = blank.len();
            assert_eq!(paragraph(&blank, end - 1), end - 3..end);
            assert_eq!(paragraph(&blank, end), end..end);
            let terminated = format!("{blank}{newline}");
            let end = terminated.len();
            assert_eq!(paragraph(&terminated, end), end..end);
        }
    }

    #[test]
    fn resolve_triple_click_respects_exact_ranges_including_empty_cells() {
        use super::TripleClickTarget;
        use super::resolve_triple_click;

        let text = "| a |   |\n|---|---|\n| 1 | 2 |";
        let a = text.find('a').unwrap();
        assert_eq!(
            resolve_triple_click(text, a, Some(TripleClickTarget::Exact(a..a + 1))),
            a..a + 1
        );
        // An empty exact target stays empty instead of falling back to the full
        // table paragraph.
        let empty_pos = text.find("   ").unwrap();
        assert_eq!(
            resolve_triple_click(
                text,
                empty_pos,
                Some(TripleClickTarget::Exact(empty_pos..empty_pos))
            ),
            empty_pos..empty_pos
        );
        // An out-of-bounds or inverted exact target falls back safely.
        assert_eq!(
            resolve_triple_click(
                text,
                a,
                Some(TripleClickTarget::Exact(std::ops::Range {
                    start: 5,
                    end: 2
                }))
            ),
            0..text.len()
        );
        assert_eq!(
            resolve_triple_click(
                text,
                a,
                Some(TripleClickTarget::Exact(text.len()..text.len() + 1))
            ),
            0..text.len()
        );
    }

    use std::time::Duration;
    use std::time::Instant;

    use super::Clicks;
    use super::Selection;
    use crate::editor::Action;
    use crate::editor::key_action;
    use crate::layout::test_layout as layout;
    use crate::layout::test_selected_layout as selected_layout;
    use crate::terminal::event::KeyCode;
    use crate::terminal::event::KeyModifiers;

    #[test]
    fn repeated_click_after_navigation_ignores_the_new_document() {
        use crate::terminal::event::MouseButton::Left;
        use crate::terminal::event::MouseEvent;
        use crate::terminal::event::MouseEventKind::*;

        let mut clicks = Clicks::default();
        let start = Instant::now();
        let mut mouse = MouseEvent {
            kind: Down(Left),
            column: 1,
            row: 0,
            modifiers: KeyModifiers::NONE,
        };
        let mut selection = Selection::default();
        let original = "long first line\n[go](next.md)";
        for kind in [Down(Left), Up(Left)] {
            mouse.kind = kind;
            selection.mouse(mouse, Some((1, 17)), original, &mut clicks, start);
        }
        clicks.followed();
        let mut selection = Selection::default();
        for (ms, expected) in [(100, None), (600, Some(KeyModifiers::NONE))] {
            for kind in [Down(Left), Up(Left)] {
                mouse.kind = kind;
                selection.mouse(
                    mouse,
                    Some((0, 1)),
                    "[x](y)",
                    &mut clicks,
                    start + Duration::from_millis(ms),
                );
            }
            assert_eq!(clicks.released(mouse, 1), expected);
            assert_eq!(selection.cursor, usize::from(expected.is_some()));
        }
    }

    #[test]
    fn ctrl_click_keeps_press_modifiers_and_drag_cancels_navigation() {
        use crate::terminal::event::MouseButton::Left;
        use crate::terminal::event::MouseEvent;
        use crate::terminal::event::MouseEventKind::*;

        let text = "[go](file.md)";
        let page = layout(text, 0, 30, 3, false);
        let hit = page.hit(1, 0, 0, 3);
        let hit_offset = hit.unwrap().1;
        for drag in [false, true] {
            let mut selection = Selection::default();
            let mut clicks = Clicks::default();
            let mut mouse = MouseEvent {
                kind: Down(Left),
                column: 1,
                row: 0,
                modifiers: KeyModifiers::CONTROL,
            };
            selection.mouse(mouse, hit, text, &mut clicks, Instant::now());
            assert_eq!(clicks.released(mouse, hit_offset), None);
            if drag {
                mouse.kind = Drag(Left);
                mouse.column = 2;
                selection.mouse(
                    mouse,
                    page.hit(2, 0, 0, 3),
                    text,
                    &mut clicks,
                    Instant::now(),
                );
            }
            mouse.kind = Up(Left);
            mouse.column = 1;
            mouse.modifiers = KeyModifiers::NONE;
            selection.mouse(mouse, hit, text, &mut clicks, Instant::now());
            assert_eq!(
                clicks.released(mouse, hit_offset),
                (!drag).then_some(KeyModifiers::CONTROL)
            );
        }
    }

    #[test]
    fn control_arrows_jump_between_unicode_word_starts() {
        let text = "cafe\u{301},  don't\r\n界";
        let second = text.find("don't").unwrap();
        let third = text.find('界').unwrap();
        for (start, key, expected) in [
            (0, KeyCode::Left, 0),
            (0, KeyCode::Right, second),
            (second + 2, KeyCode::Left, second),
            (second + 2, KeyCode::Right, third),
            (third, KeyCode::Left, second),
            (third, KeyCode::Right, text.len()),
            (text.len(), KeyCode::Right, text.len()),
        ] {
            let page = layout(text, start, 30, 5, false);
            let action = key_action(
                key,
                &page,
                || text,
                Selection::at(start),
                "\n",
                KeyModifiers::CONTROL,
            );
            assert!(matches!(action, Action::Move(i) if i == expected));
        }
    }

    #[test]
    fn repeated_clicks_keep_the_first_target_when_markers_appear() {
        use crate::terminal::event::MouseButton::Left;
        use crate::terminal::event::MouseEvent;
        use crate::terminal::event::MouseEventKind::*;
        let source = "before\r\n \r\n**cafe\u{301}** here\r\nnext\r\n\r\nafter";
        let mut selection = Selection::default();
        let mut clicks = Clicks::default();
        let start = Instant::now();
        for (ms, expected) in [
            (500, ""),
            (600, "cafe\u{301}"),
            (700, "**cafe\u{301}** here\r\nnext"),
            (800, ""),
            (1300, ""),
        ] {
            for kind in [Down(Left), Up(Left)] {
                let page = selected_layout(source, selection, 40, 10, false);
                let m = MouseEvent {
                    kind,
                    column: 1,
                    row: 2,
                    modifiers: KeyModifiers::NONE,
                };
                selection.mouse(
                    m,
                    page.hit(1, 2, 0, 10),
                    source,
                    &mut clicks,
                    start + Duration::from_millis(ms),
                );
            }
            assert_eq!(&source[selection.range()], expected);
        }
    }

    #[test]
    fn word_delete_range_handles_words_spaces_punctuation_unicode_and_newlines() {
        use super::word_delete_range;

        // Backward deletion across words, multiple spaces, and cursor inside
        // spaces.
        let text = "hello   world";
        assert_eq!(word_delete_range(text, 0, false), 0..0);
        assert_eq!(word_delete_range(text, text.len(), false), 8..13);
        assert_eq!(word_delete_range(text, 8, false), 0..8);
        assert_eq!(word_delete_range(text, 6, false), 0..6);
        assert_eq!(word_delete_range(text, 10, false), 8..10);

        // Forward deletion mirrors backward deletion.
        assert_eq!(word_delete_range(text, 0, true), 0..5);
        assert_eq!(word_delete_range(text, 5, true), 5..13);
        assert_eq!(word_delete_range(text, 6, true), 6..13);
        assert_eq!(word_delete_range(text, 10, true), 10..13);
        assert_eq!(word_delete_range(text, text.len(), true), 13..13);

        // Contractions, combining marks, and CJK keep full Unicode words
        // intact.
        let unicode = "cafe\u{301},  don't 界";
        let comma = unicode.find(',').unwrap();
        let dont = unicode.find("don't").unwrap();
        let apostrophe_after = dont + 4;
        let cjk = unicode.find('界').unwrap();
        assert_eq!(
            word_delete_range(unicode, unicode.len(), false),
            cjk..unicode.len()
        );
        assert_eq!(word_delete_range(unicode, cjk, false), dont..cjk);
        assert_eq!(
            word_delete_range(unicode, apostrophe_after, false),
            dont..apostrophe_after
        );
        assert_eq!(
            word_delete_range(unicode, apostrophe_after, true),
            apostrophe_after..dont + 5
        );
        assert_eq!(word_delete_range(unicode, dont, false), comma..dont);
        assert_eq!(word_delete_range(unicode, comma, false), 0..comma);
        assert_eq!(word_delete_range(unicode, 0, true), 0..comma);

        // Punctuation runs and Markdown delimiters delete as runs, separate
        // from words.
        let md = "**bold** text";
        assert_eq!(word_delete_range(md, 8, false), 6..8);
        assert_eq!(word_delete_range(md, 9, false), 6..9);
        assert_eq!(word_delete_range(md, 6, false), 2..6);
        assert_eq!(word_delete_range(md, 2, false), 0..2);
        assert_eq!(word_delete_range(md, 0, true), 0..2);
        assert_eq!(word_delete_range(md, 1, true), 1..2);
        assert_eq!(word_delete_range(md, 2, true), 2..6);
        assert_eq!(word_delete_range(md, 6, true), 6..8);
        assert_eq!(word_delete_range(md, 8, true), 8..13);

        // Underscore runs and paths behave cleanly.
        let path = "dir/sub/file.md";
        assert_eq!(word_delete_range(path, path.len(), false), 8..15);
        assert_eq!(word_delete_range(path, 8, false), 7..8);
        assert_eq!(word_delete_range(path, 7, false), 4..7);
        assert_eq!(word_delete_range("___", 1, false), 0..1);
        assert_eq!(word_delete_range("___", 1, true), 1..3);

        // Never cross line breaks while deleting words or indentation; delete
        // one line break at a time (keeping CRLF intact) when adjacent to it.
        let lines = "hello\n   world\r\n\r\nend";
        assert_eq!(word_delete_range(lines, 0, true), 0..5);
        assert_eq!(word_delete_range(lines, 5, true), 5..6);
        assert_eq!(word_delete_range(lines, 6, false), 5..6);
        assert_eq!(word_delete_range(lines, 9, false), 6..9);
        assert_eq!(word_delete_range(lines, 14, true), 14..16);
        assert_eq!(word_delete_range(lines, 16, false), 14..16);
        assert_eq!(word_delete_range(lines, 16, true), 16..18);
        assert_eq!(word_delete_range(lines, 18, false), 16..18);
        assert_eq!(word_delete_range("foo   \nbar", 3, true), 3..6);
        assert_eq!(word_delete_range("a\rb", 2, false), 1..2);
        assert_eq!(word_delete_range("a\rb", 1, true), 1..2);
        assert_eq!(word_delete_range("", 0, false), 0..0);
        assert_eq!(word_delete_range("", 0, true), 0..0);

        // Word deletions never split multi-codepoint Unicode grapheme clusters
        // even when UAX #29 word boundaries fall inside a grapheme (e.g. Thai
        // SARA AM).
        for cluster in ["\u{0E01}\u{0E33}", "\u{0E19}\u{0E49}\u{0E33}"] {
            assert_eq!(word_delete_range(cluster, 0, true), 0..cluster.len());
            assert_eq!(
                word_delete_range(cluster, cluster.len(), false),
                0..cluster.len()
            );
            let surrounded = format!("hi {cluster} ok");
            let start = 3;
            let end = start + cluster.len();
            assert_eq!(word_delete_range(&surrounded, 2, true), 2..end);
            assert_eq!(word_delete_range(&surrounded, start, true), start..end);
            assert_eq!(word_delete_range(&surrounded, end, false), start..end);
            assert_eq!(
                word_delete_range(&surrounded, end + 1, false),
                start..end + 1
            );
        }
    }

    #[test]
    fn double_click_drag_extends_selection_word_by_word_in_both_directions() {
        use crate::terminal::event::MouseButton::Left;
        use crate::terminal::event::MouseEvent;
        use crate::terminal::event::MouseEventKind::*;

        let text = "alpha beta gamma delta";
        let page = layout(text, 0, 40, 3, false);
        let mut selection = Selection::default();
        let mut clicks = Clicks::default();
        let t0 = Instant::now();
        let event = |kind, column| MouseEvent {
            kind,
            column,
            row: 0,
            modifiers: KeyModifiers::NONE,
        };

        // First click on 'e' in "beta" (col 7), then release.
        for kind in [Down(Left), Up(Left)] {
            selection.mouse(event(kind, 7), page.hit(7, 0, 0, 3), text, &mut clicks, t0);
        }
        assert_eq!(&text[selection.range()], "");

        // Second click down selects "beta" and starts a word drag.
        let t1 = t0 + Duration::from_millis(100);
        selection.mouse(
            event(Down(Left), 7),
            page.hit(7, 0, 0, 3),
            text,
            &mut clicks,
            t1,
        );
        assert_eq!(&text[selection.range()], "beta");
        assert_eq!((selection.anchor, selection.cursor), (6, 10));
        assert!(selection.drag_reveal.is_some());

        // Drag forward onto "gamma", trailing space, "delta", back to "beta",
        // then backward across leading space onto "alpha".
        for (col, expected_anchor, expected_cursor, expected_text) in [
            (13, 6, 16, "beta gamma"),
            (16, 6, 17, "beta gamma "),
            (18, 6, 22, "beta gamma delta"),
            (8, 6, 10, "beta"),
            (5, 10, 5, " beta"),
            (2, 10, 0, "alpha beta"),
        ] {
            selection.mouse(
                event(Drag(Left), col),
                page.hit(col, 0, 0, 3),
                text,
                &mut clicks,
                t1 + Duration::from_millis(20),
            );
            assert_eq!(
                (selection.anchor, selection.cursor),
                (expected_anchor, expected_cursor)
            );
            assert_eq!(&text[selection.range()], expected_text);
            assert!(selection.drag_reveal.is_some());
        }

        // Release ends the word drag and keeps the backward selection.
        selection.mouse(
            event(Up(Left), 2),
            page.hit(2, 0, 0, 3),
            text,
            &mut clicks,
            t1 + Duration::from_millis(40),
        );
        assert!(selection.drag_reveal.is_none());
        assert_eq!((selection.anchor, selection.cursor), (10, 0));
        assert_eq!(&text[selection.range()], "alpha beta");

        // A quick click at the original cell after dragging starts a fresh
        // single click rather than a triple-click.
        let t2 = t1 + Duration::from_millis(80);
        selection.mouse(
            event(Down(Left), 7),
            page.hit(7, 0, 0, 3),
            text,
            &mut clicks,
            t2,
        );
        assert_eq!((selection.anchor, selection.cursor), (7, 7));
    }

    #[test]
    fn double_click_drag_handles_line_breaks_eof_coalesced_release_and_graphemes() {
        use crate::terminal::event::MouseButton::Left;
        use crate::terminal::event::MouseEvent;
        use crate::terminal::event::MouseEventKind::*;

        // Line breaks (LF and CRLF), blank lines, and dragging past EOL.
        for nl in ["\n", "\r\n"] {
            let text = format!("one two{nl}{nl}three four");
            let page = layout(&text, 0, 40, 5, false);
            let mut selection = Selection::default();
            let mut clicks = Clicks::default();
            let t0 = Instant::now();
            let ev = |kind, column, row| MouseEvent {
                kind,
                column,
                row,
                modifiers: KeyModifiers::NONE,
            };

            for kind in [Down(Left), Up(Left)] {
                selection.mouse(ev(kind, 1, 0), page.hit(1, 0, 0, 5), &text, &mut clicks, t0);
            }
            let t1 = t0 + Duration::from_millis(50);
            selection.mouse(
                ev(Down(Left), 1, 0),
                page.hit(1, 0, 0, 5),
                &text,
                &mut clicks,
                t1,
            );
            assert_eq!(&text[selection.range()], "one");

            // Dragging past the end of line 0 stops at EOL without swallowing
            // the line break.
            selection.mouse(
                ev(Drag(Left), 25, 0),
                page.hit(25, 0, 0, 5),
                &text,
                &mut clicks,
                t1,
            );
            assert_eq!(&text[selection.range()], "one two");

            // Dragging onto the blank line extends through the first line
            // break, and dragging onto "three" selects the full word.
            selection.mouse(
                ev(Drag(Left), 0, 1),
                page.hit(0, 1, 0, 5),
                &text,
                &mut clicks,
                t1,
            );
            assert_eq!(&text[selection.range()], format!("one two{nl}"));

            selection.mouse(
                ev(Drag(Left), 2, 2),
                page.hit(2, 2, 0, 5),
                &text,
                &mut clicks,
                t1,
            );
            assert_eq!(&text[selection.range()], format!("one two{nl}{nl}three"));

            selection.mouse(
                ev(Up(Left), 2, 2),
                page.hit(2, 2, 0, 5),
                &text,
                &mut clicks,
                t1,
            );
            assert!(selection.drag_reveal.is_none());
            assert_eq!(&text[selection.range()], format!("one two{nl}{nl}three"));
        }

        // Double-click at EOF and drag left selects backward by whole words,
        // and coalesced Down->Up on another cell extends word-by-word.
        let line = "alpha beta";
        let page = layout(line, 0, 40, 3, false);
        let mut selection = Selection::default();
        let mut clicks = Clicks::default();
        let t0 = Instant::now();
        let ev = |kind, column| MouseEvent {
            kind,
            column,
            row: 0,
            modifiers: KeyModifiers::NONE,
        };
        for kind in [Down(Left), Up(Left)] {
            selection.mouse(ev(kind, 20), page.hit(20, 0, 0, 3), line, &mut clicks, t0);
        }
        let t1 = t0 + Duration::from_millis(50);
        selection.mouse(
            ev(Down(Left), 20),
            page.hit(20, 0, 0, 3),
            line,
            &mut clicks,
            t1,
        );
        assert_eq!(selection.range(), line.len()..line.len());
        selection.mouse(ev(Up(Left), 8), page.hit(8, 0, 0, 3), line, &mut clicks, t1);
        assert_eq!((selection.anchor, selection.cursor), (line.len(), 6));
        assert_eq!(&line[selection.range()], "beta");
        assert!(selection.drag_reveal.is_none());

        // Grapheme clusters (including Thai SARA AM where UAX #29 word
        // boundaries fall inside a grapheme) and contractions stay intact.
        let unicode = "don't \u{0E01}\u{0E33} 界";
        let mut selection = Selection::default();
        let mut clicks = Clicks::default();
        let thai_start = unicode.find('\u{0E01}').unwrap();
        let thai_end = thai_start + "\u{0E01}\u{0E33}".len();
        for kind in [Down(Left), Up(Left)] {
            selection.mouse(ev(kind, 1), Some((0, 1)), unicode, &mut clicks, t0);
        }
        selection.mouse(
            ev(Down(Left), 1),
            Some((0, 1)),
            unicode,
            &mut clicks,
            t0 + Duration::from_millis(50),
        );
        assert_eq!(&unicode[selection.range()], "don't");
        selection.mouse(
            ev(Drag(Left), 7),
            Some((0, thai_start)),
            unicode,
            &mut clicks,
            t0 + Duration::from_millis(60),
        );
        assert_eq!(selection.range(), 0..thai_end);
        assert_eq!(&unicode[selection.range()], "don't \u{0E01}\u{0E33}");
    }

    #[test]
    fn shift_click_extends_from_anchor_supports_drag_and_blocks_multi_clicks() {
        use crate::terminal::event::MouseButton::Left;
        use crate::terminal::event::MouseEvent;
        use crate::terminal::event::MouseEventKind::*;

        let text = "alpha beta gamma delta";
        let page = layout(text, 0, 40, 3, false);
        let mut selection = Selection::at(6); // start of "beta"
        let mut clicks = Clicks::default();
        let t0 = Instant::now();
        let ev = |kind, column, modifiers| MouseEvent {
            kind,
            column,
            row: 0,
            modifiers,
        };

        // Forward Shift-click extends from anchor (6) to clicked offset (16).
        for kind in [Down(Left), Up(Left)] {
            let m = ev(kind, 16, KeyModifiers::SHIFT);
            selection.mouse(m, page.hit(16, 0, 0, 3), text, &mut clicks, t0);
            assert_eq!(clicks.released(m, 16), None);
        }
        assert_eq!((selection.anchor, selection.cursor), (6, 16));
        assert_eq!(&text[selection.range()], "beta gamma");
        assert!(selection.drag_reveal.is_none());

        // Subsequent Shift-click keeps anchor (6) and moves cursor forward
        // (22), then backward across anchor (0).
        let t1 = t0 + Duration::from_millis(50);
        for (col, expected_cursor, expected_text) in
            [(22, 22, "beta gamma delta"), (0, 0, "alpha ")]
        {
            for kind in [Down(Left), Up(Left)] {
                selection.mouse(
                    ev(kind, col, KeyModifiers::SHIFT),
                    page.hit(col, 0, 0, 3),
                    text,
                    &mut clicks,
                    t1,
                );
            }
            assert_eq!((selection.anchor, selection.cursor), (6, expected_cursor));
            assert_eq!(&text[selection.range()], expected_text);
        }

        // Shift-click followed immediately by Shift-click or plain click at the
        // same cell never triggers a double-click.
        let t2 = t1 + Duration::from_millis(50);
        for kind in [Down(Left), Up(Left)] {
            selection.mouse(
                ev(kind, 10, KeyModifiers::SHIFT),
                page.hit(10, 0, 0, 3),
                text,
                &mut clicks,
                t2,
            );
        }
        assert_eq!((selection.anchor, selection.cursor), (6, 10));
        let t3 = t2 + Duration::from_millis(50);
        for kind in [Down(Left), Up(Left)] {
            selection.mouse(
                ev(kind, 10, KeyModifiers::SHIFT),
                page.hit(10, 0, 0, 3),
                text,
                &mut clicks,
                t3,
            );
        }
        assert_eq!((selection.anchor, selection.cursor), (6, 10));
        let t4 = t3 + Duration::from_millis(50);
        for kind in [Down(Left), Up(Left)] {
            selection.mouse(
                ev(kind, 10, KeyModifiers::NONE),
                page.hit(10, 0, 0, 3),
                text,
                &mut clicks,
                t4,
            );
        }
        assert_eq!((selection.anchor, selection.cursor), (10, 10));

        // Plain click then rapid Shift-click at the same cell does not
        // double-click, and dragging after Shift-Down keeps the anchor even if
        // Shift is released before Drag/Up.
        let t5 = t4 + Duration::from_millis(50);
        selection.mouse(
            ev(Down(Left), 10, KeyModifiers::SHIFT),
            page.hit(10, 0, 0, 3),
            text,
            &mut clicks,
            t5,
        );
        assert_eq!((selection.anchor, selection.cursor), (10, 10));
        selection.mouse(
            ev(Drag(Left), 16, KeyModifiers::NONE),
            page.hit(16, 0, 0, 3),
            text,
            &mut clicks,
            t5 + Duration::from_millis(10),
        );
        selection.mouse(
            ev(Up(Left), 16, KeyModifiers::NONE),
            page.hit(16, 0, 0, 3),
            text,
            &mut clicks,
            t5 + Duration::from_millis(20),
        );
        assert_eq!((selection.anchor, selection.cursor), (10, 16));
        assert!(selection.drag_reveal.is_none());

        // Double-click word selection followed by rapid Shift-click at the same
        // cell does not triple-click and keeps the word's anchor.
        let t6 = t5 + Duration::from_secs(1);
        for (dt, kind) in [
            (0, Down(Left)),
            (10, Up(Left)),
            (60, Down(Left)),
            (70, Up(Left)),
        ] {
            selection.mouse(
                ev(kind, 8, KeyModifiers::NONE),
                page.hit(8, 0, 0, 3),
                text,
                &mut clicks,
                t6 + Duration::from_millis(dt),
            );
        }
        assert_eq!((selection.anchor, selection.cursor), (6, 10));
        for kind in [Down(Left), Up(Left)] {
            selection.mouse(
                ev(kind, 8, KeyModifiers::SHIFT),
                page.hit(8, 0, 0, 3),
                text,
                &mut clicks,
                t6 + Duration::from_millis(120),
            );
        }
        assert_eq!((selection.anchor, selection.cursor), (6, 8));

        // Rapid Alt-clicks at the same cell do not double-click, and a
        // subsequent plain click at the same cell does not double-click.
        let t7 = t6 + Duration::from_secs(1);
        for (dt, modifiers) in [
            (0, KeyModifiers::ALT),
            (60, KeyModifiers::ALT),
            (120, KeyModifiers::NONE),
        ] {
            for kind in [Down(Left), Up(Left)] {
                selection.mouse(
                    ev(kind, 7, modifiers),
                    page.hit(7, 0, 0, 3),
                    text,
                    &mut clicks,
                    t7 + Duration::from_millis(dt),
                );
            }
            assert_eq!((selection.anchor, selection.cursor), (7, 7));
        }
    }
}
