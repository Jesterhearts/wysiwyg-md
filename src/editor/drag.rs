use std::ops::Range;
use std::time::Instant;

use super::Editor;
use super::find_ops::active_highlights;
use crate::layout;
use crate::selection::Clicks;
use crate::selection::DragMode;
use crate::selection::DragReveal;
use crate::selection::ScrollBounds;
use crate::selection::ScrollDirection;

pub(super) struct DragScrollTarget {
    pub(super) next_top: usize,
    pub(super) row_index: usize,
    pub(super) offset: usize,
    pub(super) end_offset: usize,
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
            let (offset, end_offset, hint_column) = if outside_body && at_bof {
                (0, 0, 0)
            } else if page.rows[row_index].preview_only {
                let end = page.rows[row_index].end();
                (end, end, column)
            } else {
                (
                    page.rows[row_index].hit(column),
                    page.rows[row_index].hit_end(column),
                    column,
                )
            };
            DragScrollTarget {
                next_top,
                row_index,
                offset,
                end_offset,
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
            let (offset, end_offset, hint_column) = if outside_body && at_eof {
                (doc_len, doc_len, u16::MAX)
            } else if page.rows[row_index].preview_only {
                let end = page.rows[row_index].end();
                (end, end, column)
            } else {
                (
                    page.rows[row_index].hit(column),
                    page.rows[row_index].hit_end(column),
                    column,
                )
            };
            DragScrollTarget {
                next_top,
                row_index,
                offset,
                end_offset,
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

    pub(super) fn drag_word_target(
        &mut self,
        page: &layout::Page<'_>,
        reveal: DragReveal,
        column: u16,
        hit: (usize, usize),
        on_row: bool,
    ) -> Option<Range<usize>> {
        if !matches!(reveal.mode, DragMode::Word { .. }) {
            return None;
        }
        let (row_idx, offset) = hit;
        let row = &page.rows[row_idx];
        // Stop at the displayed row boundary when the pointer is past the row's
        // content (including hard-wrapped rows and right margins) or over a
        // preview-only slice, so `row.end()` does not bleed into the next row.
        if row.preview_only || (column >= row.end_x() && offset == row.end()) {
            return Some(offset..offset);
        }
        if on_row
            && let Some(img) = page.image_at(column, hit)
            && (row.block_image.is_some() || !img.revealed)
        {
            return Some(img.range.clone());
        }
        let active = self.active;
        let active_match = active_highlights(&self.find, &self.tabs[active])
            .active
            .cloned();
        let tab = &self.tabs[active];
        let index = tab.document.preview(&mut self.syntax);
        index.rendered_word_range(
            tab.document.source(),
            offset,
            reveal.cursor,
            reveal.anchor,
            active_match.as_ref(),
            self.kitty,
            Some(page.start..page.start + page.source.len()),
        )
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
        let active = self.active;
        let doc_len = self.tabs[active].document.text.byte_len();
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
        let word_target = self.tabs[active].selection.drag_reveal.and_then(|reveal| {
            let on_row = !(outside_body && !target.can_scroll_more);
            self.drag_word_target(
                page,
                reveal,
                target.hint_column,
                (target.row_index, target.offset),
                on_row,
            )
        });
        let character_selection =
            self.tabs[active]
                .selection
                .drag_reveal
                .and_then(|reveal| match reveal.mode {
                    DragMode::Character {
                        anchor_start,
                        anchor_end,
                    } => Some(self.resolve_interior_selection(
                        (anchor_start, anchor_end),
                        (target.offset, target.end_offset),
                    )),
                    DragMode::Word { .. } => None,
                });
        let tab = &mut self.tabs[active];
        tab.top = page.anchor(target.next_top);
        let source = tab.document.source();
        tab.selection
            .extend_drag(target.offset, word_target, character_selection, source);
        tab.preferred_caret = (!page.rows[target.row_index].preview_only)
            .then(|| page.caret_hint(target.row_index, target.hint_column, tab.selection.cursor));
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

    use crate::document::Document;
    use crate::tabs::Tab;
    use crate::terminal::event::KeyCode;
    use crate::terminal::event::KeyModifiers;

    #[test]
    fn drag_to_bottom_and_top_scrolls_viewport_and_extends_selection() {
        use std::cell::Cell;
        use std::cell::RefCell;
        use std::collections::VecDeque;

        use crate::terminal::event::Event;
        use crate::terminal::event::MouseButton;
        use crate::terminal::event::MouseEvent;
        use crate::terminal::event::MouseEventKind;

        let text: String = (0..60).map(|i| format!("line {i:02} body\n")).collect();
        let line_len = "line 00 body\n".len();
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("long.md".into(), Document::new(text.clone()))],
            false,
        );
        let size = crate::style::Size::new(40, 6); // 5 body rows (0..=4) + status bar (row 5)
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

        use crate::terminal::event::Event;
        use crate::terminal::event::MouseButton;
        use crate::terminal::event::MouseEvent;
        use crate::terminal::event::MouseEventKind;

        let text: String = (0..25).map(|i| format!("row {i:02} content\n")).collect();
        let line_len = "row 00 content\n".len();
        let mut editor = crate::editor::Editor::new(
            vec![
                Tab::new("first.md".into(), Document::new(text)),
                Tab::new("second.md".into(), Document::new("other tab".into())),
            ],
            false,
        );
        let size = crate::style::Size::new(40, 7); // row 0 tab bar, rows 1..=5 body, row 6 status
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
        use crate::terminal::event::Event;
        use crate::terminal::event::MouseButton;
        use crate::terminal::event::MouseEvent;
        use crate::terminal::event::MouseEventKind;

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

        use crate::terminal::event::Event;
        use crate::terminal::event::MouseButton;
        use crate::terminal::event::MouseEvent;
        use crate::terminal::event::MouseEventKind;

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
            crate::style::Size::new(40, 6),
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
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;
        use crate::terminal::event::MouseButton;
        use crate::terminal::event::MouseEvent;
        use crate::terminal::event::MouseEventKind;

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

    #[test]
    fn double_click_drag_scroll_extends_word_by_word_in_both_directions() {
        use std::cell::Cell;
        use std::cell::RefCell;
        use std::collections::VecDeque;

        use crate::terminal::event::Event;
        use crate::terminal::event::MouseButton;
        use crate::terminal::event::MouseEvent;
        use crate::terminal::event::MouseEventKind;

        let text: String = (0..20)
            .map(|i| format!("alpha{i:02} beta{i:02} gamma{i:02}\n"))
            .collect();
        let line_len = "alpha00 beta00 gamma00\n".len();
        let mut editor = crate::editor::Editor::new(
            vec![
                Tab::new("first.md".into(), Document::new(text.clone())),
                Tab::new("second.md".into(), Document::new("other".into())),
            ],
            false,
        );
        // Row 0 = tab bar, rows 1..=4 = body (4 rows), row 5 = status bar.
        let size = crate::style::Size::new(40, 6);
        let clock = Cell::new(Instant::now());
        editor.tabs[0].top = crate::layout::Anchor::at_offset(5 * line_len);
        editor.follow = false;

        let events = RefCell::new(VecDeque::new());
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

        // Double-click "beta06" on body row 1 (screen row 2, column 10).
        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
            MouseEventKind::Down(MouseButton::Left),
        ] {
            events.borrow_mut().push_back(Event::Mouse(MouseEvent {
                kind,
                column: 10,
                row: 2,
                modifiers: KeyModifiers::NONE,
            }));
            step(&mut editor);
        }
        let anchor_start = 6 * line_len + "alpha06 ".len();
        let anchor_end = anchor_start + "beta06".len();
        assert_eq!(
            (
                editor.tabs[0].selection.anchor,
                editor.tabs[0].selection.cursor
            ),
            (anchor_start, anchor_end)
        );
        assert!(editor.is_dragging());

        // Drag onto status bar at column 10 (inside "beta09"): scrolls down
        // 1 line (top 5 -> 6) and selects through the full word "beta09".
        events.borrow_mut().push_back(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: 10,
            row: 5,
            modifiers: KeyModifiers::NONE,
        }));
        step(&mut editor);
        assert_eq!(editor.tabs[0].top.offset, 6 * line_len);
        let beta09_end = 9 * line_len + "alpha09 beta09".len();
        assert_eq!(
            (
                editor.tabs[0].selection.anchor,
                editor.tabs[0].selection.cursor
            ),
            (anchor_start, beta09_end)
        );

