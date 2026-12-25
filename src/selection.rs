use std::ops::Range;
use std::time::Duration;
use std::time::Instant;

use crossterm::event::KeyModifiers;
use crossterm::event::MouseButton;
use crossterm::event::MouseEvent;
use crossterm::event::MouseEventKind;
use unicode_segmentation::GraphemeCursor;
use unicode_segmentation::UnicodeSegmentation;

pub const DRAG_SCROLL_INTERVAL: Duration = Duration::from_millis(50);
// Wait briefly before auto-scrolling when the pointer reaches row 0 with no tab
// bar above it, so dragging onto the first visible line and releasing does not
// shift the text away before MouseUp.
pub const DRAG_EDGE_DELAY: Duration = Duration::from_millis(200);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScrollDirection {
    Up,
    Down,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScrollBounds {
    pub can_up: bool,
    pub can_down: bool,
}

impl ScrollBounds {
    pub fn can_scroll(
        self,
        direction: ScrollDirection,
    ) -> bool {
        match direction {
            ScrollDirection::Up => self.can_up,
            ScrollDirection::Down => self.can_down,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DragScrollZone {
    pub direction: ScrollDirection,
    pub outside_body: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DragScrollStep {
    pub direction: ScrollDirection,
    pub column: u16,
    pub outside_body: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DragAction {
    Body,
    HoldOutside {
        direction: ScrollDirection,
        column: u16,
    },
    Step(DragScrollStep),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DragScroll {
    #[default]
    Idle,
    Active {
        saw_below_top: bool,
    },
    Scrolling {
        direction: ScrollDirection,
        column: u16,
        outside_body: bool,
        next_tick: Instant,
        saw_below_top: bool,
    },
}

pub fn drag_scroll_zone(
    row: u16,
    bar_height: u16,
    body_height: u16,
    saw_below_top: bool,
) -> Option<DragScrollZone> {
    if body_height == 0 {
        return None;
    }
    if row < bar_height {
        return Some(DragScrollZone {
            direction: ScrollDirection::Up,
            outside_body: true,
        });
    }
    if row >= bar_height.saturating_add(body_height) {
        return Some(DragScrollZone {
            direction: ScrollDirection::Down,
            outside_body: true,
        });
    }
    if bar_height == 0 && row == 0 && saw_below_top {
        return Some(DragScrollZone {
            direction: ScrollDirection::Up,
            outside_body: false,
        });
    }
    None
}

impl DragScroll {
    pub fn begin(down_row: u16) -> Self {
        Self::Active {
            saw_below_top: down_row > 0,
        }
    }

    pub fn deadline(&self) -> Option<Instant> {
        match *self {
            Self::Scrolling { next_tick, .. } => Some(next_tick),
            Self::Idle | Self::Active { .. } => None,
        }
    }

    pub fn on_drag(
        &mut self,
        column: u16,
        row: u16,
        bar_height: u16,
        body_height: u16,
        bounds: ScrollBounds,
        now: Instant,
    ) -> DragAction {
        let saw_below_top = self.saw_below_top() || row > 0;
        let Some(zone) = drag_scroll_zone(row, bar_height, body_height, saw_below_top) else {
            *self = Self::Active { saw_below_top };
            return DragAction::Body;
        };
        if !bounds.can_scroll(zone.direction) {
            *self = Self::Active { saw_below_top };
            return if zone.outside_body {
                DragAction::HoldOutside {
                    direction: zone.direction,
                    column,
                }
            } else {
                DragAction::Body
            };
        }
        match *self {
            Self::Scrolling {
                direction,
                next_tick,
                ..
            } if direction == zone.direction => {
                if now >= next_tick {
                    *self = Self::Scrolling {
                        direction: zone.direction,
                        column,
                        outside_body: zone.outside_body,
                        next_tick: now + DRAG_SCROLL_INTERVAL,
                        saw_below_top,
                    };
                    DragAction::Step(DragScrollStep {
                        direction: zone.direction,
                        column,
                        outside_body: zone.outside_body,
                    })
                } else {
                    *self = Self::Scrolling {
                        direction: zone.direction,
                        column,
                        outside_body: zone.outside_body,
                        next_tick,
                        saw_below_top,
                    };
                    if zone.outside_body {
                        DragAction::HoldOutside {
                            direction: zone.direction,
                            column,
                        }
                    } else {
                        DragAction::Body
                    }
                }
            }
            _ if zone.outside_body => {
                *self = Self::Scrolling {
                    direction: zone.direction,
                    column,
                    outside_body: true,
                    next_tick: now + DRAG_SCROLL_INTERVAL,
                    saw_below_top,
                };
                DragAction::Step(DragScrollStep {
                    direction: zone.direction,
                    column,
                    outside_body: true,
                })
            }
            _ => {
                *self = Self::Scrolling {
                    direction: zone.direction,
                    column,
                    outside_body: false,
                    next_tick: now + DRAG_EDGE_DELAY,
                    saw_below_top,
                };
                DragAction::Body
            }
        }
    }

    pub fn on_tick(
        &mut self,
        now: Instant,
    ) -> Option<DragScrollStep> {
        let Self::Scrolling {
            direction,
            column,
            outside_body,
            next_tick,
            saw_below_top,
        } = *self
        else {
            return None;
        };
        if now < next_tick {
            return None;
        }
        *self = Self::Scrolling {
            direction,
            column,
            outside_body,
            next_tick: now + DRAG_SCROLL_INTERVAL,
            saw_below_top,
        };
        Some(DragScrollStep {
            direction,
            column,
            outside_body,
        })
    }

    pub fn reset(&mut self) {
        *self = Self::Idle;
    }

    fn saw_below_top(&self) -> bool {
        match *self {
            Self::Idle => false,
            Self::Active { saw_below_top } | Self::Scrolling { saw_below_top, .. } => saw_below_top,
        }
    }

    pub fn stop_scrolling(&mut self) {
        if let Self::Scrolling { saw_below_top, .. } = *self {
            *self = Self::Active { saw_below_top };
        }
    }
}

#[derive(Clone, Copy, Default, Debug, PartialEq)]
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
    image_range: Option<Range<usize>>,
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

    pub fn is_click_release(
        &self,
        m: MouseEvent,
    ) -> bool {
        let Some(click) = self.last.as_ref() else {
            return false;
        };
        m.kind == MouseEventKind::Up(MouseButton::Left)
            && click.kind == ClickKind::Single
            && click.cell == (m.column, m.row)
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

    #[cfg(test)]
    pub fn mouse(
        &mut self,
        m: MouseEvent,
        hit: Option<(usize, usize)>,
        text: &str,
        clicks: &mut Clicks,
        now: Instant,
    ) -> Option<usize> {
        self.mouse_with_image(m, hit, None, text, clicks, now)
    }

    pub fn mouse_with_image(
        &mut self,
        m: MouseEvent,
        hit: Option<(usize, usize)>,
        image_range: Option<Range<usize>>,
        text: &str,
        clicks: &mut Clicks,
        now: Instant,
    ) -> Option<usize> {
        let cell = (m.column, m.row);
        if m.kind == MouseEventKind::Down(MouseButton::Left) {
            let last = clicks.last.take();
            if let Some(mut click) = last.filter(|c| {
                c.cell == cell && now.duration_since(c.time) <= Duration::from_millis(400)
            }) {
                // Revealing Markdown after the first click can shift the text
                // or reflow rows so the original cell no longer has a fresh
                // hit. Resolve same-cell multi-clicks before requiring `hit`.
                click.time = now;
                let range = match click.kind {
                    // The first click may have replaced the entire document.
                    ClickKind::Followed => {
                        clicks.last = Some(click);
                        return None;
                    }
                    ClickKind::Double => paragraph(text, click.offset),
                    ClickKind::Single => {
                        let range = click
                            .image_range
                            .clone()
                            .filter(|r| r.end <= text.len())
                            .map(|r| snap_range_to_graphemes(text, r))
                            .unwrap_or_else(|| word(text, click.offset));
                        click.kind = ClickKind::Double;
                        clicks.last = Some(click);
                        range
                    }
                };
                *self = Self {
                    anchor: range.start,
                    ..Self::at(range.end)
                };
                return hit.map(|(index, _)| index);
            }
            let (index, offset) = hit?;
            clicks.last = Some(Click {
                modifiers: m.modifiers,
                cell,
                time: now,
                offset,
                image_range,
                kind: ClickKind::Single,
            });
            self.drag_reveal = Some(self.cursor);
            self.anchor = offset;
            self.cursor = offset;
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

fn word(
    text: &str,
    offset: usize,
) -> Range<usize> {
    let base = line_start(text, offset);
    text[base..]
        .split_word_bound_indices()
        .map(|(start, part)| base + start..base + start + part.len())
        .find(|range| range.contains(&offset))
        .unwrap_or(offset..offset)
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
    use std::time::Duration;
    use std::time::Instant;

    use super::DRAG_EDGE_DELAY;
    use super::DRAG_SCROLL_INTERVAL;
    use super::DragAction;
    use super::DragScroll;
    use super::DragScrollStep;
    use super::DragScrollZone;
    use super::ScrollBounds;
    use super::ScrollDirection;
    use super::drag_scroll_zone;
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
    fn drag_scroll_state_machine_transitions_and_zones() {
        assert_eq!(drag_scroll_zone(0, 0, 0, true), None);
        assert_eq!(drag_scroll_zone(0, 0, 5, false), None);
        assert_eq!(
            drag_scroll_zone(0, 0, 5, true),
            Some(DragScrollZone {
                direction: ScrollDirection::Up,
                outside_body: false,
            })
        );
        assert_eq!(drag_scroll_zone(4, 0, 5, true), None);
        assert_eq!(
            drag_scroll_zone(5, 0, 5, true),
            Some(DragScrollZone {
                direction: ScrollDirection::Down,
                outside_body: true,
            })
        );
        assert_eq!(
            drag_scroll_zone(0, 1, 5, false),
            Some(DragScrollZone {
                direction: ScrollDirection::Up,
                outside_body: true,
            })
        );
        assert_eq!(drag_scroll_zone(1, 1, 5, true), None);
        assert_eq!(
            drag_scroll_zone(6, 1, 5, false),
            Some(DragScrollZone {
                direction: ScrollDirection::Down,
                outside_body: true,
            })
        );

        let t0 = Instant::now();
        let both = ScrollBounds {
            can_up: true,
            can_down: true,
        };

        // Starting on row 0 without a tab bar does not auto-scroll on
        // horizontal drags along row 0.
        let mut drag = DragScroll::begin(0);
        assert_eq!(drag.deadline(), None);
        assert_eq!(drag.on_drag(8, 0, 0, 5, both, t0), DragAction::Body);
        assert_eq!(drag.deadline(), None);

        // Moving below row 0 and returning to row 0 arms the edge delay without
        // shifting immediately, preserves the deadline across horizontal moves,
        // and fires on tick.
        assert_eq!(drag.on_drag(8, 2, 0, 5, both, t0), DragAction::Body);
        assert_eq!(drag.on_drag(4, 0, 0, 5, both, t0), DragAction::Body);
        assert_eq!(drag.deadline(), Some(t0 + DRAG_EDGE_DELAY));
        let t_mid = t0 + Duration::from_millis(50);
        assert_eq!(drag.on_drag(9, 0, 0, 5, both, t_mid), DragAction::Body);
        assert_eq!(drag.deadline(), Some(t0 + DRAG_EDGE_DELAY));
        assert_eq!(drag.on_tick(t_mid), None);
        let t_fire = t0 + DRAG_EDGE_DELAY;
        assert_eq!(
            drag.on_tick(t_fire),
            Some(DragScrollStep {
                direction: ScrollDirection::Up,
                column: 9,
                outside_body: false,
            })
        );
        assert_eq!(drag.deadline(), Some(t_fire + DRAG_SCROLL_INTERVAL));

        // Dragging onto the footer steps immediately, rate-limits rapid motion,
        // and steps again once the interval elapses.
        let t_down = t_fire + Duration::from_millis(10);
        assert_eq!(
            drag.on_drag(3, 5, 0, 5, both, t_down),
            DragAction::Step(DragScrollStep {
                direction: ScrollDirection::Down,
                column: 3,
                outside_body: true,
            })
        );
        assert_eq!(drag.deadline(), Some(t_down + DRAG_SCROLL_INTERVAL));
        assert_eq!(
            drag.on_drag(7, 5, 0, 5, both, t_down + Duration::from_millis(10)),
            DragAction::HoldOutside {
                direction: ScrollDirection::Down,
                column: 7,
            }
        );
        assert_eq!(
            drag.on_drag(11, 5, 0, 5, both, t_down + DRAG_SCROLL_INTERVAL),
            DragAction::Step(DragScrollStep {
                direction: ScrollDirection::Down,
                column: 11,
                outside_body: true,
            })
        );

        // Clamping at EOF holds outside without arming a timer.
        let at_eof = ScrollBounds {
            can_up: true,
            can_down: false,
        };
        assert_eq!(
            drag.on_drag(2, 5, 0, 5, at_eof, t_down + Duration::from_secs(1)),
            DragAction::HoldOutside {
                direction: ScrollDirection::Down,
                column: 2,
            }
        );
        assert_eq!(drag.deadline(), None);

        // stop_scrolling disarms while keeping saw_below_top; reset returns to
        // Idle.
        assert_eq!(
            drag.on_drag(2, 0, 0, 5, both, t_down + Duration::from_secs(2)),
            DragAction::Body
        );
        assert!(drag.deadline().is_some());
        drag.stop_scrolling();
        assert_eq!(drag.deadline(), None);
        assert_eq!(
            drag,
            DragScroll::Active {
                saw_below_top: true
            }
        );
        drag.reset();
        assert_eq!(drag, DragScroll::Idle);
    }
}
