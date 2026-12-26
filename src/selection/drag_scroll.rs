use std::time::Duration;
use std::time::Instant;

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