        // One timer tick scrolls down another line (top 6 -> 7) and selects
        // through the full word "beta10".
        step(&mut editor);
        assert_eq!(editor.tabs[0].top.offset, 7 * line_len);
        let beta10_end = 10 * line_len + "alpha10 beta10".len();
        assert_eq!(
            (
                editor.tabs[0].selection.anchor,
                editor.tabs[0].selection.cursor
            ),
            (anchor_start, beta10_end)
        );

        // Drag up onto the tab bar at column 2 (inside "alpha06" on newly
        // exposed top row 6): scrolls up 1 line (top 7 -> 6), flips anchor to
        // `anchor_end` so "beta06" stays selected, and extends backward to the
        // start of "alpha06".
        events.borrow_mut().push_back(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: 2,
            row: 0,
            modifiers: KeyModifiers::NONE,
        }));
        step(&mut editor);
        assert_eq!(editor.tabs[0].top.offset, 6 * line_len);
        assert_eq!(
            (
                editor.tabs[0].selection.anchor,
                editor.tabs[0].selection.cursor
            ),
            (anchor_end, 6 * line_len)
        );

        // Hold on tab bar until BOF: selects all the way to byte 0 while
        // keeping the entire anchor word "beta06" selected.
        let mut ticks = 0usize;
        while editor.drag_scroll_deadline().is_some() {
            step(&mut editor);
            ticks += 1;
            assert!(ticks < 20, "word drag scroll up did not reach BOF");
        }
        assert_eq!(editor.tabs[0].top.offset, 0);
        assert_eq!(
            (
                editor.tabs[0].selection.anchor,
                editor.tabs[0].selection.cursor
            ),
            (anchor_end, 0)
        );

        // Releasing on the second tab label ends the drag without switching
        // tabs and preserves the selection.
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
        assert_eq!(editor.tabs[0].selection.range(), 0..anchor_end);
        assert_eq!(
            &text[editor.tabs[0].selection.range()],
            &text[0..anchor_end]
        );
    }

    #[test]
    fn double_click_drag_stops_at_wrapped_row_end_for_wide_glyph_margin_and_auto_scroll() {
        use crate::terminal::event::Event;
        use crate::terminal::event::MouseButton;
        use crate::terminal::event::MouseEvent;
        use crate::terminal::event::MouseEventKind;

        let now = Instant::now();
        let t1 = now + Duration::from_millis(50);

        // 1. Wide glyph hard-wrap: width 8 wraps "hi aaaaaaa界tail" into row 0
        //    = "hi" (space consumed), row 1 = "aaaaaaa" (7 cols, col 7 empty
        //    because "界" needs 2 cols), row 2 = "界tail". Dragging into col 7
        //    on row 1 must stop at row 1's displayed boundary instead of
        //    selecting "界" / "界tail" on row 2.
        let wide_src = "hi aaaaaaa界tail";
        let mut wide_ed = crate::editor::Editor::new(
            vec![Tab::new("wide.md".into(), Document::new(wide_src.into()))],
            false,
        );
        for (kind, col, row, t) in [
            (MouseEventKind::Down(MouseButton::Left), 0, 0, now),
            (MouseEventKind::Up(MouseButton::Left), 0, 0, now),
            (MouseEventKind::Down(MouseButton::Left), 0, 0, t1),
            (MouseEventKind::Drag(MouseButton::Left), 7, 0, t1),
        ] {
            wide_ed.send(
                Event::Mouse(MouseEvent {
                    kind,
                    column: col,
                    row,
                    modifiers: KeyModifiers::NONE,
                }),
                8,
                5,
                t,
            );
        }
        assert_eq!(&wide_src[wide_ed.tabs[0].selection.range()], "hi");
        wide_ed.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Drag(MouseButton::Left),
                column: 7,
                row: 1,
                modifiers: KeyModifiers::NONE,
            }),
            8,
            5,
            t1,
        );
        assert_eq!(&wide_src[wide_ed.tabs[0].selection.range()], "hi aaaaaaa");

        // 2. Centered prose right margin + auto-scroll: dragging into the right
        //    margin of a hard-wrapped row (both in body and via status-bar
        //    auto-scroll) stops at that row's displayed boundary. With
        //    wrap_width 10, "one\t" (7 cols) wraps before "three" (5 cols) and
        //    "four\t" (8 cols) wraps before "six" (3 cols), so each row's
        //    `row.end` equals the start offset of the next row's word.
        let wrap_src = "one\tthree\nfour\tsix\nseven\tnine\n";
        let mut centered_ed = crate::editor::Editor::new(
            vec![Tab::new(
                "centered.md".into(),
                Document::new(wrap_src.into()),
            )],
            false,
        );
        centered_ed.prose = crate::config::ProseConfig {
            centered: true,
            line_wrap: std::num::NonZeroU16::new(10).unwrap(),
        };
        // Width 30 with line_wrap 10 centers rows starting at col 10 (cols
        // 10..20); col 25 is in the right margin. Height 3 -> 2 body rows +
        // status bar at row 2.
        for (kind, col, row, t) in [
            (MouseEventKind::Down(MouseButton::Left), 11, 0, now),
            (MouseEventKind::Up(MouseButton::Left), 11, 0, now),
            (MouseEventKind::Down(MouseButton::Left), 11, 0, t1),
        ] {
            centered_ed.send(
                Event::Mouse(MouseEvent {
                    kind,
                    column: col,
                    row,
                    modifiers: KeyModifiers::NONE,
                }),
                30,
                3,
                t,
            );
        }
        assert_eq!(&wrap_src[centered_ed.tabs[0].selection.range()], "one");

        // Drag into the right margin of row 0 ("one\t"): must stop at "one\t"
        // and not select "three" on row 1.
        centered_ed.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Drag(MouseButton::Left),
                column: 25,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
            30,
            3,
            t1,
        );
        assert_eq!(&wrap_src[centered_ed.tabs[0].selection.range()], "one\t");

        // Drag onto the status bar (row 2) at column 25 (right margin): scrolls
        // down 1 display row so the bottom visible row is "four\t" (before
        // wrapped "six"), and must stop at "four\t" instead of selecting "six".
        centered_ed.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Drag(MouseButton::Left),
                column: 25,
                row: 2,
                modifiers: KeyModifiers::NONE,
            }),
            30,
            3,
            t1,
        );
        assert_eq!(
            &wrap_src[centered_ed.tabs[0].selection.range()],
            "one\tthree\nfour\t"
        );
    }
}
