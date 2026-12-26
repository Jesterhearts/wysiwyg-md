use std::time::Instant;

use super::Editor;
use crate::layout;
use crate::selection::Clicks;
use crate::selection::ScrollBounds;
use crate::selection::ScrollDirection;

pub(super) struct DragScrollTarget {
    pub(super) next_top: usize,
    pub(super) row_index: usize,
    pub(super) offset: usize,
    pub(super) hint_column: u16,
    pub(super) can_scroll_more: bool,
}

pub(super) fn page_scroll_bounds(
    page: &layout::Page<'_>,
    top: usize,
    height: u16,
    doc_len: usize,
) -> ScrollBounds {
    if height == 0 {
        return ScrollBounds {
            can_up: false,
            can_down: false,
        };
    }
    let max_top = page
        .first_visible_above(page.rows.len() - 1, height)
        .max(top);
    let page_reaches_eof = page.start + page.source.len() == doc_len;
    ScrollBounds {
        can_up: top > 0 || page.start > 0,
        can_down: top < max_top || !page_reaches_eof,
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn drag_scroll_target(
    page: &layout::Page<'_>,
    top: usize,
    height: u16,
    doc_len: usize,
    direction: ScrollDirection,
    column: u16,
    outside_body: bool,
    step: bool,
) -> DragScrollTarget {
    let max_top = page
        .first_visible_above(page.rows.len() - 1, height)
        .max(top);
    let page_reaches_eof = page.start + page.source.len() == doc_len;
    match direction {
        ScrollDirection::Up => {
            let next_top = if step { top.saturating_sub(1) } else { top };
            let at_bof = next_top == 0 && page.start == 0;
            let row_index = next_top;
            let (offset, hint_column) = if outside_body && at_bof {
                (0, 0)
            } else if page.rows[row_index].preview_only {
                (page.rows[row_index].end(), column)
            } else {
                (page.rows[row_index].hit(column), column)
            };
            DragScrollTarget {
                next_top,
                row_index,
                offset,
                hint_column,
                can_scroll_more: !at_bof,
            }
        }
        ScrollDirection::Down => {
            let next_top = if step { (top + 1).min(max_top) } else { top };
            let at_eof = next_top == max_top && page_reaches_eof;
            let row_index = page
                .visible(next_top, height)
                .last()
                .map_or(next_top, |(i, _, _)| i);
            let (offset, hint_column) = if outside_body && at_eof {
                (page.rows[row_index].end(), u16::MAX)
            } else if page.rows[row_index].preview_only {
                (page.rows[row_index].end(), column)
            } else {
                (page.rows[row_index].hit(column), column)
            };
            DragScrollTarget {
                next_top,
                row_index,
                offset,
                hint_column,
                can_scroll_more: !at_eof,
            }
        }
    }
}

impl Editor {
    pub(crate) fn is_dragging(&self) -> bool {
        self.tabs[self.active].selection.drag_reveal.is_some()
    }

    pub(crate) fn drag_scroll_deadline(&self) -> Option<Instant> {
        self.is_dragging()
            .then(|| self.drag_scroll.deadline())
            .flatten()
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn apply_drag_scroll(
        &mut self,
        page: &layout::Page<'_>,
        top: usize,
        height: u16,
        direction: ScrollDirection,
        column: u16,
        outside_body: bool,
        step: bool,
    ) {
        if height == 0 {
            self.drag_scroll.stop_scrolling();
            return;
        }
        let tab = &mut self.tabs[self.active];
        let doc_len = tab.document.text.byte_len();
        let target = drag_scroll_target(
            page,
            top,
            height,
            doc_len,
            direction,
            column,
            outside_body,
            step,
        );
        tab.top = page.anchor(target.next_top);
        tab.selection.cursor = target.offset;
        tab.preferred_caret = (!page.rows[target.row_index].preview_only)
            .then(|| page.caret_hint(target.row_index, target.hint_column, target.offset));
        self.clicks = Clicks::default();
        self.follow = false;
        if !target.can_scroll_more {
            self.drag_scroll.stop_scrolling();
        }
    }

    pub(super) fn tick_drag_scroll(
        &mut self,
        page: &layout::Page<'_>,
        top: usize,
        height: u16,
        now: Instant,
    ) {
        if !self.is_dragging() || height == 0 {
            self.drag_scroll.reset();
            return;
        }
        let Some(step) = self.drag_scroll.on_tick(now) else {
            return;
        };
        self.apply_drag_scroll(
            page,
            top,
            height,
            step.direction,
            step.column,
            step.outside_body,
            true,
        );
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;
    use std::time::Instant;

    use crossterm::event::KeyCode;
    use crossterm::event::KeyModifiers;

    use crate::document::Document;
    use crate::tabs::Tab;

    #[test]
    fn drag_to_bottom_and_top_scrolls_viewport_and_extends_selection() {
        use std::cell::Cell;
        use std::cell::RefCell;
        use std::collections::VecDeque;

        use crossterm::event::Event;
        use crossterm::event::MouseButton;
        use crossterm::event::MouseEvent;
        use crossterm::event::MouseEventKind;

        let text: String = (0..60).map(|i| format!("line {i:02} body\n")).collect();
        let line_len = "line 00 body\n".len();
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("long.md".into(), Document::new(text.clone()))],
            false,
        );
        let size = ratatui::layout::Size::new(40, 6); // 5 body rows (0..=4) + status bar (row 5)
        let clock = Cell::new(Instant::now());
        let events = RefCell::new(VecDeque::from([
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 2,
                row: 1,
                modifiers: KeyModifiers::NONE,
            }),
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Drag(MouseButton::Left),
                column: 4,
                row: 5,
                modifiers: KeyModifiers::NONE,
            }),
        ]));

        let step = |editor: &mut crate::editor::Editor| {
            let mut drawn_top = 0usize;
            let quit = crate::editor::step_editor(
                editor,
                size,
                |_ed, _page, top, _w, _h, _bar| {
                    drawn_top = top;
                    Ok(())
                },
                |timeout| {
                    if !events.borrow().is_empty() {
                        return Ok(true);
                    }
                    if !timeout.is_zero() {
                        clock.set(clock.get() + timeout);
                    }
                    Ok(false)
                },
                || Ok(events.borrow_mut().pop_front().expect("queued event")),
                || clock.get(),
            )
            .unwrap();
            assert!(!quit);
            drawn_top
        };

        // Press at (2, 1) -> anchor at line 1 col 2.
        step(&mut editor);
        let anchor = line_len + 2;
        assert_eq!(editor.tabs[0].selection.anchor, anchor);
        assert_eq!(editor.tabs[0].top.offset, 0);

        // Drag onto status bar (row 5) -> immediately scrolls down 1 row and
        // arms auto-scroll timer.
        step(&mut editor);
        assert_eq!(editor.tabs[0].top.offset, line_len);
        assert_eq!(editor.tabs[0].selection.anchor, anchor);
        assert_eq!(editor.tabs[0].selection.cursor, 5 * line_len + 4);
        assert!(editor.drag_scroll_deadline().is_some());

        // Hold mouse still on the status bar: timer ticks scroll all the way to
        // EOF across sliding layout windows and then disarm.
        let mut ticks = 0usize;
        while editor.drag_scroll_deadline().is_some() {
            step(&mut editor);
            ticks += 1;
            assert!(ticks < 100, "drag scroll down did not reach EOF");
        }
        assert_eq!(editor.tabs[0].selection.anchor, anchor);
        assert_eq!(editor.tabs[0].selection.cursor, text.len());
        assert!(editor.tabs[0].top.offset > 50 * line_len);

        // Drag up to row 0 (top of screen without tab bar): first entry targets
        // row 0 without jumping immediately, then hold ticks scroll back to
        // BOF.
        let top_before_up = editor.tabs[0].top;
        events.borrow_mut().push_back(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: 3,
            row: 0,
            modifiers: KeyModifiers::NONE,
        }));
        step(&mut editor);
        assert_eq!(editor.tabs[0].top, top_before_up);
        assert_eq!(editor.tabs[0].selection.cursor, top_before_up.offset + 3);
        assert_eq!(
            editor.drag_scroll_deadline(),
            Some(clock.get() + crate::selection::DRAG_EDGE_DELAY)
        );

        // First hold tick fires after DRAG_EDGE_DELAY and scrolls up 1 line.
        step(&mut editor);
        assert_eq!(editor.tabs[0].top.offset, top_before_up.offset - line_len);
        assert_eq!(
            editor.tabs[0].selection.cursor,
            top_before_up.offset - line_len + 3
        );

        // Continue holding until reaching BOF; at BOF row 0 stays at column 3
        // and timer disarms.
        let mut up_ticks = 0usize;
        while editor.drag_scroll_deadline().is_some() {
            step(&mut editor);
            up_ticks += 1;
            assert!(up_ticks < 100, "drag scroll up did not reach BOF");
        }
        assert_eq!(editor.tabs[0].top.offset, 0);
        assert_eq!(editor.tabs[0].selection.anchor, anchor);
        assert_eq!(editor.tabs[0].selection.cursor, 3);

        // Release on row 0 ends the drag and preserves selection.
        events.borrow_mut().push_back(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: 3,
            row: 0,
            modifiers: KeyModifiers::NONE,
        }));
        step(&mut editor);
        assert!(!editor.is_dragging());
        assert!(editor.follow);
        assert_eq!(editor.tabs[0].selection.range(), 3..anchor);
    }

    #[test]
    fn drag_on_tab_bar_scrolls_up_and_release_preserves_selection_without_switching_tabs() {
        use std::cell::Cell;
        use std::cell::RefCell;
        use std::collections::VecDeque;

        use crossterm::event::Event;
        use crossterm::event::MouseButton;
        use crossterm::event::MouseEvent;
        use crossterm::event::MouseEventKind;

        let text: String = (0..25).map(|i| format!("row {i:02} content\n")).collect();
        let line_len = "row 00 content\n".len();
        let mut editor = crate::editor::Editor::new(
            vec![
                Tab::new("first.md".into(), Document::new(text)),
                Tab::new("second.md".into(), Document::new("other tab".into())),
            ],
            false,
        );
        let size = ratatui::layout::Size::new(40, 7); // row 0 tab bar, rows 1..=5 body, row 6 status
        let clock = Cell::new(Instant::now());

        // Start scrolled down to line 10.
        editor.tabs[0].top = crate::layout::Anchor::at_offset(10 * line_len);
        editor.follow = false;

        let events = RefCell::new(VecDeque::from([
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 5,
                row: 3, // body row 2 -> line 12
                modifiers: KeyModifiers::NONE,
            }),
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Drag(MouseButton::Left),
                column: 4,
                row: 0, // tab bar -> scroll up immediately
                modifiers: KeyModifiers::NONE,
            }),
        ]));

        let step = |editor: &mut crate::editor::Editor| {
            let quit = crate::editor::step_editor(
                editor,
                size,
                |_ed, _page, _top, _w, _h, _bar| Ok(()),
                |timeout| {
                    if !events.borrow().is_empty() {
                        return Ok(true);
                    }
                    if !timeout.is_zero() {
                        clock.set(clock.get() + timeout);
                    }
                    Ok(false)
                },
                || Ok(events.borrow_mut().pop_front().expect("queued event")),
                || clock.get(),
            )
            .unwrap();
            assert!(!quit);
        };

        step(&mut editor);
        let anchor = 12 * line_len + 5;
        assert_eq!(editor.tabs[0].selection.anchor, anchor);

        // Drag onto tab bar immediately scrolls up 1 line (10 -> 9).
        step(&mut editor);
        assert_eq!(editor.tabs[0].top.offset, 9 * line_len);
        assert_eq!(editor.tabs[0].selection.cursor, 9 * line_len + 4);
        assert_eq!(editor.active, 0);

        // Hold on the tab bar until BOF: dragging above the body selects all
        // the way to offset 0 and disarms the timer.
        let mut ticks = 0usize;
        while editor.drag_scroll_deadline().is_some() {
            step(&mut editor);
            ticks += 1;
            assert!(ticks < 30, "drag scroll on tab bar did not reach BOF");
        }
        assert_eq!(editor.tabs[0].top.offset, 0);
        assert_eq!(editor.tabs[0].selection.cursor, 0);

        // Releasing over the second tab's label on the tab bar ends the drag
        // without switching tabs and keeps the full 0..anchor selection.
        events.borrow_mut().push_back(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: 12,
            row: 0,
            modifiers: KeyModifiers::NONE,
        }));
        step(&mut editor);
        assert_eq!(editor.active, 0);
        assert!(!editor.is_dragging());
        assert!(editor.follow);
        assert_eq!(editor.tabs[0].selection.range(), 0..anchor);
    }

    #[test]
    fn horizontal_drag_on_top_row_without_tab_bar_does_not_scroll() {
        use crossterm::event::Event;
        use crossterm::event::MouseButton;
        use crossterm::event::MouseEvent;
        use crossterm::event::MouseEventKind;

        let text: String = (0..20)
            .map(|i| format!("line {i:02} alpha beta\n"))
            .collect();
        let line_len = "line 00 alpha beta\n".len();
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("note.md".into(), Document::new(text))],
            false,
        );
        let start_top = crate::layout::Anchor::at_offset(8 * line_len);
        editor.tabs[0].top = start_top;
        editor.follow = false;

        let t0 = Instant::now();
        editor.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 2,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
            40,
            6,
            t0,
        );
        editor.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Drag(MouseButton::Left),
                column: 10,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
            40,
            6,
            t0 + Duration::from_millis(500),
        );
        assert_eq!(editor.tabs[0].top, start_top);
        assert_eq!(editor.drag_scroll_deadline(), None);

        editor.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column: 10,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
            40,
            6,
            t0 + Duration::from_millis(600),
        );
        assert_eq!(editor.tabs[0].top, start_top);
        assert_eq!(
            editor.tabs[0].selection.range(),
            (8 * line_len + 2)..(8 * line_len + 10)
        );
    }

    #[test]
    fn drag_scroll_rate_limits_edge_motion_and_queued_release_preempts_tick() {
        use std::cell::Cell;
        use std::cell::RefCell;
        use std::collections::VecDeque;

        use crossterm::event::Event;
        use crossterm::event::MouseButton;
        use crossterm::event::MouseEvent;
        use crossterm::event::MouseEventKind;

        let text: String = (0..30).map(|i| format!("line {i:02} abcdefgh\n")).collect();
        let line_len = "line 00 abcdefgh\n".len();
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("note.md".into(), Document::new(text))],
            false,
        );
        let t0 = Instant::now();

        editor.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 1,
                row: 1,
                modifiers: KeyModifiers::NONE,
            }),
            40,
            6,
            t0,
        );
        // Enter status bar -> scrolls 1 row immediately (top: 0 -> line 1).
        editor.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Drag(MouseButton::Left),
                column: 2,
                row: 5,
                modifiers: KeyModifiers::NONE,
            }),
            40,
            6,
            t0,
        );
        assert_eq!(editor.tabs[0].top.offset, line_len);
        assert_eq!(editor.tabs[0].selection.cursor, 5 * line_len + 2);

        // Moving horizontally along the status bar before DRAG_SCROLL_INTERVAL
        // does not scroll faster, but updates the selected column on the bottom
        // row.
        editor.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Drag(MouseButton::Left),
                column: 9,
                row: 5,
                modifiers: KeyModifiers::NONE,
            }),
            40,
            6,
            t0 + Duration::from_millis(15),
        );
        assert_eq!(editor.tabs[0].top.offset, line_len);
        assert_eq!(editor.tabs[0].selection.cursor, 5 * line_len + 9);

        // Once DRAG_SCROLL_INTERVAL elapses, another Drag on the status bar
        // steps down 1 more row.
        let t_next = t0 + crate::selection::DRAG_SCROLL_INTERVAL;
        editor.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Drag(MouseButton::Left),
                column: 6,
                row: 5,
                modifiers: KeyModifiers::NONE,
            }),
            40,
            6,
            t_next,
        );
        assert_eq!(editor.tabs[0].top.offset, 2 * line_len);
        assert_eq!(editor.tabs[0].selection.cursor, 6 * line_len + 6);

        // Now advance past the next deadline with a MouseUp already queued: the
        // queued release must be processed instead of firing another scroll
        // tick.
        let clock = Cell::new(t_next + Duration::from_secs(1));
        let events = RefCell::new(VecDeque::from([Event::Mouse(MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: 6,
            row: 5,
            modifiers: KeyModifiers::NONE,
        })]));
        let quit = crate::editor::step_editor(
            &mut editor,
            ratatui::layout::Size::new(40, 6),
            |_ed, _page, _top, _w, _h, _bar| Ok(()),
            |_timeout| Ok(!events.borrow().is_empty()),
            || Ok(events.borrow_mut().pop_front().expect("release")),
            || clock.get(),
        )
        .unwrap();
        assert!(!quit);
        assert!(!editor.is_dragging());
        assert_eq!(editor.drag_scroll_deadline(), None);
        assert_eq!(editor.tabs[0].top.offset, 2 * line_len);
        assert_eq!(editor.tabs[0].selection.cursor, 6 * line_len + 6);
    }

    #[test]
    fn drag_scroll_crosses_scaled_heading_and_cancels_on_key() {
        use crossterm::event::Event;
        use crossterm::event::KeyEvent;
        use crossterm::event::MouseButton;
        use crossterm::event::MouseEvent;
        use crossterm::event::MouseEventKind;

        let text = "line 0\nline 1\nline 2\nline 3\n# Big\nline 5";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("scaled.md".into(), Document::new(text.into()))],
            true,
        );
        let mut now = Instant::now();
        // Height 5 -> 4 body rows (0..=3) + status bar (row 4).
        editor.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 1,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
            40,
            5,
            now,
        );
        // Drag onto status bar across enough intervals to scroll past the
        // scale-3 heading to EOF.
        for _ in 0..5 {
            editor.send(
                Event::Mouse(MouseEvent {
                    kind: MouseEventKind::Drag(MouseButton::Left),
                    column: 2,
                    row: 4,
                    modifiers: KeyModifiers::NONE,
                }),
                40,
                5,
                now,
            );
            now += crate::selection::DRAG_SCROLL_INTERVAL;
        }
        assert_eq!(editor.tabs[0].selection.range(), 1..text.len());
        assert_eq!(editor.drag_scroll_deadline(), None);

        // Drag up to row 0 to arm the scroll timer, then cancel with Esc.
        editor.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Drag(MouseButton::Left),
                column: 0,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
            40,
            5,
            now,
        );
        assert!(editor.drag_scroll_deadline().is_some());
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            40,
            5,
            now,
        );
        assert!(!editor.is_dragging());
        assert_eq!(editor.drag_scroll_deadline(), None);
    }
}
