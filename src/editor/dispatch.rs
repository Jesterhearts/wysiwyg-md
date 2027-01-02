use std::ops::Range;
use std::path::Path;
use std::time::Instant;

use unicode_segmentation::UnicodeSegmentation;

use super::ConfirmAction;
use super::Conflict;
use super::Editor;
use super::drag::page_scroll_bounds;
use super::find_ops::active_highlights;
use super::find_ops::set_details_open;
use super::nav_ops::location_at;
use super::update_stable_preview;
use crate::cache;
use crate::context_menu;
use crate::document::History;
use crate::editing;
use crate::find;
use crate::help;
use crate::images;
use crate::layout;
use crate::navigation::Direction;
use crate::navigation::adjust_offset;
use crate::palette;
use crate::render;
use crate::save_as;
use crate::scrollbar;
use crate::selection;
use crate::selection::ClickTargets;
use crate::selection::Clicks;
use crate::selection::DragAction;
use crate::selection::DragMode;
use crate::selection::DragScroll;
use crate::selection::Selection;
use crate::selection::TripleClickTarget;
use crate::sidebar;
use crate::terminal::event::Event;
use crate::terminal::event::KeyCode;
use crate::terminal::event::KeyEvent;
use crate::terminal::event::KeyModifiers;
use crate::terminal::event::MouseButton;
use crate::terminal::event::MouseEvent;
use crate::terminal::event::MouseEventKind;

pub fn is_selection_event(kind: MouseEventKind) -> bool {
    matches!(
        kind,
        MouseEventKind::Down(MouseButton::Left)
            | MouseEventKind::Drag(MouseButton::Left)
            | MouseEventKind::Up(MouseButton::Left)
    )
}

/// Combines two visual cell boundary pairs `(hit, hit_end)` into a raw
/// directional `(anchor, cursor)` pair using the left cell's start offset and
/// the right cell's interior end offset.
fn interior_selection_endpoints(
    anchor: (usize, usize),
    target: (usize, usize),
) -> (usize, usize) {
    let (a_start, a_end) = anchor;
    let (t_start, t_end) = target;
    if t_start > a_start {
        if a_start <= t_end {
            (a_start, t_end)
        } else {
            (a_start, a_start)
        }
    } else if t_start < a_start {
        if t_start <= a_end {
            (a_end, t_start)
        } else {
            (a_start, a_start)
        }
    } else {
        (a_start, a_start)
    }
}

pub enum Action {
    Ignore,
    Move(usize),
    Replace(Range<usize>, String),
}

#[cfg(test)]
pub fn key_action<'a>(
    code: KeyCode,
    page: &layout::Page,
    source: impl FnOnce() -> &'a str,
    selection: Selection,
    newline: &str,
    modifiers: KeyModifiers,
) -> Action {
    resolve_key_action(code, page, source, selection, newline, modifiers).0
}

fn resolve_key_action<'a>(
    code: KeyCode,
    page: &layout::Page,
    source: impl FnOnce() -> &'a str,
    selection: Selection,
    newline: &str,
    modifiers: KeyModifiers,
) -> (Action, Option<layout::VerticalStep>) {
    if modifiers.contains(KeyModifiers::ALT) {
        return (Action::Ignore, None);
    }
    let ctrl = modifiers.contains(KeyModifiers::CONTROL);
    let extend = modifiers.contains(KeyModifiers::SHIFT);
    let cursor = selection.cursor;
    let range = selection.range();
    let (index, x) = page.caret;
    let row = &page.rows[index];
    let text = page.source;
    debug_assert!(page.contains_cursor);
    let local = cursor - page.start;
    debug_assert!(local > 0 || page.start == 0);
    let previous = || {
        text[..local]
            .grapheme_indices(true)
            .next_back()
            .map_or(page.start, |(i, _)| page.start + i)
    };
    let next = || cursor + text[local..].graphemes(true).next().map_or(0, str::len);
    match code {
        KeyCode::Left | KeyCode::Right if ctrl => (
            Action::Move(selection::word_jump(
                source(),
                cursor,
                code == KeyCode::Right,
            )),
            None,
        ),
        KeyCode::Esc => (Action::Move(cursor), None),
        KeyCode::Left if !extend && !range.is_empty() => (Action::Move(range.start), None),
        KeyCode::Right if !extend && !range.is_empty() => (Action::Move(range.end), None),
        KeyCode::Left => (Action::Move(previous()), None),
        KeyCode::Right => (Action::Move(next()), None),
        KeyCode::Up | KeyCode::Down => {
            let step = page.step_vertical(index, x, code == KeyCode::Down, !extend);
            let action = match step {
                Some(
                    layout::VerticalStep::Row { offset, .. }
                    | layout::VerticalStep::HiddenLine { offset },
                ) => Action::Move(offset),
                None => Action::Ignore,
            };
            (action, step)
        }
        KeyCode::Home => (Action::Move(row.home()), None),
        KeyCode::End => (Action::Move(row.hit(u16::MAX)), None),
        KeyCode::Backspace | KeyCode::Delete if !range.is_empty() => {
            (Action::Replace(range, String::new()), None)
        }
        KeyCode::Backspace | KeyCode::Delete if ctrl => {
            let delete = selection::word_delete_range(text, local, code == KeyCode::Delete);
            let action = if delete.is_empty() {
                Action::Ignore
            } else {
                Action::Replace(
                    page.start + delete.start..page.start + delete.end,
                    String::new(),
                )
            };
            (action, None)
        }
        KeyCode::Backspace if cursor > 0 => {
            (Action::Replace(previous()..cursor, String::new()), None)
        }
        KeyCode::Delete if local < text.len() => {
            (Action::Replace(cursor..next(), String::new()), None)
        }
        KeyCode::Char(c) if !c.is_control() => (Action::Replace(range, c.to_string()), None),
        KeyCode::Enter => (Action::Replace(range, newline.into()), None),
        KeyCode::Tab => (Action::Replace(range, "\t".into()), None),
        _ => (Action::Ignore, None),
    }
}

enum PaletteDispatch {
    Handled { quit: bool },
    PassThrough,
}

struct DispatchContext<'a> {
    bar: &'a render::TabBar,
    view: layout::View,
    sidebar_layout: sidebar::SidebarLayout,
    scrollbar_layout: scrollbar::ScrollbarLayout,
    page: &'a layout::Page<'a>,
    top: usize,
    screen_height: u16,
    wrap_anchor: layout::Anchor,
    was_scrolled: bool,
    dirty: bool,
}

impl Editor {
    pub(super) fn apply_resize(
        &mut self,
        w: u16,
        h: u16,
    ) {
        let palette_was_open = self.palette.is_open();
        self.first_visible = None;
        self.context_menu.close();
        if self.palette.is_open() && !palette::CommandPalette::can_display(w, h) {
            self.palette.close();
            self.set_message(" Palette needs 24x5");
        }
        self.tabs[self.active].document.break_edit_group();
        self.clicks = Clicks::default();
        self.finish_active_drag();
        if !self.recovery.is_open()
            && !self.help.is_open()
            && self.merge.is_none()
            && !palette_was_open
        {
            self.snap_to_cursor();
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn dispatch(
        &mut self,
        input: Event,
        bar: &render::TabBar,
        view: layout::View,
        sidebar_layout: sidebar::SidebarLayout,
        scrollbar_layout: scrollbar::ScrollbarLayout,
        screen_height: u16,
        page: layout::Page<'_>,
        top: usize,
        now: Instant,
    ) -> bool {
        self.status.expire(now);
        self.dispatch_inner(
            input,
            bar,
            view,
            sidebar_layout,
            scrollbar_layout,
            screen_height,
            page,
            top,
            now,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn dispatch_inner(
        &mut self,
        input: Event,
        bar: &render::TabBar,
        view: layout::View,
        sidebar_layout: sidebar::SidebarLayout,
        scrollbar_layout: scrollbar::ScrollbarLayout,
        screen_height: u16,
        page: layout::Page<'_>,
        top: usize,
        now: Instant,
    ) -> bool {
        let height = view.height;
        let active = self.active;
        let dirty = self.tabs[active].document.dirty();
        if !self.recovery.is_open()
            && (!self.context_menu.is_open() || self.help.is_open() || self.palette.is_open())
            && matches!(input, Event::Mouse(m) if m.kind == MouseEventKind::Moved)
        {
            return false;
        }
        if !self.recovery.is_open()
            && !self.help.is_open()
            && self.merge.is_none()
            && !self.palette.is_open()
            && !self.context_menu.is_open()
            && let Event::Mouse(m) = input
            && m.row < bar.height()
        {
            if m.kind == MouseEventKind::Down(MouseButton::Left)
                && let Some(first) = bar.scroll_target(m.column)
            {
                self.first_visible = Some(first);
                self.clicks = Clicks::default();
                self.tabs[active].selection.drag_reveal = None;
                self.drag_scroll.reset();
                return false;
            }
            if m.kind == MouseEventKind::Up(MouseButton::Left)
                && self.tabs[active].selection.drag_reveal.is_none()
            {
                return false;
            }
        }
        if let Event::Resize {
            width: w,
            height: h,
            ..
        } = input
        {
            self.apply_resize(w, h);
            return false;
        }
        let palette_was_open = self.palette.is_open();
        // Record a wrap-width-independent anchor for the top visible row
        // before `page` may be replaced by a cursor-centered window below.
        let wrap_anchor = page.wrap_anchor(top);
        // Scrolling leaves the editing cursor in place, possibly far outside
        // the displayed window. Keyboard movement needs its neighboring rows.
        // Plain F1/F6/F7/F8 and Ctrl-P toggle UI modes without consulting the
        // caret window.
        let caret_window;
        let caret_page;
        let page = if !self.follow
            && !self.has_modal_overlay()
            && matches!(
                input,
                Event::Key(k)
                    if !(matches!(
                        k.code,
                        KeyCode::F(1) | KeyCode::F(6) | KeyCode::F(7) | KeyCode::F(8)
                    )
                        && !k.modifiers.contains(KeyModifiers::CONTROL)
                        && !k.modifiers.contains(KeyModifiers::ALT))
                        && !(matches!(k.code, KeyCode::Char('p' | 'P'))
                            && k.modifiers.contains(KeyModifiers::CONTROL)
                            && !k.modifiers.contains(KeyModifiers::ALT))
            ) {
            let cursor = self.tabs[active].selection.cursor;
            caret_window = self.build_caret_window(view, cursor);
            let margins = layout::PageMargins {
                left: sidebar_layout.total_width,
                right: scrollbar_layout.width(),
            };
            caret_page = self.build_page_for_window(view, margins, &caret_window, cursor);
            &caret_page
        } else {
            &page
        };
        let typed_at = match input {
            Event::Key(k)
                if !self.has_modal_overlay()
                    && matches!(
                        k.code,
                        KeyCode::Char(_) | KeyCode::Backspace | KeyCode::Delete
                    )
                    && !k.modifiers.contains(KeyModifiers::CONTROL)
                    && !k.modifiers.contains(KeyModifiers::ALT) =>
            {
                Some(now)
            }
            _ => {
                self.tabs[active].document.break_edit_group();
                None
            }
        };
        if !matches!(input, Event::Mouse(m) if is_selection_event(m.kind)) {
            self.clicks = Clicks::default();
            if !matches!(input, Event::Mouse(_)) {
                self.finish_active_drag();
            }
        }
        if matches!(input, Event::FocusLost | Event::FocusGained) {
            if !self.recovery.is_open()
                && !self.help.is_open()
                && self.merge.is_none()
                && !palette_was_open
            {
                self.snap_to_cursor();
            }
            return false;
        }
        let was_scrolled = self.scrolled;
        if self.absorb_left_release
            && let Event::Mouse(m) = input
            && matches!(
                m.kind,
                MouseEventKind::Drag(MouseButton::Left) | MouseEventKind::Up(MouseButton::Left)
            )
        {
            if m.kind == MouseEventKind::Up(MouseButton::Left) {
                self.absorb_left_release = false;
            }
            if !self.save_as.is_open() {
                self.restore_scroll(was_scrolled);
            }
            return false;
        }
        let (quitting, pending) = self.status.take_for_input();
        self.absorb_left_release = false;
        let ctx = DispatchContext {
            bar,
            view,
            sidebar_layout,
            scrollbar_layout,
            page,
            top,
            screen_height,
            wrap_anchor,
            was_scrolled,
            dirty,
        };
        if self.recovery.is_open() {
            return self.dispatch_recovery_dialog(&input, &ctx, quitting);
        }
        if self.help.is_open() && self.dispatch_help_pane(&input, view.width, screen_height) {
            return false;
        }
        if self.merge.is_some() {
            self.dispatch_merge_editor(&input, &ctx);
            return false;
        }
        if self.palette.is_open() {
            match self.dispatch_palette(&input, &ctx) {
                PaletteDispatch::Handled { quit } => return quit,
                PaletteDispatch::PassThrough => {}
            }
        }
        if self.context_menu.is_open() && self.dispatch_context_menu(&input, &ctx) {
            return false;
        }
        if matches!(
            input,
            Event::Key(k)
                if k.code == KeyCode::F(1)
                    && !k.modifiers.contains(KeyModifiers::CONTROL)
                    && !k.modifiers.contains(KeyModifiers::ALT)
        ) {
            self.help.open();
            return false;
        }
        if self.save_as.is_open() && self.dispatch_save_prompt(&input, bar, height) {
            return false;
        }
        if self.find.is_open() && self.dispatch_find_prompt(&input, bar, height) {
            return false;
        }
        // Help, Save As, and Find close on Ctrl-P and pass through to here.
        // Intentionally run open_palette after they close so a < 24x5 warning
        // renders in the regular status bar without an extra banner overlay.
        if matches!(
            input,
            Event::Key(k)
                if matches!(k.code, KeyCode::Char('p' | 'P'))
                    && k.modifiers.contains(KeyModifiers::CONTROL)
                    && !k.modifiers.contains(KeyModifiers::ALT)
        ) {
            self.open_palette(view.width, screen_height);
            self.restore_scroll(was_scrolled);
            return false;
        }
        if matches!(
            input,
            Event::Key(k)
                if k.code == KeyCode::F(6)
                    && !k.modifiers.contains(KeyModifiers::CONTROL)
                    && !k.modifiers.contains(KeyModifiers::ALT)
        ) {
            self.toggle_sidebar(wrap_anchor, was_scrolled);
            self.restore_scroll(was_scrolled);
            return false;
        }
        if matches!(
            input,
            Event::Key(k)
                if k.code == KeyCode::F(7)
                    && !k.modifiers.contains(KeyModifiers::CONTROL)
                    && !k.modifiers.contains(KeyModifiers::ALT)
        ) {
            self.toggle_spellcheck();
            self.restore_scroll(was_scrolled);
            return false;
        }
        if matches!(
            input,
            Event::Key(k)
                if k.code == KeyCode::F(8)
                    && !k.modifiers.contains(KeyModifiers::CONTROL)
                    && !k.modifiers.contains(KeyModifiers::ALT)
        ) {
            self.toggle_prose_mode(wrap_anchor, was_scrolled);
            self.restore_scroll(was_scrolled);
            return false;
        }
        self.snap_to_cursor();
        match input {
            Event::Mouse(m) => {
                self.dispatch_mouse(m, &ctx, now);
            }
            Event::Paste(value) => {
                self.paste_into_active(&value);
            }
            Event::Key(k)
                if k.modifiers.contains(KeyModifiers::CONTROL)
                    && matches!(k.code, KeyCode::Home | KeyCode::End) =>
            {
                let origin = self.current_location();
                let tab = &mut self.tabs[active];
                let offset = if k.code == KeyCode::Home {
                    0
                } else {
                    tab.document.text.byte_len()
                };
                tab.selection
                    .move_to(offset, k.modifiers.contains(KeyModifiers::SHIFT));
                tab.last_match = None;
                tab.preferred_caret = None;
                tab.revealed_inline_image = None;
                self.record_jump_from(origin);
            }
            Event::Key(k)
                if !k.modifiers.contains(KeyModifiers::CONTROL) && k.code == KeyCode::F(3) =>
            {
                self.dispatch_closed_find_step(k);
            }
            Event::Key(k)
                if !k.modifiers.contains(KeyModifiers::CONTROL)
                    && matches!(k.code, KeyCode::PageUp | KeyCode::PageDown) =>
            {
                let origin = self.current_location();
                let (row, x) = page.page_jump(k.code == KeyCode::PageDown, height);
                let offset = page.rows[row].hit(x);
                if k.modifiers.contains(KeyModifiers::SHIFT) {
                    let anchor = self.tabs[active].selection.anchor;
                    let end_offset = page.rows[row].hit_end(x);
                    let (anchor, cursor) =
                        self.resolve_interior_selection((anchor, anchor), (offset, end_offset));
                    let tab = &mut self.tabs[active];
                    tab.selection.anchor = anchor;
                    tab.selection.cursor = cursor;
                } else {
                    self.tabs[active].selection.move_to(offset, false);
                }
                let tab = &mut self.tabs[active];
                tab.last_match = None;
                tab.preferred_caret = Some(page.caret_hint(row, x, tab.selection.cursor));
                self.record_jump_from(origin);
            }
            Event::Key(k)
                if k.modifiers.contains(KeyModifiers::CONTROL)
                    && (k.modifiers.contains(KeyModifiers::ALT)
                        || !matches!(
                            k.code,
                            KeyCode::Left | KeyCode::Right | KeyCode::Backspace | KeyCode::Delete
                        )) =>
            {
                return self.dispatch_ctrl_key(k, quitting, pending, &ctx);
            }
            Event::Key(k)
                if k.modifiers.contains(KeyModifiers::ALT)
                    && !k.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                self.dispatch_alt_key(k, &ctx);
            }
            Event::Key(k)
                if !k.modifiers.contains(KeyModifiers::CONTROL)
                    && !k.modifiers.contains(KeyModifiers::ALT)
                    && k.code == KeyCode::F(12) =>
            {
                let current = self.tabs[active].path.clone();
                self.save_as.open_save_as(current.as_deref());
                self.follow = false;
            }
            Event::Key(k) => {
                self.dispatch_editing_key(k, page, typed_at);
            }
            _ => {}
        }
        false
    }

    pub(super) fn resolve_interior_selection(
        &mut self,
        anchor: (usize, usize),
        target: (usize, usize),
    ) -> (usize, usize) {
        let (raw_anchor, raw_cursor) = interior_selection_endpoints(anchor, target);
        self.resolve_hidden_selection(raw_anchor, raw_cursor)
    }

    pub(super) fn resolve_hidden_selection(
        &mut self,
        raw_anchor: usize,
        raw_cursor: usize,
    ) -> (usize, usize) {
        if raw_anchor == raw_cursor {
            return (raw_anchor, raw_cursor);
        }
        let active = self.active;
        let active_match = active_highlights(&self.find, &self.tabs[active])
            .active
            .cloned();
        let tab = &self.tabs[active];
        let selection = tab.selection;
        let reveal_cursor = selection.drag_reveal.map_or(selection.cursor, |r| r.cursor);
        let reveal_anchor = selection.drag_reveal.map_or(selection.anchor, |r| r.anchor);
        crate::markdown::resolve_hidden_selection(
            tab.document.tree(),
            tab.document.source(),
            raw_anchor,
            raw_cursor,
            reveal_cursor,
            reveal_anchor,
            active_match.as_ref(),
            self.kitty,
        )
    }

    pub(super) fn restore_scroll(
        &mut self,
        was_scrolled: bool,
    ) {
        self.follow = !was_scrolled;
        self.scrolled = was_scrolled;
    }

    pub(super) fn snap_to_cursor(&mut self) {
        self.follow = true;
        self.scrolled = false;
    }

    fn build_caret_window(
        &mut self,
        view: layout::View,
        cursor: usize,
    ) -> layout::Window {
        let tab = &self.tabs[self.active];
        view.window_with_state(
            &tab.document.text,
            tab.document.tree(),
            cursor,
            tab.stable_image_preview.as_ref(),
            &tab.details_open,
        )
    }

    fn build_page_for_window<'a>(
        &mut self,
        view: layout::View,
        margins: layout::PageMargins,
        window: &'a layout::Window,
        cursor: usize,
    ) -> layout::Page<'a> {
        let tab = &self.tabs[self.active];
        let mut img_ctx = layout::ImageContext {
            store: &mut self.images,
            base_dir: tab.path.as_deref().and_then(Path::parent),
            cell: self.cell,
            revealed_inline: tab.revealed_inline_image,
            stable_preview: tab.stable_image_preview.as_ref(),
            kitty_graphics: self.kitty_graphics,
            theme: self.theme,
        };
        let details_ctx = layout::DetailsContext {
            open: &tab.details_open,
            revealed: tab.revealed_details,
        };
        let mut next = view.page_with_margins(
            window,
            tab.document.tree(),
            Some(&self.syntax),
            tab.selection,
            active_highlights(&self.find, tab),
            Some(&mut img_ctx),
            Some(&details_ctx),
            Some(&mut self.spell),
            &self.color_theme,
            margins,
        );
        next.prefer_hint(tab.preferred_caret, cursor);
        next
    }

    fn dispatch_recovery_dialog(
        &mut self,
        input: &Event,
        ctx: &DispatchContext<'_>,
        quitting: Option<ConfirmAction>,
    ) -> bool {
        let Some(view) = self.recovery.view(ctx.view.width, ctx.screen_height) else {
            if let Event::Key(k) = input
                && k.kind == crate::terminal::event::KeyEventKind::Press
                && matches!(k.code, KeyCode::Char('q' | 'Q'))
                && k.modifiers.contains(KeyModifiers::CONTROL)
                && !k.modifiers.contains(KeyModifiers::ALT)
            {
                let quit = self.quit_editor(quitting);
                if !quit {
                    self.restore_scroll(ctx.was_scrolled);
                }
                return quit;
            }
            self.set_message(Self::tiny_recovery_status());
            self.restore_scroll(ctx.was_scrolled);
            return false;
        };
        match input {
            Event::Key(k) => {
                if let cache::RecoveryKeyOutcome::Choose(choice) = self.recovery.handle_key(*k) {
                    self.apply_recovery_choice(choice);
                }
            }
            Event::Mouse(m) => match m.kind {
                MouseEventKind::Down(MouseButton::Left) => {
                    self.absorb_left_release = true;
                    if let Some(index) = view.option_at(m.column, m.row) {
                        let choice = self.recovery.activate_index(index);
                        self.apply_recovery_choice(choice);
                    }
                }
                MouseEventKind::Moved | MouseEventKind::Drag(MouseButton::Left) => {
                    if let Some(index) = view.option_at(m.column, m.row) {
                        self.recovery.select_index(index);
                    }
                }
                _ => {}
            },
            _ => {}
        }
        if self.recovery.is_open() {
            self.restore_scroll(ctx.was_scrolled);
        }
        false
    }

    fn dispatch_palette(
        &mut self,
        input: &Event,
        ctx: &DispatchContext<'_>,
    ) -> PaletteDispatch {
        let width = ctx.view.width;
        let screen_height = ctx.screen_height;
        if !palette::CommandPalette::can_display(width, screen_height) {
            self.palette.close();
            self.set_message(" Palette needs 24x5");
            self.restore_scroll(ctx.was_scrolled);
            return PaletteDispatch::Handled { quit: false };
        }
        match input {
            Event::Key(k) => match self.palette.handle_key(*k, screen_height) {
                palette::PaletteKey::Handled(outcome) => {
                    let quit = self.apply_palette_outcome(outcome, ctx);
                    PaletteDispatch::Handled { quit }
                }
                palette::PaletteKey::PassThrough => PaletteDispatch::PassThrough,
            },
            Event::Paste(value) => {
                self.palette.paste(value);
                self.restore_scroll(ctx.was_scrolled);
                PaletteDispatch::Handled { quit: false }
            }
            Event::Mouse(m) => match m.kind {
                MouseEventKind::Down(MouseButton::Left) => {
                    let outcome = if let Some(palette_view) =
                        self.palette.view(width, screen_height)
                        && palette_view.rect.contains(m.column, m.row)
                    {
                        if let Some(index) = palette_view.item_at(m.column, m.row) {
                            let outcome = self.palette.activate_index(index);
                            if !self.palette.is_open() {
                                self.absorb_left_release = true;
                            }
                            outcome
                        } else {
                            palette::PaletteOutcome::Stay
                        }
                    } else {
                        self.palette.close();
                        self.absorb_left_release = true;
                        palette::PaletteOutcome::Closed
                    };
                    let quit = self.apply_palette_outcome(outcome, ctx);
                    PaletteDispatch::Handled { quit }
                }
                MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                    let delta = if m.kind == MouseEventKind::ScrollUp {
                        -1
                    } else {
                        1
                    };
                    self.palette.scroll_by(delta, screen_height);
                    self.restore_scroll(ctx.was_scrolled);
                    PaletteDispatch::Handled { quit: false }
                }
                _ => {
                    self.restore_scroll(ctx.was_scrolled);
                    PaletteDispatch::Handled { quit: false }
                }
            },
            _ => {
                self.restore_scroll(ctx.was_scrolled);
                PaletteDispatch::Handled { quit: false }
            }
        }
    }

    fn apply_palette_outcome(
        &mut self,
        outcome: palette::PaletteOutcome,
        ctx: &DispatchContext<'_>,
    ) -> bool {
        if let palette::PaletteOutcome::Run(cmd) = outcome {
            return self.run_command(cmd, ctx);
        }
        match outcome {
            palette::PaletteOutcome::Stay | palette::PaletteOutcome::Closed => {}
            palette::PaletteOutcome::Copy => {
                if let Some(selected) = self.palette.selected_text().map(str::to_owned)
                    && !self.copy_text(&selected)
                {
                    self.palette.set_error(self.message().trim().to_owned());
                }
            }
            palette::PaletteOutcome::Cut => {
                if let Some(selected) = self.palette.selected_text().map(str::to_owned) {
                    if self.copy_text(&selected) {
                        let _ = self.palette.cut_selected();
                        self.set_message(" Cut");
                    } else {
                        self.palette.set_error(self.message().trim().to_owned());
                    }
                }
            }
            palette::PaletteOutcome::Paste => match self.clipboard.paste() {
                Ok(value) if !value.is_empty() => self.palette.paste(&value),
                Ok(_) => {}
                Err(e) => {
                    let msg = format!("Paste failed: {e}");
                    self.set_message(format!(" {msg}"));
                    self.palette.set_error(msg);
                }
            },
            palette::PaletteOutcome::SetLineWrap(width) => {
                self.set_line_wrap(width, ctx.wrap_anchor, ctx.was_scrolled);
            }
            palette::PaletteOutcome::SetFormatWidth(width) => {
                self.set_format_width(width);
            }
            palette::PaletteOutcome::FormatToWidth(width) => {
                if self.format_active_document(width) {
                    self.snap_to_cursor();
                } else {
                    self.restore_scroll(ctx.was_scrolled);
                }
                return false;
            }
            palette::PaletteOutcome::SubmitSpellLang(lang) => match self.set_spell_lang(lang) {
                Ok(()) => self.palette.close(),
                Err(err) => self.palette.set_error(err.to_string()),
            },
            palette::PaletteOutcome::SubmitTheme(spec) => match self.set_color_theme(spec) {
                Ok(()) => self.palette.close(),
                Err(err) => self.palette.set_error(err.to_string()),
            },
            palette::PaletteOutcome::Run(_) => unreachable!(),
        }
        self.restore_scroll(ctx.was_scrolled);
        false
    }

    fn run_command(
        &mut self,
        cmd: palette::EditorCommand,
        ctx: &DispatchContext<'_>,
    ) -> bool {
        let active = self.active;
        match cmd {
            palette::EditorCommand::ToggleCentered => {
                self.toggle_prose_mode(ctx.wrap_anchor, ctx.was_scrolled);
                self.restore_scroll(ctx.was_scrolled);
            }
            palette::EditorCommand::ToggleSpellcheck => {
                self.toggle_spellcheck();
                self.restore_scroll(ctx.was_scrolled);
            }
            palette::EditorCommand::SetKittyMode(mode) => {
                self.set_kitty_mode(mode, ctx.wrap_anchor, ctx.was_scrolled);
                self.restore_scroll(ctx.was_scrolled);
            }
            palette::EditorCommand::ToggleFormatOnSave => {
                self.toggle_format_on_save();
                self.restore_scroll(ctx.was_scrolled);
            }
            palette::EditorCommand::ToggleThemeBackground => {
                self.toggle_theme_background();
                self.restore_scroll(ctx.was_scrolled);
            }
            palette::EditorCommand::ToggleSidebar => {
                self.toggle_sidebar(ctx.wrap_anchor, ctx.was_scrolled);
                self.restore_scroll(ctx.was_scrolled);
            }
            palette::EditorCommand::ToggleSidebarLineNumbers => {
                self.toggle_sidebar_line_numbers(ctx.wrap_anchor, ctx.was_scrolled);
                self.restore_scroll(ctx.was_scrolled);
            }
            palette::EditorCommand::ToggleSidebarDiff => {
                self.toggle_sidebar_diff(ctx.wrap_anchor, ctx.was_scrolled);
                self.restore_scroll(ctx.was_scrolled);
            }
            palette::EditorCommand::ToggleScrollbar => {
                self.toggle_scrollbar(ctx.wrap_anchor, ctx.was_scrolled);
                self.restore_scroll(ctx.was_scrolled);
            }
            palette::EditorCommand::OpenFile => {
                self.open_file_prompt();
            }
            palette::EditorCommand::Save => {
                self.save_active_or_prompt();
            }
            palette::EditorCommand::SaveAs => {
                self.open_save_as_prompt();
            }
            palette::EditorCommand::Reload => {
                self.reload_active(false, ctx.was_scrolled);
            }
            palette::EditorCommand::DiffAgainstDisk => {
                self.open_diff_against_disk();
                self.restore_scroll(ctx.was_scrolled);
            }
            palette::EditorCommand::NewTab => {
                self.new_untitled_tab();
                self.snap_to_cursor();
            }
            palette::EditorCommand::NextTab => {
                self.switch_tab_next();
                self.snap_to_cursor();
            }
            palette::EditorCommand::PrevTab => {
                self.switch_tab_prev();
                self.snap_to_cursor();
            }
            palette::EditorCommand::CloseTab => {
                if self.close_active_tab(None, ctx.dirty) {
                    return true;
                }
                if self.status.confirm().is_some() {
                    self.restore_scroll(ctx.was_scrolled);
                } else {
                    self.snap_to_cursor();
                }
            }
            palette::EditorCommand::Quit => {
                if self.quit_editor(None) {
                    return true;
                }
                self.restore_scroll(ctx.was_scrolled);
            }
            palette::EditorCommand::Find => {
                self.open_find_bar(false, ctx.was_scrolled);
            }
            palette::EditorCommand::FindAndReplace => {
                self.open_find_bar(true, ctx.was_scrolled);
            }
            palette::EditorCommand::Undo => {
                self.undo_or_redo(History::Undo);
                self.snap_to_cursor();
            }
            palette::EditorCommand::Redo => {
                self.undo_or_redo(History::Redo);
                self.snap_to_cursor();
            }
            palette::EditorCommand::SelectAll => {
                self.select_all_active();
                self.snap_to_cursor();
            }
            palette::EditorCommand::SpellingSuggestions => {
                self.open_spell_menu_at_cursor(ctx);
            }
            palette::EditorCommand::FormatDocument => {
                if self.format_active_document(self.format.width) {
                    self.snap_to_cursor();
                } else {
                    self.restore_scroll(ctx.was_scrolled);
                }
            }
            palette::EditorCommand::Bold => {
                self.toggle_inline_style(context_menu::InlineStyle::Bold);
                self.snap_to_cursor();
            }
            palette::EditorCommand::Italic => {
                self.toggle_inline_style(context_menu::InlineStyle::Italic);
                self.snap_to_cursor();
            }
            palette::EditorCommand::InlineCode => {
                self.toggle_inline_style(context_menu::InlineStyle::InlineCode);
                self.snap_to_cursor();
            }
            palette::EditorCommand::InsertLink => {
                let tab = &self.tabs[active];
                let op =
                    editing::insert_link(tab.document.source(), tab.document.tree(), tab.selection);
                self.apply_edit(op);
                self.snap_to_cursor();
            }
            palette::EditorCommand::Heading(level) => {
                let tab = &self.tabs[active];
                let op = editing::set_heading(
                    tab.document.source(),
                    tab.document.tree(),
                    tab.selection,
                    usize::from(level),
                );
                self.apply_edit(op);
                self.snap_to_cursor();
            }
            palette::EditorCommand::NavigateBack => {
                self.navigate_history(Direction::Back, ctx.was_scrolled);
            }
            palette::EditorCommand::NavigateForward => {
                self.navigate_history(Direction::Forward, ctx.was_scrolled);
            }
            palette::EditorCommand::ShowHelp => {
                self.help.open();
                self.restore_scroll(ctx.was_scrolled);
            }
        }
        false
    }

    fn dispatch_context_menu(
        &mut self,
        input: &Event,
        ctx: &DispatchContext<'_>,
    ) -> bool {
        if !self.context_menu.fits(ctx.view.width, ctx.screen_height) {
            self.context_menu.close();
            if matches!(input, Event::Mouse(m) if m.kind == MouseEventKind::Moved) {
                self.restore_scroll(ctx.was_scrolled);
                return true;
            }
            return false;
        }
        match input {
            Event::Key(k) => match self.context_menu.handle_key(*k) {
                context_menu::ContextMenuKey::Handled(action) => {
                    self.apply_context_menu_action(action, ctx.was_scrolled);
                    true
                }
                context_menu::ContextMenuKey::PassThrough => false,
            },
            Event::Mouse(m) => match m.kind {
                MouseEventKind::Down(MouseButton::Left) => {
                    let action = if let Some(view) =
                        self.context_menu.view(ctx.view.width, ctx.screen_height)
                        && view.rect.contains(m.column, m.row)
                    {
                        if let Some(row_index) = view.item_at(m.column, m.row) {
                            let action = self.context_menu.activate_row(row_index);
                            self.absorb_left_release = true;
                            action
                        } else {
                            context_menu::ContextMenuAction::Stay
                        }
                    } else {
                        self.context_menu.close();
                        self.absorb_left_release = true;
                        context_menu::ContextMenuAction::Closed
                    };
                    self.apply_context_menu_action(action, ctx.was_scrolled);
                    true
                }
                MouseEventKind::Moved
                | MouseEventKind::Drag(MouseButton::Left | MouseButton::Right) => {
                    if let Some(view) = self.context_menu.view(ctx.view.width, ctx.screen_height)
                        && let Some(row_index) = view.item_at(m.column, m.row)
                    {
                        self.context_menu.select_row(row_index);
                    }
                    self.restore_scroll(ctx.was_scrolled);
                    true
                }
                MouseEventKind::Up(MouseButton::Left) => {
                    self.restore_scroll(ctx.was_scrolled);
                    true
                }
                MouseEventKind::Down(MouseButton::Right) => {
                    self.context_menu.close();
                    self.open_context_menu_at_mouse(*m, ctx);
                    self.restore_scroll(ctx.was_scrolled);
                    true
                }
                MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                    self.context_menu.close();
                    false
                }
                _ => {
                    self.restore_scroll(ctx.was_scrolled);
                    true
                }
            },
            Event::Paste(value) => {
                let accepts_paste = self.context_menu.has_enabled_paste();
                self.context_menu.close();
                if accepts_paste && !value.is_empty() {
                    self.paste_into_active(value);
                    self.snap_to_cursor();
                } else {
                    self.restore_scroll(ctx.was_scrolled);
                }
                true
            }
            _ => true,
        }
    }

    fn finish_active_drag(&mut self) {
        let active = self.active;
        if let Some(drag_origin) = self.tabs[active].selection.drag_reveal.take() {
            let tab = &self.tabs[active];
            if tab
                .document
                .line_distance(drag_origin.cursor, tab.selection.cursor)
                > 0
            {
                let origin = location_at(tab, drag_origin.cursor);
                self.record_jump_from(origin);
            }
        }
        self.drag_scroll.reset();
    }

    fn open_context_menu_at_mouse(
        &mut self,
        m: MouseEvent,
        ctx: &DispatchContext<'_>,
    ) {
        if ctx.scrollbar_layout.column == Some(m.column) {
            return;
        }
        let Some(body_row) = m.row.checked_sub(ctx.bar.height()) else {
            return;
        };
        if body_row >= ctx.view.height {
            return;
        }
        self.finish_active_drag();
        let active = self.active;
        if !self.tabs[active].selection.range().is_empty() {
            self.context_menu.open_selection((m.column, m.row));
        } else if self.spell.is_enabled()
            && let Some(on_row) = ctx.page.hit_row(body_row, ctx.top, ctx.view.height)
            && let Some(hit) = ctx
                .page
                .hit(m.column, body_row, ctx.top, ctx.view.height)
                .filter(|(r, _)| *r == on_row)
            && let Some(range) = ctx.page.misspelling_at(m.column, hit).cloned()
        {
            self.open_spell_menu_for_word(range, (m.column, m.row));
        } else {
            let tab = &self.tabs[active];
            self.context_menu.open_general(
                tab.document.can_undo(),
                tab.document.can_redo(),
                (m.column, m.row),
            );
        }
        if !self.context_menu.fits(ctx.view.width, ctx.screen_height) {
            self.context_menu.close();
        }
    }

    fn dispatch_merge_editor(
        &mut self,
        input: &Event,
        ctx: &DispatchContext<'_>,
    ) {
        let width = ctx.view.width;
        let screen_height = ctx.screen_height;
        let was_scrolled = ctx.was_scrolled;
        if self
            .merge
            .as_ref()
            .is_some_and(crate::merge::MergeEditor::is_preview)
        {
            let (header_rows, body_height) = crate::merge::preview_chrome_heights(screen_height);
            let action = match input {
                Event::Key(k) => self
                    .merge
                    .as_mut()
                    .map_or(crate::merge::MergeAction::Stay, |m| {
                        m.handle_preview_key(*k, ctx.page, ctx.top, body_height)
                    }),
                Event::Mouse(m) => {
                    self.merge
                        .as_mut()
                        .map_or(crate::merge::MergeAction::Stay, |merge| {
                            merge.handle_preview_mouse(
                                *m,
                                ctx.page,
                                ctx.top,
                                header_rows,
                                body_height,
                            )
                        })
                }
                _ => crate::merge::MergeAction::Stay,
            };
            self.apply_merge_action(action, width, screen_height, was_scrolled);
            return;
        }
        if self.context_menu.is_open()
            && self.dispatch_merge_context_menu(input, width, screen_height, was_scrolled)
        {
            return;
        }
        let action = match input {
            Event::Key(k) => self
                .merge
                .as_mut()
                .map_or(crate::merge::MergeAction::Stay, |m| {
                    m.handle_key(*k, width, screen_height)
                }),
            Event::Mouse(m) => self
                .merge
                .as_mut()
                .map_or(crate::merge::MergeAction::Stay, |merge| {
                    merge.handle_mouse(*m, width, screen_height)
                }),
            _ => crate::merge::MergeAction::Stay,
        };
        self.apply_merge_action(action, width, screen_height, was_scrolled);
    }

    fn dispatch_merge_context_menu(
        &mut self,
        input: &Event,
        width: u16,
        screen_height: u16,
        was_scrolled: bool,
    ) -> bool {
        if !self.context_menu.fits(width, screen_height) {
            self.context_menu.close();
            if matches!(input, Event::Mouse(m) if m.kind == MouseEventKind::Moved) {
                return true;
            }
            return false;
        }
        match input {
            Event::Key(k) => match self.context_menu.handle_key(*k) {
                context_menu::ContextMenuKey::Handled(action) => {
                    self.apply_context_menu_action(action, was_scrolled);
                    true
                }
                context_menu::ContextMenuKey::PassThrough => true,
            },
            Event::Mouse(m) => match m.kind {
                MouseEventKind::Down(MouseButton::Left) => {
                    let action = if let Some(view) = self.context_menu.view(width, screen_height)
                        && view.rect.contains(m.column, m.row)
                    {
                        if let Some(row_index) = view.item_at(m.column, m.row) {
                            self.context_menu.activate_row(row_index)
                        } else {
                            context_menu::ContextMenuAction::Stay
                        }
                    } else {
                        self.context_menu.close();
                        context_menu::ContextMenuAction::Closed
                    };
                    self.apply_context_menu_action(action, was_scrolled);
                    true
                }
                MouseEventKind::Moved
                | MouseEventKind::Drag(MouseButton::Left | MouseButton::Right) => {
                    if let Some(view) = self.context_menu.view(width, screen_height)
                        && let Some(row_index) = view.item_at(m.column, m.row)
                    {
                        self.context_menu.select_row(row_index);
                    }
                    true
                }
                MouseEventKind::Up(MouseButton::Left | MouseButton::Right) => true,
                MouseEventKind::Down(MouseButton::Right) => {
                    self.context_menu.close();
                    false
                }
                MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                    self.context_menu.close();
                    false
                }
                _ => true,
            },
            Event::Paste(_) => {
                self.context_menu.close();
                true
            }
            _ => true,
        }
    }

    fn dispatch_help_pane(
        &mut self,
        input: &Event,
        width: u16,
        screen_height: u16,
    ) -> bool {
        match input {
            Event::Key(k) => {
                self.help.handle_key(*k, width, screen_height) == help::HelpKey::Handled
            }
            Event::Mouse(m) => {
                match m.kind {
                    MouseEventKind::ScrollUp => {
                        self.help
                            .scroll_by(-help::WHEEL_SCROLL_LINES, width, screen_height);
                    }
                    MouseEventKind::ScrollDown => {
                        self.help
                            .scroll_by(help::WHEEL_SCROLL_LINES, width, screen_height);
                    }
                    _ => {}
                }
                true
            }
            Event::Paste(_) => true,
            _ => true,
        }
    }

    fn dispatch_save_prompt(
        &mut self,
        input: &Event,
        bar: &render::TabBar,
        height: u16,
    ) -> bool {
        match input {
            Event::Key(k) => {
                if let save_as::SavePromptKey::Handled(outcome) = self.save_as.handle_key(*k) {
                    match outcome {
                        save_as::SavePromptOutcome::Stay => self.follow = false,
                        save_as::SavePromptOutcome::Closed => {}
                        save_as::SavePromptOutcome::Submit(path) => {
                            self.save_active_to(path, None);
                        }
                        save_as::SavePromptOutcome::SubmitOpen(path) => {
                            self.open_file_tab(path);
                        }
                        save_as::SavePromptOutcome::Copy => {
                            if let Some(selected) = self.save_as.selected_text().map(str::to_owned)
                            {
                                self.copy_text(&selected);
                            }
                            self.follow = false;
                        }
                        save_as::SavePromptOutcome::Cut => {
                            if let Some(selected) = self.save_as.selected_text().map(str::to_owned)
                                && self.copy_text(&selected)
                            {
                                let _ = self.save_as.cut_selected();
                                self.set_message(" Cut");
                            }
                            self.follow = false;
                        }
                        save_as::SavePromptOutcome::Paste => {
                            match self.clipboard.paste() {
                                Ok(value) if !value.is_empty() => self.save_as.paste(&value),
                                Ok(_) => {}
                                Err(e) => self.set_message(format!(" Paste failed: {e}")),
                            }
                            self.follow = false;
                        }
                    }
                    return true;
                }
            }
            Event::Paste(value) => {
                self.save_as.paste(value);
                self.follow = false;
                return true;
            }
            Event::Mouse(m)
                if m.row < bar.height() && m.kind == MouseEventKind::Down(MouseButton::Left) =>
            {
                if bar.hit(m.column).is_some() {
                    self.save_as.close();
                } else {
                    self.follow = false;
                    return true;
                }
            }
            Event::Mouse(m)
                if m.row < bar.height() && m.kind == MouseEventKind::Down(MouseButton::Right) =>
            {
                self.follow = false;
                return true;
            }
            Event::Mouse(m)
                if (is_selection_event(m.kind)
                    || m.kind == MouseEventKind::Down(MouseButton::Right))
                    && (m.row >= bar.height() + height
                        || (m.row >= bar.height()
                            && matches!(
                                m.kind,
                                MouseEventKind::Drag(MouseButton::Left)
                                    | MouseEventKind::Up(MouseButton::Left)
                            ))) =>
            {
                self.follow = false;
                return true;
            }
            Event::Mouse(m)
                if matches!(
                    m.kind,
                    MouseEventKind::Down(MouseButton::Back | MouseButton::Forward)
                ) =>
            {
                self.follow = false;
                return true;
            }
            Event::Mouse(m)
                if m.row >= bar.height()
                    && m.row < bar.height() + height
                    && matches!(
                        m.kind,
                        MouseEventKind::Down(MouseButton::Left | MouseButton::Right)
                    ) =>
            {
                self.save_as.close();
            }
            _ => {}
        }
        false
    }

    fn dispatch_find_prompt(
        &mut self,
        input: &Event,
        bar: &render::TabBar,
        height: u16,
    ) -> bool {
        let active = self.active;
        match input {
            Event::Key(k) => {
                let is_step = matches!(
                    k.code,
                    KeyCode::Enter | KeyCode::Down | KeyCode::Up | KeyCode::F(3)
                ) && !k.modifiers.contains(KeyModifiers::CONTROL);
                if let find::FindKey::Handled(outcome) =
                    self.find.handle_key(*k, &self.tabs[active].document.text)
                {
                    match outcome {
                        find::FindOutcome::Copy => {
                            if let Some(selected) = self.find.selected_text().map(str::to_owned) {
                                self.copy_text(&selected);
                            }
                            self.follow = false;
                        }
                        find::FindOutcome::Cut => {
                            if let Some(selected) = self.find.selected_text().map(str::to_owned)
                                && self.copy_text(&selected)
                                && let Some((_, outcome)) =
                                    self.find.cut_selected(&self.tabs[active].document.text)
                            {
                                self.apply_find_outcome(outcome, false);
                                self.set_message(" Cut");
                            } else {
                                self.follow = false;
                            }
                        }
                        find::FindOutcome::ReplaceOne { range, replacement } => {
                            self.replace_one_match(range, &replacement);
                        }
                        find::FindOutcome::ReplaceAll {
                            matches,
                            replacement,
                        } => {
                            self.replace_all_matches(&matches, &replacement);
                        }
                        find::FindOutcome::Paste => match self.clipboard.paste() {
                            Ok(value) if !value.is_empty() => {
                                let outcome =
                                    self.find.paste(&value, &self.tabs[active].document.text);
                                self.apply_find_outcome(outcome, false);
                            }
                            Ok(_) => self.follow = false,
                            Err(e) => {
                                self.set_message(format!(" Paste failed: {e}"));
                                self.follow = false;
                            }
                        },
                        other => self.apply_find_outcome(other, is_step),
                    }
                    return true;
                }
                if !self.find.is_open() {
                    self.history.pin_current();
                }
            }
            Event::Paste(value) => {
                let outcome = self.find.paste(value, &self.tabs[active].document.text);
                self.apply_find_outcome(outcome, false);
                return true;
            }
            Event::Mouse(m)
                if m.row < bar.height() && m.kind == MouseEventKind::Down(MouseButton::Right) =>
            {
                self.follow = false;
                return true;
            }
            Event::Mouse(m)
                if (is_selection_event(m.kind)
                    || m.kind == MouseEventKind::Down(MouseButton::Right))
                    && (m.row >= bar.height() + height
                        || (m.row >= bar.height()
                            && matches!(
                                m.kind,
                                MouseEventKind::Drag(MouseButton::Left)
                                    | MouseEventKind::Up(MouseButton::Left)
                            ))) =>
            {
                self.follow = false;
                return true;
            }
            Event::Mouse(m)
                if matches!(
                    m.kind,
                    MouseEventKind::Down(MouseButton::Back | MouseButton::Forward)
                ) =>
            {
                self.follow = false;
                return true;
            }
            Event::Mouse(m)
                if m.row >= bar.height()
                    && m.row < bar.height() + height
                    && matches!(
                        m.kind,
                        MouseEventKind::Down(MouseButton::Left | MouseButton::Right)
                    ) =>
            {
                self.find.close();
                self.history.pin_current();
            }
            _ => {}
        }
        false
    }

    fn dispatch_mouse(
        &mut self,
        m: MouseEvent,
        ctx: &DispatchContext<'_>,
        now: Instant,
    ) {
        let bar = ctx.bar;
        let page = ctx.page;
        let top = ctx.top;
        let height = ctx.view.height;
        let was_scrolled = ctx.was_scrolled;
        let active = self.active;
        match m.kind {
            MouseEventKind::Down(MouseButton::Back) => {
                self.finish_active_drag();
                let _ = self.run_command(palette::EditorCommand::NavigateBack, ctx);
            }
            MouseEventKind::Down(MouseButton::Forward) => {
                self.finish_active_drag();
                let _ = self.run_command(palette::EditorCommand::NavigateForward, ctx);
            }
            MouseEventKind::Down(MouseButton::Right) => {
                self.open_context_menu_at_mouse(m, ctx);
                self.restore_scroll(was_scrolled);
            }
            MouseEventKind::Up(MouseButton::Right) | MouseEventKind::Drag(MouseButton::Right) => {
                self.restore_scroll(was_scrolled);
            }
            kind if is_selection_event(kind) => {
                if m.kind == MouseEventKind::Down(MouseButton::Left)
                    && ctx.scrollbar_layout.column == Some(m.column)
                    && m.row >= bar.height()
                    && m.row < bar.height().saturating_add(ctx.view.height)
                {
                    self.clicks = Clicks::default();
                    self.tabs[active].selection.drag_reveal = None;
                    self.drag_scroll.reset();
                    self.absorb_left_release = true;
                    self.restore_scroll(was_scrolled);
                    return;
                }
                if m.row < bar.height() && m.kind == MouseEventKind::Down(MouseButton::Left) {
                    self.clicks = Clicks::default();
                    self.tabs[active].selection.drag_reveal = None;
                    self.drag_scroll.reset();
                    if let Some(index) = bar.hit(m.column) {
                        let origin = (index != active).then(|| self.current_location());
                        self.first_visible = Some(bar.first);
                        self.active = index;
                        if let Some(origin) = origin {
                            self.record_jump_from(origin);
                        }
                        if self.find.is_open() {
                            let tab = &self.tabs[self.active];
                            let outcome = self.find.switch_tab(
                                &tab.document.text,
                                tab.selection,
                                tab.active_match().cloned(),
                            );
                            self.apply_find_outcome(outcome, false);
                        }
                    }
                    return;
                }
                if m.kind == MouseEventKind::Drag(MouseButton::Left) {
                    if self.is_dragging() {
                        let bounds = page_scroll_bounds(
                            page,
                            top,
                            height,
                            self.tabs[active].document.text.byte_len(),
                        );
                        match self.drag_scroll.on_drag(
                            m.column,
                            m.row,
                            bar.height(),
                            height,
                            bounds,
                            now,
                        ) {
                            DragAction::Step(step) => {
                                self.apply_drag_scroll(
                                    page,
                                    top,
                                    height,
                                    step.direction,
                                    step.column,
                                    step.outside_body,
                                    true,
                                );
                                return;
                            }
                            DragAction::HoldOutside { direction, column } => {
                                self.apply_drag_scroll(
                                    page, top, height, direction, column, true, false,
                                );
                                return;
                            }
                            DragAction::Body => {}
                        }
                    } else {
                        self.drag_scroll.reset();
                    }
                } else if m.kind == MouseEventKind::Up(MouseButton::Left) {
                    self.drag_scroll.reset();
                }
                let body_row = m.row.checked_sub(bar.height());
                let is_shift_down = m.kind == MouseEventKind::Down(MouseButton::Left)
                    && m.modifiers == KeyModifiers::SHIFT;
                let is_drag_target = matches!(
                    m.kind,
                    MouseEventKind::Drag(MouseButton::Left) | MouseEventKind::Up(MouseButton::Left)
                ) && self.tabs[active].selection.drag_reveal.is_some()
                    && !self.clicks.is_click_release(m)
                    && !self.clicks.is_double_click_release(m);
                let hit = body_row
                    .and_then(|row| page.hit(m.column, row, top, height))
                    .map(|(row_idx, offset)| {
                        // Revealed image preview rows sit below the editable
                        // source, so drags and Shift-clicks across them target
                        // the trailing boundary while plain clicks keep
                        // targeting the image start.
                        let target_preview_end = page.rows[row_idx].preview_only
                            && (is_drag_target
                                || ((is_shift_down || self.clicks.is_extend_release(m))
                                    && page.rows[row_idx].block_image.is_some()));
                        if target_preview_end {
                            (row_idx, page.rows[row_idx].end())
                        } else {
                            (row_idx, offset)
                        }
                    });
                let on_row = body_row.and_then(|row| page.hit_row(row, top, height));
                let image_hit = hit
                    .filter(|(row_idx, _)| on_row == Some(*row_idx))
                    .and_then(|h| page.image_at(m.column, h))
                    .cloned();
                let on_rendered_image = hit
                    .is_some_and(|(row_idx, _)| page.rows[row_idx].block_image.is_some())
                    || image_hit.as_ref().is_some_and(|h| !h.revealed);
                let select_image_range = (!is_drag_target && on_rendered_image)
                    .then(|| image_hit.as_ref().map(|h| h.range.clone()))
                    .flatten();
                let word_range = if is_drag_target {
                    self.tabs[active]
                        .selection
                        .drag_reveal
                        .zip(hit)
                        .and_then(|(reveal, h)| {
                            self.drag_word_target(page, reveal, m.column, h, on_row == Some(h.0))
                        })
                } else {
                    self.clicks.double_click_context(m, now).and_then(|ctx| {
                        let tab = &self.tabs[active];
                        crate::markdown::rendered_word_range(
                            tab.document.tree(),
                            tab.document.source(),
                            ctx.offset,
                            ctx.reveal.cursor,
                            ctx.reveal.anchor,
                            ctx.active_match.as_ref(),
                            self.kitty,
                            ctx.window_bounds,
                        )
                    })
                };
                let reveal_match = (m.kind == MouseEventKind::Down(MouseButton::Left))
                    .then(|| {
                        active_highlights(&self.find, &self.tabs[active])
                            .active
                            .cloned()
                    })
                    .flatten();
                let window_bounds = (m.kind == MouseEventKind::Down(MouseButton::Left))
                    .then_some(page.start..page.start + page.source.len());
                let triple_click = self.clicks.triple_click_offset(m, now).and_then(|offset| {
                    let tree = self.tabs[active].document.tree();
                    if let Some(range) =
                        crate::markdown::table_cell_selection_range_at(tree, offset)
                    {
                        Some(TripleClickTarget::Exact(range))
                    } else {
                        crate::markdown::list_item_selection_bounds_at(tree, offset)
                            .map(TripleClickTarget::Bounds)
                    }
                });
                let hit_end = body_row
                    .and_then(|row| page.hit_end(m.column, row, top, height))
                    .map(|(row_idx, offset)| {
                        let target_preview_end = page.rows[row_idx].preview_only
                            && (is_drag_target
                                || ((is_shift_down || self.clicks.is_extend_release(m))
                                    && page.rows[row_idx].block_image.is_some()));
                        if target_preview_end {
                            page.rows[row_idx].end()
                        } else {
                            offset
                        }
                    });
                let character_selection = hit.and_then(|(_, offset)| {
                    let target_end = hit_end.unwrap_or(offset);
                    if is_shift_down {
                        let anchor = self.tabs[active].selection.anchor;
                        Some(
                            self.resolve_interior_selection((anchor, anchor), (offset, target_end)),
                        )
                    } else if matches!(
                        m.kind,
                        MouseEventKind::Drag(MouseButton::Left)
                            | MouseEventKind::Up(MouseButton::Left)
                    ) && !self.clicks.is_double_click_release(m)
                    {
                        match self.tabs[active].selection.drag_reveal.map(|r| r.mode) {
                            Some(DragMode::Character {
                                anchor_start,
                                anchor_end,
                            }) => Some(self.resolve_interior_selection(
                                (anchor_start, anchor_end),
                                (offset, target_end),
                            )),
                            _ => None,
                        }
                    } else {
                        None
                    }
                });
                let tab = &mut self.tabs[active];
                let before_sel = tab.selection;
                if let Some(index) = tab.selection.mouse_with_targets(
                    m,
                    hit,
                    ClickTargets {
                        image_range: select_image_range,
                        word_range,
                        triple_click,
                        reveal_match,
                        window_bounds,
                        anchor_end: hit_end,
                        character_selection,
                    },
                    tab.document.source(),
                    &mut self.clicks,
                    now,
                ) {
                    if m.kind == MouseEventKind::Down(MouseButton::Left) {
                        if tab.selection.drag_reveal.is_some() {
                            self.drag_scroll = DragScroll::begin(m.row);
                        } else {
                            self.drag_scroll.reset();
                        }
                    }
                    // Keep any forced find reveal stationary until release,
                    // matching Selection::drag_reveal.
                    if tab.selection.drag_reveal.is_none() {
                        tab.last_match = None;
                    } else {
                        // Keep the viewport stationary until MouseUp so the
                        // release resolves against the same rows even when
                        // pressing a preview slice whose source is offscreen.
                        self.follow = false;
                    }
                    tab.preferred_caret = (!page.rows[index].preview_only)
                        .then(|| page.caret_hint(index, m.column, tab.selection.cursor));
                    let completed_origin = tab
                        .selection
                        .drag_reveal
                        .is_none()
                        .then(|| {
                            before_sel
                                .drag_reveal
                                .map_or(before_sel.cursor, |r| r.cursor)
                        })
                        .filter(|&origin_offset| {
                            tab.document
                                .line_distance(origin_offset, tab.selection.cursor)
                                > 0
                        })
                        .map(|origin_offset| location_at(tab, origin_offset));
                    let click_release = hit
                        .and_then(|h| self.clicks.released(m, h.1).map(|modifiers| (h, modifiers)));
                    if let Some(origin) = completed_origin {
                        self.record_jump_from(origin);
                    }
                    if let Some((hit, modifiers)) = click_release {
                        self.dispatch_click_release(
                            m,
                            page,
                            hit,
                            on_row,
                            image_hit.as_ref(),
                            modifiers,
                        );
                    }
                } else if tab.selection != before_sel && tab.selection.drag_reveal.is_none() {
                    let origin_offset = before_sel
                        .drag_reveal
                        .map_or(before_sel.cursor, |r| r.cursor);
                    let completed_origin = (tab
                        .document
                        .line_distance(origin_offset, tab.selection.cursor)
                        > 0)
                    .then(|| location_at(tab, origin_offset));
                    tab.last_match = None;
                    tab.preferred_caret = None;
                    self.drag_scroll.reset();
                    if let Some(origin) = completed_origin {
                        self.record_jump_from(origin);
                    }
                } else {
                    if m.kind == MouseEventKind::Down(MouseButton::Left) {
                        if tab.selection.drag_reveal.is_some() {
                            self.drag_scroll = DragScroll::begin(m.row);
                        } else {
                            self.drag_scroll.reset();
                        }
                    }
                    self.follow = false;
                }
            }
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                self.drag_scroll.stop_scrolling();
                self.follow = false;
                self.scrolled = true;
                self.tabs[active].top = page.anchor(if m.kind == MouseEventKind::ScrollUp {
                    top.saturating_sub(3)
                } else {
                    (top + 3).min(page.first_visible_above(page.rows.len() - 1, height))
                });
            }
            _ => {}
        }
    }

    fn dispatch_click_release(
        &mut self,
        m: MouseEvent,
        page: &layout::Page<'_>,
        hit: (usize, usize),
        on_row: Option<usize>,
        image_hit: Option<&layout::ImageHit>,
        modifiers: KeyModifiers,
    ) {
        let active = self.active;
        let tab = &mut self.tabs[active];
        if on_row == Some(hit.0)
            && page.rows[hit.0].contains_column(m.column)
            && let Some((open_tag_start, default_open, currently_open)) =
                page.details_header_at(hit.0)
        {
            if modifiers.is_empty() {
                set_details_open(
                    &mut tab.details_open,
                    open_tag_start,
                    default_open,
                    !currently_open,
                );
                tab.revealed_details = None;
                tab.selection = Selection::at(page.rows[hit.0].hit(0));
                self.clicks.followed();
            } else if modifiers == KeyModifiers::ALT {
                if !currently_open {
                    set_details_open(&mut tab.details_open, open_tag_start, default_open, true);
                }
                tab.revealed_details = Some(open_tag_start);
                tab.selection = Selection::at(page.rows[hit.0].hit(0));
                self.clicks.followed();
            }
        } else if on_row == Some(hit.0)
            && let Some(task) = page.task_at(m.column, hit).cloned()
        {
            if modifiers.is_empty() {
                self.toggle_task(&task);
                self.clicks.followed();
            } else if modifiers == KeyModifiers::ALT {
                tab.selection = Selection::at(task.range.start + 1);
                tab.last_match = None;
                tab.preferred_caret = None;
                self.clicks.followed();
            }
        } else if modifiers == KeyModifiers::CONTROL {
            if let Some(target) = page.link(m.column, hit).cloned() {
                self.follow_link(target, true);
            } else if let Some(target) = image_hit.and_then(|h| h.open_target.as_ref()) {
                self.clicks.followed();
                if let Err(e) = target.open_detached() {
                    self.set_message(format!(" Cannot open image: {e}"));
                }
            }
        } else if modifiers.is_empty() {
            if let Some(img) = image_hit {
                if img.mode == images::ImageMode::Inline && !img.revealed {
                    tab.revealed_inline_image = Some(img.range.start);
                }
            } else if let Some(target) = page.clickable_link(m.column, hit).cloned() {
                self.follow_link(target, false);
            }
        }
    }

    fn dispatch_closed_find_step(
        &mut self,
        k: KeyEvent,
    ) {
        let forward = !k.modifiers.contains(KeyModifiers::SHIFT);
        let origin = self.current_location();
        let tab = &mut self.tabs[self.active];
        if let Some((range, index, total)) = self.find.step_closed(
            &tab.document.text,
            tab.selection,
            tab.active_match(),
            forward,
        ) {
            let blocks = crate::markdown::details_blocks(tab.document.tree());
            tab.expand_details_for(&blocks, &range);
            let snapped = tab.document.snap_range(range.clone());
            tab.selection = Selection {
                anchor: snapped.start,
                cursor: snapped.end,
                drag_reveal: None,
            };
            tab.last_match = Some(find::MatchReveal {
                exact: range,
                selection: snapped,
            });
            tab.preferred_caret = None;
            tab.revealed_inline_image = None;
            self.record_jump_from(origin);
            self.set_message(format!(" Match {index}/{total}"));
        } else if self.find.has_query() {
            self.set_message(" No matches");
        }
    }

    fn quit_editor(
        &mut self,
        quitting: Option<ConfirmAction>,
    ) -> bool {
        if quitting == Some(ConfirmAction::QuitAll) || !self.tabs.iter().any(|t| t.document.dirty())
        {
            self.clear_all_caches_for_exit();
            return true;
        }
        self.status.set_confirm(ConfirmAction::QuitAll);
        false
    }

    fn switch_tab_next(&mut self) {
        let count = self.tabs.len();
        if count > 1 {
            let origin = self.current_location();
            self.first_visible = None;
            self.active = (self.active + 1) % count;
            self.record_jump_from(origin);
        } else {
            self.first_visible = None;
        }
    }

    fn switch_tab_prev(&mut self) {
        let count = self.tabs.len();
        if count > 1 {
            let origin = self.current_location();
            self.first_visible = None;
            self.active = (self.active + count - 1) % count;
            self.record_jump_from(origin);
        } else {
            self.first_visible = None;
        }
    }

    fn close_active_tab(
        &mut self,
        quitting: Option<ConfirmAction>,
        dirty: bool,
    ) -> bool {
        let count = self.tabs.len();
        let active = self.active;
        if dirty && quitting != Some(ConfirmAction::CloseTab) {
            self.status.set_confirm(ConfirmAction::CloseTab);
            false
        } else if count == 1 {
            self.clear_all_caches_for_exit();
            true
        } else {
            self.clear_tab_cache_on_discard(&self.tabs[active]);
            let closed_id = self.tabs[active].id;
            self.tabs.remove(active);
            self.diffs.cancel_tab(closed_id);
            self.first_visible = None;
            self.active = active.min(self.tabs.len() - 1);
            let next_active = self.current_location();
            self.history.remove_tab(closed_id, next_active);
            false
        }
    }

    fn open_find_bar(
        &mut self,
        replace: bool,
        was_scrolled: bool,
    ) {
        self.scrolled = was_scrolled;
        let tab = &self.tabs[self.active];
        let outcome = if replace {
            self.find.open_replace(
                &tab.document.text,
                tab.selection,
                tab.active_match().cloned(),
            )
        } else {
            self.find.open(
                &tab.document.text,
                tab.selection,
                tab.active_match().cloned(),
            )
        };
        self.apply_find_outcome(outcome, false);
    }

    fn select_all_active(&mut self) {
        let origin = self.current_location();
        let tab = &mut self.tabs[self.active];
        tab.selection = Selection {
            cursor: tab.document.text.byte_len(),
            ..Selection::default()
        };
        tab.last_match = None;
        tab.preferred_caret = None;
        tab.revealed_inline_image = None;
        self.record_jump_from(origin);
    }

    pub(super) fn undo_or_redo(
        &mut self,
        direction: History,
    ) {
        let tab = &mut self.tabs[self.active];
        if let Some(restored) = tab.document.restore_with_deltas(direction) {
            let tab_id = tab.id;
            let mut adjusted_origin = tab.selection.cursor;
            let asc_deltas: Vec<_> = restored.deltas.iter().rev().cloned().collect();
            tab.adjust_details_after_deltas(&asc_deltas);
            for d in restored.deltas {
                let range = d.start..d.start + d.removed_len;
                self.history
                    .adjust_after_edit(tab_id, &range, d.inserted_len);
                adjusted_origin = adjust_offset(adjusted_origin, &range, d.inserted_len);
            }
            tab.selection = restored.selection;
            if let Some(newline) = restored.newline {
                tab.newline = newline;
            }
            tab.last_match = None;
            tab.preferred_caret = None;
            tab.revealed_inline_image = None;
            tab.revealed_details = None;
            tab.stable_image_preview = None;
            let cursor = restored.selection.cursor;
            let blocks = tab.document.details_blocks_if_present();
            tab.expand_details_for(&blocks, &(cursor..cursor.saturating_add(1)));
            let line_moved = tab.document.line_distance(adjusted_origin, cursor);
            let origin = location_at(tab, adjusted_origin);
            if line_moved > 0 {
                self.record_jump_from(origin);
            } else {
                self.record_edit();
            }
        }
    }

    fn open_file_prompt(&mut self) {
        let dir = self.tabs[self.active]
            .path
            .as_deref()
            .and_then(Path::parent)
            .map(Path::to_path_buf);
        self.save_as.open_file(dir.as_deref());
        self.follow = false;
    }

    fn open_save_as_prompt(&mut self) {
        let current = self.tabs[self.active].path.clone();
        self.save_as.open_save_as(current.as_deref());
        self.follow = false;
    }

    pub(super) fn save_active_or_prompt(&mut self) {
        if let Some(path) = self.tabs[self.active].path.clone() {
            self.save_active_to(path, None);
        } else {
            self.save_as.open();
            self.follow = false;
        }
    }

    fn open_spell_menu_at_cursor(
        &mut self,
        ctx: &DispatchContext<'_>,
    ) {
        let bar = ctx.bar;
        let view = ctx.view;
        let page = ctx.page;
        let top = ctx.top;
        let height = ctx.view.height;
        let was_scrolled = ctx.was_scrolled;
        if !self.spell.is_enabled() {
            self.set_message(" Spellcheck is off (press F7 to enable)");
            self.follow = !was_scrolled;
            self.scrolled = was_scrolled;
            return;
        }
        let active = self.active;
        let cursor = self.tabs[active].selection.cursor;
        if page.contains_cursor {
            if let Some(range) = page.misspelling_at_cursor(cursor).cloned() {
                if let Some(anchor) = page.misspelling_anchor(&range, top, height, bar.height()) {
                    self.open_spell_menu_for_word(range, anchor);
                    self.follow = !was_scrolled;
                    self.scrolled = was_scrolled;
                } else {
                    let caret_top = page.follow(page.resolve(self.tabs[active].top), height);
                    let anchor = page
                        .misspelling_anchor(&range, caret_top, height, bar.height())
                        .unwrap_or((page.caret.1, bar.height()));
                    self.open_spell_menu_for_word(range, anchor);
                    self.follow = true;
                    self.scrolled = false;
                }
                if !self.context_menu.fits(view.width, ctx.screen_height) {
                    self.context_menu.close();
                    self.restore_scroll(was_scrolled);
                }
            } else {
                self.set_message(" No misspelled word at cursor");
                self.follow = !was_scrolled;
                self.scrolled = was_scrolled;
            }
            return;
        }
        let caret_window = self.build_caret_window(view, cursor);
        let margins = layout::PageMargins {
            left: ctx.sidebar_layout.total_width,
            right: ctx.scrollbar_layout.width(),
        };
        let caret_page = self.build_page_for_window(view, margins, &caret_window, cursor);
        if let Some(range) = caret_page.misspelling_at_cursor(cursor).cloned() {
            let caret_top = caret_page.follow(caret_page.resolve(self.tabs[active].top), height);
            let anchor = caret_page
                .misspelling_anchor(&range, caret_top, height, bar.height())
                .unwrap_or((caret_page.caret.1, bar.height()));
            self.open_spell_menu_for_word(range, anchor);
            if self.context_menu.fits(view.width, ctx.screen_height) {
                self.follow = true;
                self.scrolled = false;
            } else {
                self.context_menu.close();
                self.restore_scroll(was_scrolled);
            }
        } else {
            self.set_message(" No misspelled word at cursor");
            self.follow = !was_scrolled;
            self.scrolled = was_scrolled;
        }
    }

    fn dispatch_ctrl_key(
        &mut self,
        k: KeyEvent,
        quitting: Option<ConfirmAction>,
        pending: Option<Conflict>,
        ctx: &DispatchContext<'_>,
    ) -> bool {
        match k.code {
            KeyCode::Char('q' | 'Q') => {
                return self.quit_editor(quitting);
            }
            KeyCode::Char('c' | 'C') => {
                self.copy_active();
            }
            KeyCode::Char('x' | 'X') => {
                let _ = self.cut_active();
            }
            KeyCode::Char('v' | 'V') => {
                let _ = self.paste_from_clipboard();
            }
            KeyCode::Char('n') | KeyCode::Tab | KeyCode::PageDown => {
                let _ = self.run_command(palette::EditorCommand::NextTab, ctx);
            }
            KeyCode::BackTab | KeyCode::PageUp => {
                let _ = self.run_command(palette::EditorCommand::PrevTab, ctx);
            }
            KeyCode::Char('w') => {
                return self.close_active_tab(quitting, ctx.dirty);
            }
            KeyCode::Char('f' | 'F') => {
                let _ = self.run_command(palette::EditorCommand::Find, ctx);
            }
            KeyCode::Char('h' | 'H') => {
                let _ = self.run_command(palette::EditorCommand::FindAndReplace, ctx);
            }
            KeyCode::Char('a' | 'A') => {
                let _ = self.run_command(palette::EditorCommand::SelectAll, ctx);
            }
            KeyCode::Char(c @ ('z' | 'Z' | 'y' | 'Y')) => {
                let cmd = if c == 'z' && !k.modifiers.contains(KeyModifiers::SHIFT) {
                    palette::EditorCommand::Undo
                } else {
                    palette::EditorCommand::Redo
                };
                let _ = self.run_command(cmd, ctx);
            }
            KeyCode::Char('d' | 'D') => {
                if let Some(conflict) = pending {
                    self.open_merge_from_conflict(conflict);
                }
            }
            KeyCode::Char('o' | 'O') => {
                if let Some(conflict) = pending {
                    self.save_active_to(conflict.path, Some(&conflict.disk));
                } else {
                    let _ = self.run_command(palette::EditorCommand::OpenFile, ctx);
                }
            }
            KeyCode::Char('t' | 'T') => {
                let _ = self.run_command(palette::EditorCommand::NewTab, ctx);
            }
            KeyCode::Char('r' | 'R') => {
                self.reload_active(quitting == Some(ConfirmAction::ReloadTab), ctx.was_scrolled);
            }
            KeyCode::Char('b' | 'B') => {
                let _ = self.run_command(palette::EditorCommand::Bold, ctx);
            }
            KeyCode::Char('i' | 'I') => {
                let _ = self.run_command(palette::EditorCommand::Italic, ctx);
            }
            KeyCode::Char('e' | 'E') => {
                let _ = self.run_command(palette::EditorCommand::InlineCode, ctx);
            }
            KeyCode::Char('k' | 'K') => {
                let _ = self.run_command(palette::EditorCommand::InsertLink, ctx);
            }
            KeyCode::Char(d @ '1'..='6') => {
                let _ = self.run_command(palette::EditorCommand::Heading(d as u8 - b'0'), ctx);
            }
            KeyCode::Char('s' | 'S') if k.modifiers.contains(KeyModifiers::SHIFT) => {
                let _ = self.run_command(palette::EditorCommand::SaveAs, ctx);
            }
            KeyCode::Char('s') => {
                let _ = self.run_command(palette::EditorCommand::Save, ctx);
            }
            _ => {}
        }
        false
    }

    fn dispatch_alt_key(
        &mut self,
        k: KeyEvent,
        ctx: &DispatchContext<'_>,
    ) {
        match k.code {
            KeyCode::Left if !k.modifiers.contains(KeyModifiers::SHIFT) => {
                let _ = self.run_command(palette::EditorCommand::NavigateBack, ctx);
            }
            KeyCode::Right if !k.modifiers.contains(KeyModifiers::SHIFT) => {
                let _ = self.run_command(palette::EditorCommand::NavigateForward, ctx);
            }
            KeyCode::Char('.') => {
                let _ = self.run_command(palette::EditorCommand::SpellingSuggestions, ctx);
            }
            KeyCode::Char('i' | 'I') => {
                let _ = self.run_command(palette::EditorCommand::Italic, ctx);
            }
            KeyCode::Char('s' | 'S') => {
                let _ = self.run_command(palette::EditorCommand::SaveAs, ctx);
            }
            KeyCode::Char(d @ '1'..='6') => {
                let _ = self.run_command(palette::EditorCommand::Heading(d as u8 - b'0'), ctx);
            }
            _ => {}
        }
    }

    fn dispatch_editing_key(
        &mut self,
        k: KeyEvent,
        page: &layout::Page<'_>,
        typed_at: Option<Instant>,
    ) {
        let active = self.active;
        if self.tabs[active].selection.range().is_empty()
            && !k.modifiers.contains(KeyModifiers::SHIFT)
            && !k.modifiers.contains(KeyModifiers::CONTROL)
            && k.code == KeyCode::Char(' ')
            && let Some(task) = page
                .task_at_cursor(self.tabs[active].selection.cursor)
                .cloned()
        {
            self.toggle_task(&task);
            return;
        }
        let tab = &mut self.tabs[active];
        if tab.selection.range().is_empty()
            && !k.modifiers.contains(KeyModifiers::SHIFT)
            && !k.modifiers.contains(KeyModifiers::CONTROL)
            && let Some((open_tag_start, default_open, currently_open)) =
                page.details_header_at(page.caret.0)
        {
            match k.code {
                KeyCode::Enter | KeyCode::Char(' ') => {
                    tab.document.break_edit_group();
                    set_details_open(
                        &mut tab.details_open,
                        open_tag_start,
                        default_open,
                        !currently_open,
                    );
                    tab.revealed_details = None;
                    tab.selection = Selection::at(page.rows[page.caret.0].hit(0));
                    tab.last_match = None;
                    tab.preferred_caret = None;
                    return;
                }
                KeyCode::Right => {
                    if currently_open {
                        tab.revealed_details = Some(open_tag_start);
                        tab.last_match = None;
                        tab.preferred_caret = None;
                        return;
                    }
                    let block_end = page.rows[page.caret.0].end();
                    if tab.selection.cursor < block_end {
                        tab.selection = Selection::at(block_end);
                        tab.last_match = None;
                        tab.preferred_caret = None;
                        self.record_motion();
                        return;
                    }
                }
                KeyCode::Left if !currently_open => {
                    let block_start = page.rows[page.caret.0].hit(0);
                    if tab.selection.cursor > block_start {
                        tab.selection = Selection::at(block_start);
                        tab.last_match = None;
                        tab.preferred_caret = None;
                        self.record_motion();
                        return;
                    }
                }
                _ => {}
            }
        }
        if !k.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(k.code, KeyCode::Enter | KeyCode::Tab | KeyCode::BackTab)
        {
            let smart = {
                let tab = &self.tabs[active];
                let tree = tab.document.tree();
                match k.code {
                    KeyCode::Enter if !k.modifiers.contains(KeyModifiers::SHIFT) => {
                        editing::smart_enter(&tab.document.text, tab.selection, tab.newline, tree)
                    }
                    KeyCode::Tab if !k.modifiers.contains(KeyModifiers::SHIFT) => {
                        editing::indent_list(&tab.document.text, tab.selection, false, tree)
                    }
                    KeyCode::BackTab => {
                        editing::indent_list(&tab.document.text, tab.selection, true, tree)
                    }
                    KeyCode::Tab if k.modifiers.contains(KeyModifiers::SHIFT) => {
                        editing::indent_list(&tab.document.text, tab.selection, true, tree)
                    }
                    _ => None,
                }
            };
            if let Some(op) = smart {
                self.apply_edit(op);
                return;
            }
        }
        let (action, vertical_step) = {
            let tab = &self.tabs[active];
            resolve_key_action(
                k.code,
                page,
                || tab.document.source(),
                tab.selection,
                tab.newline,
                k.modifiers,
            )
        };
        match action {
            Action::Ignore => {
                self.tabs[active].document.break_edit_group();
            }
            Action::Move(offset) => {
                let (row, x) = page.caret;
                let extend = k.modifiers.contains(KeyModifiers::SHIFT) && k.code != KeyCode::Esc;
                let target_end = match k.code {
                    KeyCode::Home => Some(offset),
                    KeyCode::End => Some(page.rows[row].hit_end(u16::MAX)),
                    KeyCode::Up | KeyCode::Down => match vertical_step {
                        Some(layout::VerticalStep::Row { row: target, .. }) => {
                            Some(page.rows[target].hit_end(x))
                        }
                        _ => None,
                    },
                    _ => None,
                };
                let resolved = if extend && let Some(end_offset) = target_end {
                    let anchor = self.tabs[active].selection.anchor;
                    Some(self.resolve_interior_selection((anchor, anchor), (offset, end_offset)))
                } else {
                    None
                };
                let tab = &mut self.tabs[active];
                let cursor = if let Some((anchor, cursor)) = resolved {
                    tab.selection.anchor = anchor;
                    tab.selection.cursor = cursor;
                    cursor
                } else {
                    tab.selection.move_to(offset, extend);
                    offset
                };
                tab.preferred_caret = match k.code {
                    KeyCode::Home => Some((row, 0)),
                    KeyCode::End => Some((row, u16::MAX)),
                    KeyCode::Up | KeyCode::Down => match vertical_step {
                        Some(layout::VerticalStep::Row { row: target, .. }) => Some((target, x)),
                        _ => None,
                    },
                    _ => None,
                }
                .map(|(i, col)| page.caret_hint(i, col, cursor));
                tab.last_match = None;
                self.record_motion();
            }
            Action::Replace(range, value) => {
                let tab = &mut self.tabs[active];
                let tab_id = tab.id;
                let changed = tab.document.text.byte_slice(range.clone()) != value.as_str();
                tab.preferred_caret = None;
                tab.last_match = None;
                if tab
                    .revealed_inline_image
                    .is_some_and(|start| range.start < start)
                {
                    tab.revealed_inline_image = None;
                }
                tab.adjust_details_after_edit(&range, value.len());
                update_stable_preview(
                    &mut tab.stable_image_preview,
                    &range,
                    &value,
                    &tab.document.text,
                );
                tab.selection = Selection::at(tab.document.replace(
                    tab.selection,
                    range.clone(),
                    &value,
                    typed_at,
                ));
                if changed {
                    self.history.adjust_after_edit(tab_id, &range, value.len());
                    self.record_edit();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;
    use std::time::Instant;

    use crate::document::Document;
    use crate::images::write_test_png;
    use crate::selection::Selection;
    use crate::tabs::Tab;
    use crate::terminal::event::KeyCode;
    use crate::terminal::event::KeyModifiers;

    #[test]
    fn block_image_reveals_source_above_image_on_click_and_keeps_preview_visible() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;
        use crate::terminal::event::MouseButton;
        use crate::terminal::event::MouseEvent;
        use crate::terminal::event::MouseEventKind;

        let dir = tempfile::tempdir().unwrap();
        let img_path = dir.path().join("diagram.png");
        write_test_png(&img_path, 200, 100, [40, 120, 200, 255]);

        let text = "Before\n\n![Arch](diagram.png)\n\nAfter";
        let doc_path = dir.path().join("note.md");
        let mut editor =
            crate::editor::Editor::new(vec![Tab::new(doc_path, Document::new(text.into()))], true);
        editor.images = crate::images::ImageStore::synchronous();

        let build = |ed: &mut crate::editor::Editor| {
            let view = crate::layout::View {
                width: 60,
                height: 20,
                kitty: true,
                explicit_width: true,
                prose: crate::layout::ProseMode::FullWidth,
            };
            let tab = &ed.tabs[0];
            let index = tab.document.tree();
            let window = view.window(&tab.document.text, index, tab.selection.cursor);
            let mut ctx = crate::layout::ImageContext {
                store: &mut ed.images,
                base_dir: tab.path.as_deref().and_then(std::path::Path::parent),
                cell: ed.cell,
                revealed_inline: tab.revealed_inline_image,
                stable_preview: tab.stable_image_preview.as_ref(),
                kitty_graphics: true,
                theme: crate::terminal::TerminalTheme::Dark,
            };
            let page = view.page_with_images(
                &window,
                index,
                tab.selection,
                Default::default(),
                Some(&mut ctx),
            );
            page.prepare_visible_images(&mut ed.images, 0, view.height);
            page.rows
                .into_iter()
                .map(|r| {
                    let line: String = r.glyphs.iter().map(|g| g.text).collect();
                    (line, r.block_image, r.preview_only)
                })
                .collect::<Vec<_>>()
        };

        // Collapsed state: 5 slice rows (100px / 20px) + 1 caption row, raw
        // source hidden.
        let collapsed = build(&mut editor);
        assert_eq!(collapsed[0].0, "Before");
        assert_eq!(collapsed[1].0, "");
        for slice in 0..5 {
            assert!(matches!(
                collapsed[2 + slice].1,
                Some(crate::layout::BlockImageRow::Slice {
                    image_id: Some(_),
                    slice_row,
                    total_rows: 5,
                    cols: 20,
                    ..
                }) if slice_row == slice as u16
            ));
            assert!(!collapsed[2 + slice].2);
        }
        assert!(matches!(
            &collapsed[7].1,
            Some(crate::layout::BlockImageRow::Label {
                text,
                kind: crate::layout::ImageLabelKind::Caption,
                ..
            }) if text == "Arch"
        ));
        assert_eq!(collapsed[8].0, "");
        assert_eq!(collapsed[9].0, "After");

        // MouseDown on image slice row 4 keeps layout stationary until MouseUp.
        let now = Instant::now();
        editor.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 5,
                row: 4,
                modifiers: KeyModifiers::NONE,
            }),
            60,
            21,
            now,
        );
        assert!(editor.tabs[0].selection.drag_reveal.is_some());
        let during_down = build(&mut editor);
        assert_eq!(during_down.len(), collapsed.len());

        // MouseUp completes the click: cursor moves to image start and source
        // reveals above image.
        editor.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column: 5,
                row: 4,
                modifiers: KeyModifiers::NONE,
            }),
            60,
            21,
            now,
        );
        let img_start = text.find("![Arch]").unwrap();
        assert_eq!(editor.tabs[0].selection, Selection::at(img_start));
        let revealed = build(&mut editor);
        assert_eq!(revealed[2].0, "![Arch](diagram.png)");
        assert!(!revealed[2].2);
        for slice in 0..5 {
            assert!(matches!(
                revealed[3 + slice].1,
                Some(crate::layout::BlockImageRow::Slice {
                    image_id: Some(_),
                    slice_row,
                    total_rows: 5,
                    ..
                }) if slice_row == slice as u16
            ));
            assert!(revealed[3 + slice].2);
        }
        assert!(revealed[8].2);

        // Down arrow skips all preview_only rows and lands on the blank line
        // below the image.
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)),
            60,
            21,
            now,
        );
        let after_blank = text.find("\n\nAfter").unwrap() + 1;
        assert_eq!(editor.tabs[0].selection, Selection::at(after_blank));

        // Up arrow returns cleanly to the image line and reveals it again.
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE)),
            60,
            21,
            now,
        );
        assert_eq!(editor.tabs[0].selection, Selection::at(img_start));
    }

    #[test]
    fn inline_image_hides_on_click_and_reappears_when_cursor_leaves() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;
        use crate::terminal::event::MouseButton;
        use crate::terminal::event::MouseEvent;
        use crate::terminal::event::MouseEventKind;

        let dir = tempfile::tempdir().unwrap();
        write_test_png(&dir.path().join("gear.png"), 40, 20, [200, 200, 50, 255]);
        let text = "Click ![gear](gear.png) now";
        let doc_path = dir.path().join("note.md");
        let mut editor =
            crate::editor::Editor::new(vec![Tab::new(doc_path, Document::new(text.into()))], true);
        editor.images = crate::images::ImageStore::synchronous();
        let now = Instant::now();

        let inspect = |ed: &mut crate::editor::Editor| {
            let view = crate::layout::View {
                width: 60,
                height: 10,
                kitty: true,
                explicit_width: true,
                prose: crate::layout::ProseMode::FullWidth,
            };
            let tab = &ed.tabs[0];
            let index = tab.document.tree();
            let window = view.window(&tab.document.text, index, tab.selection.cursor);
            let mut ctx = crate::layout::ImageContext {
                store: &mut ed.images,
                base_dir: tab.path.as_deref().and_then(std::path::Path::parent),
                cell: ed.cell,
                revealed_inline: tab.revealed_inline_image,
                stable_preview: tab.stable_image_preview.as_ref(),
                kitty_graphics: true,
                theme: crate::terminal::TerminalTheme::Dark,
            };
            let page = view.page_with_images(
                &window,
                index,
                tab.selection,
                Default::default(),
                Some(&mut ctx),
            );
            page.prepare_visible_images(&mut ed.images, 0, view.height);
            let line: String = page.rows[0].glyphs.iter().map(|g| g.text).collect();
            (line, page.rows[0].inline_images.clone())
        };

        // Collapsed inline image sits at x=6, 4 cols wide (40px / 10px), on 1
        // row.
        let (line, inlines) = inspect(&mut editor);
        assert_eq!(line, "Click  now");
        assert_eq!(inlines.len(), 1);
        assert_eq!(inlines[0].x, 6);
        assert_eq!(inlines[0].cols, 4);
        assert!(inlines[0].ready.is_some());

        // Click on the inline image at x=7: cursor lands at offset 6 and hides
        // the image.
        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
        ] {
            editor.send(
                Event::Mouse(MouseEvent {
                    kind,
                    column: 7,
                    row: 0,
                    modifiers: KeyModifiers::NONE,
                }),
                60,
                11,
                now,
            );
        }
        assert_eq!(editor.tabs[0].selection, Selection::at(6));
        assert_eq!(editor.tabs[0].revealed_inline_image, Some(6));
        let (revealed_line, revealed_inlines) = inspect(&mut editor);
        assert_eq!(revealed_line, text);
        assert!(revealed_inlines.is_empty());

        // Moving Left outside the image element restores the inline image.
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE)),
            60,
            11,
            now,
        );
        assert_eq!(editor.tabs[0].selection, Selection::at(5));
        let (restored_line, restored_inlines) = inspect(&mut editor);
        assert_eq!(restored_line, "Click  now");
        assert_eq!(restored_inlines.len(), 1);
    }

    #[test]
    fn double_click_on_image_selects_entire_element_and_html_img_works() {
        use crate::terminal::event::Event;
        use crate::terminal::event::MouseButton;
        use crate::terminal::event::MouseEvent;
        use crate::terminal::event::MouseEventKind;

        let dir = tempfile::tempdir().unwrap();
        write_test_png(&dir.path().join("logo.png"), 400, 200, [100, 150, 250, 255]);
        let text = "Top\n<img\n  src=\"logo.png\"\n  alt=\"Logo\"\n  width=\"100\"\n/>\nEnd";
        let doc_path = dir.path().join("note.md");
        let mut editor =
            crate::editor::Editor::new(vec![Tab::new(doc_path, Document::new(text.into()))], true);
        editor.images = crate::images::ImageStore::synchronous();
        let now = Instant::now();

        // Verify HTML width="100" scaled 400x200 proportionally to 100x50 -> 10
        // cols x 3 rows.
        let view = crate::layout::View {
            width: 60,
            height: 20,
            kitty: true,
            explicit_width: true,
            prose: crate::layout::ProseMode::FullWidth,
        };
        {
            let tab = &editor.tabs[0];
            let index = tab.document.tree();
            let window = view.window(&tab.document.text, index, 0);
            let mut ctx = crate::layout::ImageContext {
                store: &mut editor.images,
                base_dir: tab.path.as_deref().and_then(std::path::Path::parent),
                cell: editor.cell,
                revealed_inline: None,
                stable_preview: None,
                kitty_graphics: true,
                theme: crate::terminal::TerminalTheme::Dark,
            };
            let page = view.page_with_images(
                &window,
                index,
                tab.selection,
                Default::default(),
                Some(&mut ctx),
            );
            assert!(matches!(
                page.rows[1].block_image,
                Some(crate::layout::BlockImageRow::Slice {
                    cols: 10,
                    total_rows: 3,
                    ..
                })
            ));
        }

        // Double-click at cell (2, 1) selects the entire multi-line <img ... />
        // tag.
        for step in 0..2 {
            let t = now + Duration::from_millis(step * 100);
            for kind in [
                MouseEventKind::Down(MouseButton::Left),
                MouseEventKind::Up(MouseButton::Left),
            ] {
                editor.send(
                    Event::Mouse(MouseEvent {
                        kind,
                        column: 2,
                        row: 1,
                        modifiers: KeyModifiers::NONE,
                    }),
                    60,
                    21,
                    t,
                );
            }
        }
        let img_start = text.find("<img").unwrap();
        let img_end = text.find("/>").unwrap() + 2;
        assert_eq!(editor.tabs[0].selection.range(), img_start..img_end);
    }

    #[test]
    fn find_reveals_image_source_and_plain_remote_async_and_invalidation_work() {
        let dir = tempfile::tempdir().unwrap();
        let png = dir.path().join("photo.png");
        write_test_png(&png, 100, 60, [255, 0, 0, 255]);

        let text = "![My Photo](photo.png)\n![Web](https://example.com/a.png)\n```md\n![Code](photo.png)\n```\n| ![Cell](photo.png) |\n|---|\n# ![Head](photo.png)\nend";
        let mut cache = crate::markdown::SyntaxCache::default();

        // Find matching "Photo" reveals the block image's raw source even when
        // cursor is at EOF.
        let photo_start = text.find("Photo").unwrap();
        let photo_match = photo_start..photo_start + 5;
        let matches = [photo_match.clone()];
        let mut store = crate::images::ImageStore::synchronous();
        let mut ctx = crate::layout::ImageContext {
            store: &mut store,
            base_dir: Some(dir.path()),
            cell: crate::images::CellSize::default(),
            revealed_inline: None,
            stable_preview: None,
            kitty_graphics: true,
            theme: crate::terminal::TerminalTheme::Dark,
        };
        let found_page = crate::layout::layout_with_images(
            text,
            Selection::at(text.len()),
            crate::find::Highlights {
                matches: &matches,
                active: Some(&photo_match),
            },
            60,
            30,
            true,
            &mut cache,
            Some(&mut ctx),
        );
        let first_line: String = found_page.rows[0].glyphs.iter().map(|g| g.text).collect();
        assert_eq!(first_line, "![My Photo](photo.png)");
        // Preview image slices still appear right beneath the revealed find
        // match.
        assert!(matches!(
            found_page.rows[1].block_image,
            Some(crate::layout::BlockImageRow::Slice {
                image_id: Some(_),
                ..
            })
        ));

        // Plain mode degrades to styled badges with zero Kitty placements.
        let mut plain_ctx = crate::layout::ImageContext {
            store: &mut store,
            base_dir: Some(dir.path()),
            cell: crate::images::CellSize::default(),
            revealed_inline: None,
            stable_preview: None,
            kitty_graphics: false,
            theme: crate::terminal::TerminalTheme::Dark,
        };
        let plain = crate::layout::layout_with_images(
            text,
            Selection::at(text.len()),
            Default::default(),
            60,
            30,
            false,
            &mut cache,
            Some(&mut plain_ctx),
        );
        assert!(crate::render::collect_kitty_placements(&plain, 0, 30, 0).is_empty());
        assert!(matches!(
            &plain.rows[0].block_image,
            Some(crate::layout::BlockImageRow::Label {
                text,
                kind: crate::layout::ImageLabelKind::Plain,
                ..
            }) if text == "[Image: My Photo]"
        ));
        assert!(matches!(
            &plain.rows[1].block_image,
            Some(crate::layout::BlockImageRow::Label {
                text,
                kind: crate::layout::ImageLabelKind::Remote,
                ..
            }) if text == "[Remote image: Web]"
        ));
        // Fenced code, table cell, and heading keep raw image syntax intact.
        let raw_lines: Vec<String> = plain
            .rows
            .iter()
            .map(|r| r.glyphs.iter().map(|g| g.text).collect())
            .collect();
        assert!(raw_lines.iter().any(|l| l == "![Code](photo.png)"));
        assert!(raw_lines.iter().any(|l| l.contains("![Cell](photo.png)")));
        assert!(raw_lines.iter().any(|l| l.contains("![Head](photo.png)")));

        // Async ImageStore returns Loading with exact header-derived
        // dimensions, then Ready.
        let mut async_store = crate::images::ImageStore::default();
        let first = async_store.resolve(
            "photo.png",
            "Photo",
            Default::default(),
            crate::images::ImageMode::Block,
            Some(dir.path()),
            (60, 20),
            crate::images::CellSize::default(),
            true,
        );
        let (load_cols, load_rows) = match first {
            crate::images::ImageDisplay::Loading(l) => (l.cols, l.rows),
            other => panic!("expected Loading, got {other:?}"),
        };
        assert_eq!((load_cols, load_rows), (10, 3));
        assert!(async_store.has_pending());
        let deadline = Instant::now() + Duration::from_secs(5);
        while !async_store.poll_finished() {
            assert!(Instant::now() < deadline, "async decode timed out");
            std::thread::sleep(Duration::from_millis(5));
        }
        let ready1 = async_store.resolve(
            "photo.png",
            "Photo",
            Default::default(),
            crate::images::ImageMode::Block,
            Some(dir.path()),
            (60, 20),
            crate::images::CellSize::default(),
            true,
        );
        let id1 = match ready1 {
            crate::images::ImageDisplay::Ready(r) => {
                assert_eq!((r.cols, r.rows), (load_cols, load_rows));
                r.id
            }
            other => panic!("expected Ready, got {other:?}"),
        };

        // Modifying the file on disk invalidates the cache and produces a fresh
        // image ID on the next frame.
        write_test_png(&png, 120, 80, [0, 255, 0, 255]);
        async_store.begin_frame();
        let second = async_store.resolve(
            "photo.png",
            "Photo",
            Default::default(),
            crate::images::ImageMode::Block,
            Some(dir.path()),
            (60, 20),
            crate::images::CellSize::default(),
            true,
        );
        assert!(
            matches!(second, crate::images::ImageDisplay::Loading(l) if (l.cols, l.rows) == (12, 4))
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while !async_store.poll_finished() {
            assert!(Instant::now() < deadline, "async decode timed out");
            std::thread::sleep(Duration::from_millis(5));
        }
        let ready2 = async_store.resolve(
            "photo.png",
            "Photo",
            Default::default(),
            crate::images::ImageMode::Block,
            Some(dir.path()),
            (60, 20),
            crate::images::CellSize::default(),
            true,
        );
        match ready2 {
            crate::images::ImageDisplay::Ready(r) => {
                assert_ne!(r.id, id1);
                assert_eq!((r.cols, r.rows), (12, 4));
            }
            other => panic!("expected Ready after update, got {other:?}"),
        }
    }

    #[test]
    fn dragging_across_collapsed_image_selects_it_without_jumping() {
        use crate::terminal::event::Event;
        use crate::terminal::event::MouseButton;
        use crate::terminal::event::MouseEvent;
        use crate::terminal::event::MouseEventKind;

        let dir = tempfile::tempdir().unwrap();
        write_test_png(&dir.path().join("box.png"), 100, 60, [50, 60, 70, 255]);
        let text = "Start\n![Box](box.png)\nEnd";
        let doc_path = dir.path().join("note.md");
        let mut editor =
            crate::editor::Editor::new(vec![Tab::new(doc_path, Document::new(text.into()))], true);
        editor.images = crate::images::ImageStore::synchronous();
        let now = Instant::now();

        // Row 0 = "Start", Rows 1..=3 = 3 image slices, Row 4 = caption, Row 5
        // = "End".
        editor.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 0,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
            40,
            10,
            now,
        );
        editor.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Drag(MouseButton::Left),
                column: 2,
                row: 5,
                modifiers: KeyModifiers::NONE,
            }),
            40,
            10,
            now,
        );
        editor.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column: 2,
                row: 5,
                modifiers: KeyModifiers::NONE,
            }),
            40,
            10,
            now,
        );
        let end_offset = text.find("End").unwrap() + 2;
        assert_eq!(editor.tabs[0].selection.range(), 0..end_offset);

        // Render body into a screen buffer and confirm selection highlight on
        // image and caption.
        let view = crate::layout::View {
            width: 40,
            height: 9,
            kitty: true,
            explicit_width: true,
            prose: crate::layout::ProseMode::FullWidth,
        };
        let tab = &editor.tabs[0];
        let index = tab.document.tree();
        let window = view.window(&tab.document.text, index, tab.selection.cursor);
        let mut ctx = crate::layout::ImageContext {
            store: &mut editor.images,
            base_dir: tab.path.as_deref().and_then(std::path::Path::parent),
            cell: editor.cell,
            revealed_inline: None,
            stable_preview: None,
            kitty_graphics: true,
            theme: crate::terminal::TerminalTheme::Dark,
        };
        let page = view.page_with_images(
            &window,
            index,
            tab.selection,
            Default::default(),
            Some(&mut ctx),
        );
        let mut buf = crate::render::Screen::new(40, 10);
        let bar = crate::render::TabBar::default();
        crate::render::body(
            &mut buf,
            &page,
            0,
            9,
            &crate::render::Footer::Status(""),
            &bar,
        );
        assert_eq!(
            buf[(10, 1)].style.get_bg_color(),
            Some(crate::style::AnsiColor::Blue.into())
        );
        assert_eq!(
            buf[(0, 4)].style.get_bg_color(),
            Some(crate::style::AnsiColor::Blue.into())
        );
    }

    #[test]
    fn double_click_on_image_snaps_trailing_combining_mark_to_grapheme_boundary() {
        use crate::terminal::event::Event;
        use crate::terminal::event::MouseButton;
        use crate::terminal::event::MouseEvent;
        use crate::terminal::event::MouseEventKind;

        let text = "![a](b.png)\u{0301} next";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("note.md".into(), Document::new(text.into()))],
            false,
        );
        let now = Instant::now();
        for step in 0..2 {
            let t = now + Duration::from_millis(step * 100);
            for kind in [
                MouseEventKind::Down(MouseButton::Left),
                MouseEventKind::Up(MouseButton::Left),
            ] {
                editor.send(
                    Event::Mouse(MouseEvent {
                        kind,
                        column: 1,
                        row: 0,
                        modifiers: KeyModifiers::NONE,
                    }),
                    60,
                    10,
                    t,
                );
            }
        }
        let expected_end = "![a](b.png)\u{0301}".len();
        assert_eq!(editor.tabs[0].selection.range(), 0..expected_end);
    }

    #[test]
    fn clicking_scrolled_block_image_keeps_viewport_stationary_until_release() {
        use crate::terminal::event::Event;
        use crate::terminal::event::MouseButton;
        use crate::terminal::event::MouseEvent;
        use crate::terminal::event::MouseEventKind;

        let dir = tempfile::tempdir().unwrap();
        let img = image::RgbaImage::from_pixel(200, 160, image::Rgba([20, 40, 80, 255]));
        img.save(dir.path().join("tall.png")).unwrap();

        let text = "![Tall](tall.png)\n\na\nb\nc\nd\ne\nf\n".to_string();
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new(dir.path().join("note.md"), Document::new(text))],
            true,
        );
        editor.images = crate::images::ImageStore::synchronous();
        // Cursor is at offset 0, so the standalone image source is revealed at
        // row 0 with preview slices below it. Scroll down so the source row is
        // above the viewport while preview slices remain visible.
        let now = Instant::now();
        editor.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: 0,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
            60,
            7,
            now,
        );
        let scrolled_top = editor.tabs[0].top;
        assert_ne!(scrolled_top, crate::layout::Anchor::default());
        assert!(!editor.follow);

        // Press MouseDown on a visible slice row at column 5 (which would hit
        // byte 5 of `![Tall](tall.png)` if the viewport jumped back to row 0).
        editor.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 5,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
            60,
            7,
            now,
        );
        assert!(editor.tabs[0].selection.drag_reveal.is_some());
        assert!(!editor.follow);
        assert_eq!(editor.tabs[0].top, scrolled_top);

        // Releasing at the same cell must resolve against the stationary slice
        // row (placing cursor cleanly at 0 with empty selection) instead of
        // selecting source bytes 0..5.
        editor.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column: 5,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
            60,
            7,
            now,
        );
        assert_eq!(editor.tabs[0].selection, Selection::at(0));
        assert!(editor.follow);
    }

    #[test]
    fn dragging_from_revealed_image_source_into_preview_selects_forward() {
        use crate::terminal::event::Event;
        use crate::terminal::event::MouseButton;
        use crate::terminal::event::MouseEvent;
        use crate::terminal::event::MouseEventKind;

        let dir = tempfile::tempdir().unwrap();
        let img = image::RgbaImage::from_pixel(120, 80, image::Rgba([20, 90, 160, 255]));
        img.save(dir.path().join("diagram.png")).unwrap();

        let source = "![Arch](diagram.png)\n\nAfter".to_string();
        let source_end = "![Arch](diagram.png)".len();
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new(dir.path().join("note.md"), Document::new(source))],
            true,
        );
        editor.images = crate::images::ImageStore::synchronous();
        // Cursor at 0 reveals the editable source on row 0 with preview slices
        // below on rows 1..=4.
        let now = Instant::now();
        editor.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 5,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
            60,
            15,
            now,
        );
        editor.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Drag(MouseButton::Left),
                column: 3,
                row: 2,
                modifiers: KeyModifiers::NONE,
            }),
            60,
            15,
            now,
        );
        assert_eq!(editor.tabs[0].selection.anchor, 5);
        assert_eq!(editor.tabs[0].selection.cursor, source_end);

        editor.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column: 3,
                row: 2,
                modifiers: KeyModifiers::NONE,
            }),
            60,
            15,
            now,
        );
        assert_eq!(editor.tabs[0].selection.range(), 5..source_end);

        // A plain click on the revealed preview slice still places the cursor
        // at 0.
        let later = now + Duration::from_secs(1);
        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
        ] {
            editor.send(
                Event::Mouse(MouseEvent {
                    kind,
                    column: 3,
                    row: 2,
                    modifiers: KeyModifiers::NONE,
                }),
                60,
                15,
                later,
            );
        }
        assert_eq!(editor.tabs[0].selection, Selection::at(0));
    }

    #[test]
    fn double_clicking_revealed_image_source_selects_word_instead_of_whole_element() {
        use crate::terminal::event::Event;
        use crate::terminal::event::MouseButton;
        use crate::terminal::event::MouseEvent;
        use crate::terminal::event::MouseEventKind;

        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("directory");
        std::fs::create_dir_all(&sub).unwrap();
        image::RgbaImage::from_pixel(40, 20, image::Rgba([40, 120, 200, 255]))
            .save(sub.join("file.png"))
            .unwrap();

        // 1. Revealed block image: double-clicking `directory` in the source
        //    row must select only `directory`, while double-clicking the
        //    preview row below must still select the entire image element.
        let block_src = "![name](directory/file.png)\n";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new(
                dir.path().join("note.md"),
                Document::new(block_src.into()),
            )],
            true,
        );
        editor.images = crate::images::ImageStore::synchronous();
        editor.tabs[0].selection = Selection::at(0);
        let now = Instant::now();
        let dir_col = block_src.find("directory").unwrap() as u16 + 2;
        for step in 0..2 {
            let t = now + Duration::from_millis(step * 40);
            editor.send(
                Event::Mouse(MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Left),
                    column: dir_col,
                    row: 0,
                    modifiers: KeyModifiers::NONE,
                }),
                80,
                10,
                t,
            );
            editor.send(
                Event::Mouse(MouseEvent {
                    kind: MouseEventKind::Up(MouseButton::Left),
                    column: dir_col,
                    row: 0,
                    modifiers: KeyModifiers::NONE,
                }),
                80,
                10,
                t + Duration::from_millis(10),
            );
        }
        let dir_start = block_src.find("directory").unwrap();
        assert_eq!(
            editor.tabs[0].selection.range(),
            dir_start..dir_start + "directory".len(),
            "double-click in revealed block image source should select only the word"
        );

        // Double-clicking the rendered preview row (row 1, below revealed
        // source) selects the whole image element.
        let t_preview = now + Duration::from_secs(1);
        for step in 0..2 {
            let t = t_preview + Duration::from_millis(step * 40);
            editor.send(
                Event::Mouse(MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Left),
                    column: 1,
                    row: 1,
                    modifiers: KeyModifiers::NONE,
                }),
                80,
                10,
                t,
            );
            editor.send(
                Event::Mouse(MouseEvent {
                    kind: MouseEventKind::Up(MouseButton::Left),
                    column: 1,
                    row: 1,
                    modifiers: KeyModifiers::NONE,
                }),
                80,
                10,
                t + Duration::from_millis(10),
            );
        }
        assert_eq!(
            editor.tabs[0].selection.range(),
            0.."![name](directory/file.png)".len(),
            "double-click on block preview row should select the whole image element"
        );

        // 2. Inline image: double-clicking a word in already-revealed inline
        //    source selects only that word, while double-clicking a collapsed
        //    inline image still selects the whole element.
        let inline_src = "See ![name](directory/file.png) here";
        let img_start = inline_src.find("![").unwrap();
        let img_end = inline_src.find(')').unwrap() + 1;
        let mut inline_ed = crate::editor::Editor::new(
            vec![Tab::new(
                dir.path().join("inline.md"),
                Document::new(inline_src.into()),
            )],
            true,
        );
        inline_ed.images = crate::images::ImageStore::synchronous();
        inline_ed.tabs[0].selection = Selection::at(0);

        // Double-click collapsed inline image at column `img_start` -> whole
        // element.
        for step in 0..2 {
            let t = now + Duration::from_millis(step * 40);
            inline_ed.send(
                Event::Mouse(MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Left),
                    column: img_start as u16,
                    row: 0,
                    modifiers: KeyModifiers::NONE,
                }),
                80,
                10,
                t,
            );
            inline_ed.send(
                Event::Mouse(MouseEvent {
                    kind: MouseEventKind::Up(MouseButton::Left),
                    column: img_start as u16,
                    row: 0,
                    modifiers: KeyModifiers::NONE,
                }),
                80,
                10,
                t + Duration::from_millis(10),
            );
        }
        assert_eq!(
            inline_ed.tabs[0].selection.range(),
            img_start..img_end,
            "double-click on collapsed inline image should select the whole element"
        );

        // Now the inline image is revealed; double-clicking `directory` must
        // select only `directory`.
        let inline_dir_start = inline_src.find("directory").unwrap();
        let t_word = now + Duration::from_secs(1);
        for step in 0..2 {
            let t = t_word + Duration::from_millis(step * 40);
            inline_ed.send(
                Event::Mouse(MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Left),
                    column: (inline_dir_start + 2) as u16,
                    row: 0,
                    modifiers: KeyModifiers::NONE,
                }),
                80,
                10,
                t,
            );
            inline_ed.send(
                Event::Mouse(MouseEvent {
                    kind: MouseEventKind::Up(MouseButton::Left),
                    column: (inline_dir_start + 2) as u16,
                    row: 0,
                    modifiers: KeyModifiers::NONE,
                }),
                80,
                10,
                t + Duration::from_millis(10),
            );
        }
        assert_eq!(
            inline_ed.tabs[0].selection.range(),
            inline_dir_start..inline_dir_start + "directory".len(),
            "double-click in revealed inline image source should select only the word"
        );
    }

    #[test]
    fn unedited_failed_decode_shows_error_fallback_and_combining_mark_search_reveals_inline_image()
    {
        let dir = tempfile::tempdir().unwrap();

        // 1. A truncated PNG with valid IHDR (100x200 -> 10 loading rows)
        //    starts as Pending while cursor sits on line 0; once the unedited
        //    initial decode fails, the editor must show the compact error
        //    fallback instead of retaining 10 empty loading rows.
        crate::images::write_truncated_test_png(&dir.path().join("trunc.png"), 100, 200);

        let mut editor = crate::editor::Editor::new(
            vec![Tab::new(
                dir.path().join("note.md"),
                Document::new("![Broken](trunc.png)\nnext".into()),
            )],
            true,
        );
        let view = crate::layout::View {
            width: 60,
            height: 20,
            kitty: true,
            explicit_width: true,
            prose: crate::layout::ProseMode::FullWidth,
        };
        // Frame 1: async decode queued -> establishes Pending
        // stable_image_preview.
        {
            let tab = &mut editor.tabs[0];
            let index = tab.document.tree();
            let win = view.window_with_stable(
                &tab.document.text,
                index,
                tab.selection.cursor,
                tab.stable_image_preview.as_ref(),
            );
            let mut ctx = crate::layout::ImageContext {
                store: &mut editor.images,
                base_dir: Some(dir.path()),
                cell: editor.cell,
                revealed_inline: None,
                stable_preview: tab.stable_image_preview.as_ref(),
                kitty_graphics: true,
                theme: crate::terminal::TerminalTheme::Dark,
            };
            let page = view.page_with_images(
                &win,
                index,
                tab.selection,
                Default::default(),
                Some(&mut ctx),
            );
            page.prepare_visible_images(&mut editor.images, 0, view.height);
            tab.stable_image_preview = page.active_block_preview.clone();
            assert!(tab.stable_image_preview.is_some());
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while !editor.images.poll_finished() {
            assert!(Instant::now() < deadline, "async failed decode timed out");
            std::thread::sleep(Duration::from_millis(5));
        }
        // Frame 2: without editing the path, the failed decode collapses to the
        // error fallback label (no empty loading slices retained).
        {
            let tab = &mut editor.tabs[0];
            let index = tab.document.tree();
            let win = view.window_with_stable(
                &tab.document.text,
                index,
                tab.selection.cursor,
                tab.stable_image_preview.as_ref(),
            );
            let mut ctx = crate::layout::ImageContext {
                store: &mut editor.images,
                base_dir: Some(dir.path()),
                cell: editor.cell,
                revealed_inline: None,
                stable_preview: tab.stable_image_preview.as_ref(),
                kitty_graphics: true,
                theme: crate::terminal::TerminalTheme::Dark,
            };
            let page = view.page_with_images(
                &win,
                index,
                tab.selection,
                Default::default(),
                Some(&mut ctx),
            );
            assert!(
                !page.rows.iter().any(|r| matches!(
                    r.block_image,
                    Some(crate::layout::BlockImageRow::Slice { .. })
                )),
                "unedited image whose initial decode failed must not retain empty loading slices"
            );
            assert!(page.rows.iter().any(|r| matches!(
                r.block_image,
                Some(crate::layout::BlockImageRow::Label {
                    kind: crate::layout::ImageLabelKind::Error,
                    ..
                })
            )));
        }

        // 2. Searching for a combining mark immediately following an inline
        //    image (`![a](ok.png)\u{0301}`) reveals the inline image so the
        //    match inside that final grapheme is visible.
        write_test_png(&dir.path().join("ok.png"), 20, 20, [10, 120, 200, 255]);
        let inline_src = "See ![a](ok.png)\u{0301} end";
        let mark_start = inline_src.find('\u{0301}').unwrap();
        let mark_range = mark_start..mark_start + '\u{0301}'.len_utf8();
        let mut store = crate::images::ImageStore::synchronous();
        let mut cache = crate::markdown::SyntaxCache::default();
        let mut ctx = crate::layout::ImageContext {
            store: &mut store,
            base_dir: Some(dir.path()),
            cell: crate::images::CellSize::default(),
            revealed_inline: None,
            stable_preview: None,
            kitty_graphics: true,
            theme: crate::terminal::TerminalTheme::Dark,
        };
        let page = crate::layout::layout_with_images(
            inline_src,
            Selection::at(0),
            crate::find::Highlights {
                matches: std::slice::from_ref(&mark_range),
                active: Some(&mark_range),
            },
            80,
            10,
            true,
            &mut cache,
            Some(&mut ctx),
        );
        assert!(
            page.rows[0].inline_images.is_empty(),
            "active match in trailing combining mark must reveal the inline image"
        );
        let rendered: String = page.rows[0].glyphs.iter().map(|g| g.text).collect();
        assert!(rendered.contains("![a](ok.png)"));
    }

    #[test]
    fn double_clicking_image_preserves_selection_across_reveal_reflow() {
        use crate::terminal::event::Event;
        use crate::terminal::event::MouseButton;
        use crate::terminal::event::MouseEvent;
        use crate::terminal::event::MouseEventKind;

        // Double-clicking an image preserves its selection even when revealing
        // the image on the first click reflows the page so the original cell no
        // longer has a fresh row hit on the second click (e.g., two consecutive
        // images followed by a scaled H1 in a 32x9 terminal where the revealed
        // source wraps onto 3 rows).
        let dir = tempfile::tempdir().unwrap();
        write_test_png(&dir.path().join("demo.png"), 40, 40, [40, 120, 200, 255]);
        let reflow_note = dir.path().join("reflow_dbl.md");
        let first_img = "![first image with long wrapped description](demo.png)";
        let reflow_src = format!("{first_img}\n![second](demo.png)\n# Heading\n");
        let mut reflow_tab = Tab::new(reflow_note, Document::new(reflow_src.clone()));
        reflow_tab.selection = Selection::at(reflow_src.len());
        let mut reflow_ed = crate::editor::Editor::new(vec![reflow_tab], true);
        reflow_ed.images = crate::images::ImageStore::synchronous();
        reflow_ed.follow = false;

        let now = Instant::now();
        // Click on the first image's rendered slice at (0, 1) twice within 400
        // ms.
        let click_cell = (0u16, 1u16);
        for step in 0..2 {
            let t = now + Duration::from_millis(step * 100);
            reflow_ed.send(
                Event::Mouse(MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Left),
                    column: click_cell.0,
                    row: click_cell.1,
                    modifiers: KeyModifiers::NONE,
                }),
                32,
                9,
                t,
            );
            reflow_ed.send(
                Event::Mouse(MouseEvent {
                    kind: MouseEventKind::Up(MouseButton::Left),
                    column: click_cell.0,
                    row: click_cell.1,
                    modifiers: KeyModifiers::NONE,
                }),
                32,
                9,
                t,
            );
        }
        assert_eq!(
            reflow_ed.tabs[0].selection.range(),
            0..first_img.len(),
            "double-clicking an image must select its full source range even if reveal reflow \
             leaves the cell without a hit"
        );

        // Also directly verify Selection::mouse_with_targets when hit == None
        // on the second click at the same cell.
        let mut sel = Selection::at(0);
        let mut clicks = crate::selection::Clicks::default();
        let sample = "![alt](demo.png) after";
        let down = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 2,
            row: 3,
            modifiers: KeyModifiers::NONE,
        };
        let up = MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            ..down
        };
        assert_eq!(
            sel.mouse_with_targets(
                down,
                Some((0, 0)),
                crate::selection::ClickTargets {
                    image_range: Some(0..16),
                    ..Default::default()
                },
                sample,
                &mut clicks,
                now
            ),
            Some(0)
        );
        assert_eq!(
            sel.mouse_with_targets(
                up,
                Some((0, 0)),
                crate::selection::ClickTargets {
                    image_range: Some(0..16),
                    ..Default::default()
                },
                sample,
                &mut clicks,
                now
            ),
            Some(0)
        );
        // Second click at the exact same cell, now with hit == None after
        // reflow.
        let _ = sel.mouse_with_targets(
            down,
            None,
            crate::selection::ClickTargets::default(),
            sample,
            &mut clicks,
            now + Duration::from_millis(100),
        );
        assert_eq!(sel.range(), 0..16);
    }

    #[test]
    fn editor_dispatch_handles_find_mouse_tabs_and_passthrough_prompts() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;
        use crate::terminal::event::MouseButton;
        use crate::terminal::event::MouseEvent;
        use crate::terminal::event::MouseEventKind;

        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("first.md");
        let second = dir.path().join("second.md");
        let body_one = format!("alpha\n{}alpha\n", "line\n".repeat(20));
        let body_two = "second alpha".to_string();
        std::fs::write(&first, &body_one).unwrap();
        std::fs::write(&second, &body_two).unwrap();

        let mut editor = crate::editor::Editor::new(
            vec![
                Tab::new(first.clone(), Document::new(body_one)),
                Tab::new(second.clone(), Document::new(body_two)),
            ],
            false,
        );
        let now = Instant::now();

        // Open Find and search "alpha".
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL)),
            40,
            8,
            now,
        );
        editor.send(Event::Paste("alpha".into()), 40, 8, now);
        assert!(editor.find.is_open());
        assert_eq!(editor.tabs[0].selection.range(), 0..5);

        // Clicking on the Find bar (row 7) keeps Find open.
        editor.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 10,
                row: 7,
                modifiers: KeyModifiers::NONE,
            }),
            40,
            8,
            now,
        );
        assert!(editor.find.is_open());

        // Drag/Up in the document without a prior document Down keeps Find
        // open.
        editor.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Drag(MouseButton::Left),
                column: 2,
                row: 2,
                modifiers: KeyModifiers::NONE,
            }),
            40,
            8,
            now,
        );
        assert!(editor.find.is_open());

        // Mouse wheel scrolling (even over the bottom Find bar) scrolls without
        // closing Find.
        editor.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: 10,
                row: 7,
                modifiers: KeyModifiers::NONE,
            }),
            40,
            8,
            now,
        );
        assert!(editor.find.is_open());
        assert!(!editor.follow);
        assert!(editor.tabs[0].top.offset > 0);

        // Clicking the second tab in the tab bar switches tabs and searches the
        // new tab.
        editor.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 12,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
            40,
            8,
            now,
        );
        assert!(editor.find.is_open());
        assert_eq!(editor.active, 1);
        assert_eq!(editor.tabs[1].selection.range(), 7..12);

        // Clicking inside the document closes Find and places the cursor.
        editor.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 2,
                row: 1,
                modifiers: KeyModifiers::NONE,
            }),
            40,
            8,
            now,
        );
        assert!(!editor.find.is_open());
        assert_eq!(editor.tabs[1].selection.cursor, 2);

        // Make tab 1 dirty and modify it on disk to test Ctrl-S conflict,
        // Ctrl-W, and Ctrl-Q passing through cleanly while Find is open.
        editor.tabs[1]
            .document
            .replace(Selection::at(0), 0..0, "edit ", None);
        std::fs::write(&second, "external change").unwrap();

        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL)),
            40,
            8,
            now,
        );
        assert!(editor.find.is_open());
        let quit = editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL)),
            40,
            8,
            now,
        );
        assert!(!quit);
        assert!(!editor.find.is_open());
        assert!(editor.has_conflict());
        assert!(editor.status().contains("Ctrl-O to overwrite"));

        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL)),
            40,
            8,
            now,
        );
        let quit = editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL)),
            40,
            8,
            now,
        );
        assert!(!quit);
        assert!(!editor.find.is_open());
        assert_eq!(editor.confirm(), Some(super::ConfirmAction::CloseTab));
        assert!(editor.status().contains("Press Ctrl-W again"));

        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL)),
            40,
            8,
            now,
        );
        let quit = editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL)),
            40,
            8,
            now,
        );
        assert!(!quit);
        assert!(!editor.find.is_open());
        assert_eq!(editor.confirm(), Some(super::ConfirmAction::QuitAll));
        assert!(editor.status().contains("Press Ctrl-Q again"));
    }

    #[test]
    fn shift_click_escape_sequences_and_alt_click_link_editing() {
        use crate::terminal::event::Event;
        use crate::terminal::event::MouseButton;
        use crate::terminal::event::MouseEvent;
        use crate::terminal::event::MouseEventKind;

        assert_eq!(crate::terminal::ENABLE_SHIFT_CLICK, "\x1b[>1s");
        assert_eq!(crate::terminal::DISABLE_SHIFT_CLICK, "\x1b[>0s");

        let text = "[target](#heading)\n\n# Heading\n";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("note.md".into(), Document::new(text.into()))],
            false,
        );
        let now = Instant::now();
        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
        ] {
            editor.send(
                Event::Mouse(MouseEvent {
                    kind,
                    column: 2,
                    row: 0,
                    modifiers: KeyModifiers::ALT,
                }),
                40,
                10,
                now,
            );
        }
        assert_eq!(editor.tabs[0].selection, Selection::at(3));
    }

    #[test]
    fn ctrl_c_and_ctrl_v_copy_and_paste_without_quitting() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let mut editor = crate::editor::Editor::new(
            vec![Tab::new(
                "note.md".into(),
                Document::new("**bold** text\r\nsecond".into()),
            )],
            false,
        );
        let now = Instant::now();

        // Ctrl-C with no selection does not quit and does not overwrite
        // clipboard.
        assert!(!editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            40,
            10,
            now,
        ));

        // Select all and copy raw Markdown source.
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL)),
            40,
            10,
            now,
        );
        assert!(!editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            40,
            10,
            now,
        ));
        assert_eq!(editor.status(), " Copied");
        assert_eq!(editor.tabs[0].selection.range(), 0..21);

        // Move to end and paste with Ctrl-V; line endings match the tab.
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::End, KeyModifiers::CONTROL)),
            40,
            10,
            now,
        );
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            40,
            10,
            now,
        );
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('v'), KeyModifiers::CONTROL)),
            40,
            10,
            now,
        );
        assert_eq!(
            editor.tabs[0].document.source(),
            "**bold** text\r\nsecond\r\n**bold** text\r\nsecond"
        );

        // Undo reverses the paste in one step.
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('z'), KeyModifiers::CONTROL)),
            40,
            10,
            now,
        );
        assert_eq!(
            editor.tabs[0].document.source(),
            "**bold** text\r\nsecond\r\n"
        );

        // Ctrl-C and Ctrl-V also work inside the Find bar without closing it.
        editor.tabs[0].selection = Selection {
            anchor: 2,
            cursor: 6,
            drag_reveal: None,
        };
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL)),
            40,
            10,
            now,
        );
        assert!(editor.find.is_open());
        assert_eq!(editor.find.view().query, "bold");
        assert!(!editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            40,
            10,
            now,
        ));
        assert!(editor.find.is_open());
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::End, KeyModifiers::NONE)),
            40,
            10,
            now,
        );
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('v'), KeyModifiers::CONTROL)),
            40,
            10,
            now,
        );
        assert_eq!(editor.find.view().query, "boldbold");
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            40,
            10,
            now,
        );

        // Ctrl-C and Ctrl-V also work inside the Save As prompt.
        let mut stdin_editor = crate::editor::Editor::new(
            vec![Tab::from_stdin(Document::from_stdin("hello".into()))],
            false,
        );
        stdin_editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL)),
            40,
            10,
            now,
        );
        assert!(stdin_editor.save_as.is_open());
        assert!(!stdin_editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            40,
            10,
            now,
        ));
        assert!(stdin_editor.save_as.is_open());
        stdin_editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL)),
            40,
            10,
            now,
        );
        assert_eq!(stdin_editor.save_as.view().path, "");
        stdin_editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('v'), KeyModifiers::CONTROL)),
            40,
            10,
            now,
        );
        assert_eq!(stdin_editor.save_as.view().path, "untitled.md");
    }

    #[test]
    fn formatting_shortcuts_toggle_inline_styles_links_and_headings() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let mut editor = crate::editor::Editor::new(
            vec![Tab::new(
                "fmt.md".into(),
                Document::new("hello world".into()),
            )],
            false,
        );
        let now = Instant::now();

        // Select "hello" and toggle bold with Ctrl-B, then italic inside bold
        // with Ctrl-I, then unwrap italic and bold.
        editor.tabs[0].selection = Selection {
            anchor: 0,
            cursor: 5,
            drag_reveal: None,
        };
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL)),
            60,
            10,
            now,
        );
        assert_eq!(editor.tabs[0].document.source(), "**hello** world");
        assert_eq!(editor.tabs[0].selection.range(), 2..7);

        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('i'), KeyModifiers::CONTROL)),
            60,
            10,
            now,
        );
        assert_eq!(editor.tabs[0].document.source(), "***hello*** world");
        assert_eq!(editor.tabs[0].selection.range(), 3..8);

        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('i'), KeyModifiers::CONTROL)),
            60,
            10,
            now,
        );
        assert_eq!(editor.tabs[0].document.source(), "**hello** world");

        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL)),
            60,
            10,
            now,
        );
        assert_eq!(editor.tabs[0].document.source(), "hello world");

        // Ctrl-E wraps selection in inline code, and with empty cursor inserts
        // and removes ``.
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::CONTROL)),
            60,
            10,
            now,
        );
        assert_eq!(editor.tabs[0].document.source(), "`hello` world");

        editor.tabs[0].selection = Selection::at(editor.tabs[0].document.source().len());
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL)),
            60,
            10,
            now,
        );
        assert_eq!(editor.tabs[0].document.source(), "`hello` world****");
        assert_eq!(editor.tabs[0].selection, Selection::at(15));
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL)),
            60,
            10,
            now,
        );
        assert_eq!(editor.tabs[0].document.source(), "`hello` world");

        // Ctrl-K wraps selected text as a link and selects "url", and wraps a URL into [](url).
        editor.tabs[0].selection = Selection {
            anchor: 8,
            cursor: 13,
            drag_reveal: None,
        };
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL)),
            60,
            10,
            now,
        );
        assert_eq!(editor.tabs[0].document.source(), "`hello` [world](url)");
        let url_range = editor.tabs[0].selection.range();
        assert_eq!(&editor.tabs[0].document.source()[url_range], "url");

        // Ctrl-2 sets heading level 2, Ctrl-3 changes to level 3, Ctrl-3 again
        // removes heading.
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('2'), KeyModifiers::CONTROL)),
            60,
            10,
            now,
        );
        assert_eq!(editor.tabs[0].document.source(), "## `hello` [world](url)");
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('3'), KeyModifiers::CONTROL)),
            60,
            10,
            now,
        );
        assert_eq!(editor.tabs[0].document.source(), "### `hello` [world](url)");
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('3'), KeyModifiers::CONTROL)),
            60,
            10,
            now,
        );
        assert_eq!(editor.tabs[0].document.source(), "`hello` [world](url)");
    }

    #[test]
    fn fallback_save_as_and_alt_heading_shortcuts_work() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 7. Fallback Save As (F12 and Alt-S) and Alt-1..6 headings work.
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("fb.md".into(), Document::new("Title".into()))],
            false,
        );
        press(&mut editor, KeyCode::Char('1'), KeyModifiers::ALT);
        assert_eq!(editor.tabs[0].document.source(), "# Title");
        press(&mut editor, KeyCode::F(12), KeyModifiers::NONE);
        assert!(editor.save_as.is_open());
        press(&mut editor, KeyCode::Esc, KeyModifiers::NONE);
        assert!(!editor.save_as.is_open());
        press(&mut editor, KeyCode::Char('s'), KeyModifiers::ALT);
        assert!(editor.save_as.is_open());
    }

    #[test]
    fn save_as_fallback_keys_pass_through_prompts() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 11. Save As fallback keys (Alt-S and F12) pass through Find, Replace,
        //     and Open.
        for open_key in ['f', 'h', 'o'] {
            for (code, mods) in [
                (KeyCode::Char('s'), KeyModifiers::ALT),
                (KeyCode::F(12), KeyModifiers::NONE),
            ] {
                let mut editor = crate::editor::Editor::new(
                    vec![Tab::new("p.md".into(), Document::new("hello".into()))],
                    false,
                );
                press(&mut editor, KeyCode::Char(open_key), KeyModifiers::CONTROL);
                press(&mut editor, code, mods);
                assert!(editor.save_as.is_open(), "open={open_key} key={code:?}");
                assert_eq!(
                    editor.save_as.view().mode,
                    crate::save_as::PromptMode::SaveAs
                );
                assert!(!editor.find.is_open());
            }
        }
    }

    #[test]
    fn ordinary_enter_and_tab_keep_large_note_source_lazy() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 2. Ordinary Enter and Tab in a large note do not materialize
        //    Document::source.
        let side = "A **paragraph** with some text.\n\n".repeat(2000);
        let large = format!("{side}plain line\n\n{side}");
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("big.md".into(), Document::new(large))],
            false,
        );
        let pos = side.len() + 5;
        editor.tabs[0].selection = Selection::at(pos);
        // Warm incremental preview, then trigger one edit to clear
        // Document::source.
        press(&mut editor, KeyCode::Char('x'), KeyModifiers::NONE);
        assert!(editor.tabs[0].document.source.get().is_none());
        press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
        assert!(editor.tabs[0].document.source.get().is_none());
        press(&mut editor, KeyCode::Tab, KeyModifiers::NONE);
        assert!(editor.tabs[0].document.source.get().is_none());
    }

    #[test]
    fn f1_help_pane_scrolls_blocks_edits_preserves_prompts_and_handles_ctrl_q() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;
        use crate::terminal::event::MouseButton;
        use crate::terminal::event::MouseEvent;
        use crate::terminal::event::MouseEventKind;

        let now = Instant::now();
        let body = (0..30)
            .map(|i| format!("Line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut editor = crate::editor::Editor::new(
            vec![
                Tab::new("first.md".into(), Document::new(body.clone())),
                Tab::new("second.md".into(), Document::new("second".into())),
            ],
            false,
        );
        assert!(editor.status().contains("F1 Help"));

        // Manually scroll the document so follow is false, then open help.
        editor.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: 0,
                row: 2,
                modifiers: KeyModifiers::NONE,
            }),
            80,
            14,
            now,
        );
        assert!(!editor.follow);
        assert!(editor.scrolled);
        let top_before = editor.tabs[0].top;

        // F1 opens the help pane at scroll 0.
        assert!(!editor.send(
            Event::Key(KeyEvent::new(KeyCode::F(1), KeyModifiers::NONE)),
            80,
            14,
            now,
        ));
        assert!(editor.help.is_open());
        assert_eq!(editor.help.scroll(), 0);

        // Mouse wheel and keys scroll the help pane.
        editor.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: 0,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
            80,
            14,
            now,
        );
        assert_eq!(editor.help.scroll(), 3);
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)),
            80,
            14,
            now,
        );
        assert_eq!(editor.help.scroll(), 4);
        editor.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::ScrollUp,
                column: 0,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
            80,
            14,
            now,
        );
        assert_eq!(editor.help.scroll(), 1);

        // Edits, pastes, tab-bar clicks, and body clicks are ignored while help
        // is open.
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE)),
            80,
            14,
            now,
        );
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL)),
            80,
            14,
            now,
        );
        editor.send(Event::Paste("pasted".into()), 80, 14, now);
        editor.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 12,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
            80,
            14,
            now,
        );
        editor.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 3,
                row: 3,
                modifiers: KeyModifiers::NONE,
            }),
            80,
            14,
            now,
        );
        assert_eq!(editor.active, 0);
        assert_eq!(editor.tabs[0].document.source(), body);
        assert_eq!(editor.tabs[0].selection, Selection::at(0));

        // Focus changes and resize keep help open without clobbering document
        // scroll state.
        editor.send(Event::FocusLost, 80, 14, now);
        editor.send(Event::resize(100, 14), 100, 14, now);
        assert!(editor.help.is_open());

        // Closing with Esc restores the scrolled document viewport unchanged.
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            80,
            14,
            now,
        );
        assert!(!editor.help.is_open());
        assert!(!editor.follow);
        assert!(editor.scrolled);
        assert_eq!(editor.tabs[0].top, top_before);

        // Opening F1 while Find is open preserves the Find bar underneath.
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL)),
            80,
            14,
            now,
        );
        editor.send(Event::Paste("Line".into()), 80, 14, now);
        assert!(editor.find.is_open());
        assert_eq!(editor.find.view().query, "Line");
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::F(1), KeyModifiers::NONE)),
            80,
            14,
            now,
        );
        assert!(editor.help.is_open());
        assert!(editor.find.is_open());
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::F(1), KeyModifiers::NONE)),
            80,
            14,
            now,
        );
        assert!(!editor.help.is_open());
        assert!(editor.find.is_open());
        assert_eq!(editor.find.view().query, "Line");

        // Ctrl-Q from help closes help (and Find) and quits a clean editor.
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::F(1), KeyModifiers::NONE)),
            80,
            14,
            now,
        );
        assert!(editor.help.is_open());
        assert!(editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL)),
            80,
            14,
            now,
        ));
        assert!(!editor.help.is_open());
        assert!(!editor.find.is_open());

        // Ctrl-Q from help on a dirty tab closes help and asks for
        // confirmation instead of discarding edits.
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('!'), KeyModifiers::NONE)),
            80,
            14,
            now,
        );
        assert!(editor.tabs[0].document.dirty());
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::F(1), KeyModifiers::NONE)),
            80,
            14,
            now,
        );
        assert!(!editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL)),
            80,
            14,
            now,
        ));
        assert!(!editor.help.is_open());
        assert_eq!(editor.confirm(), Some(super::ConfirmAction::QuitAll));
    }

    #[test]
    fn ctrl_backspace_and_ctrl_delete_remove_whole_words_and_undo_cleanly() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let mut editor = super::Editor::new(
            vec![Tab::new(
                "note.md".into(),
                Document::new("hello **world** foo\nbar baz".into()),
            )],
            false,
        );

        // Ctrl-Delete from the start deletes word, space+delims, word, etc.,
        // stopping at the line break before joining the next line.
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Delete, KeyModifiers::CONTROL)),
            80,
            12,
            now,
        );
        assert_eq!(editor.tabs[0].document.source(), " **world** foo\nbar baz");
        assert_eq!(editor.tabs[0].selection, Selection::at(0));

        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Delete, KeyModifiers::CONTROL)),
            80,
            12,
            now,
        );
        assert_eq!(editor.tabs[0].document.source(), "world** foo\nbar baz");

        // Ctrl-Alt-Delete and Ctrl-Alt-Backspace are ignored.
        editor.send(
            Event::Key(KeyEvent::new(
                KeyCode::Delete,
                KeyModifiers::CONTROL | KeyModifiers::ALT,
            )),
            80,
            12,
            now,
        );
        editor.send(
            Event::Key(KeyEvent::new(
                KeyCode::Backspace,
                KeyModifiers::CONTROL | KeyModifiers::ALT,
            )),
            80,
            12,
            now,
        );
        assert_eq!(editor.tabs[0].document.source(), "world** foo\nbar baz");

        // Undo restores each word deletion one step at a time.
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('z'), KeyModifiers::CONTROL)),
            80,
            12,
            now,
        );
        assert_eq!(editor.tabs[0].document.source(), " **world** foo\nbar baz");
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('z'), KeyModifiers::CONTROL)),
            80,
            12,
            now,
        );
        assert_eq!(
            editor.tabs[0].document.source(),
            "hello **world** foo\nbar baz"
        );

        // Move to end of file and use Ctrl-Backspace step by step across the
        // newline.
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::End, KeyModifiers::CONTROL)),
            80,
            12,
            now,
        );
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::CONTROL)),
            80,
            12,
            now,
        );
        assert_eq!(
            editor.tabs[0].document.source(),
            "hello **world** foo\nbar "
        );
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::CONTROL)),
            80,
            12,
            now,
        );
        assert_eq!(editor.tabs[0].document.source(), "hello **world** foo\n");
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::CONTROL)),
            80,
            12,
            now,
        );
        assert_eq!(editor.tabs[0].document.source(), "hello **world** foo");

        // With an active selection, Ctrl-Backspace and Ctrl-Delete delete only
        // the selection.
        editor.tabs[0].selection = Selection {
            anchor: 0,
            cursor: 5,
            drag_reveal: None,
        };
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::CONTROL)),
            80,
            12,
            now,
        );
        assert_eq!(editor.tabs[0].document.source(), " **world** foo");
        assert_eq!(editor.tabs[0].selection, Selection::at(0));

        editor.tabs[0].selection = Selection {
            anchor: 1,
            cursor: 3,
            drag_reveal: None,
        };
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Delete, KeyModifiers::CONTROL)),
            80,
            12,
            now,
        );
        assert_eq!(editor.tabs[0].document.source(), " world** foo");
        assert_eq!(editor.tabs[0].selection, Selection::at(1));
    }

    #[test]
    fn backspace_and_delete_coalesce_within_pause_and_rebase_details_on_undo() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let text = "abcdef\n<details>\n<summary>First</summary>\nBody\n</details>\n";
        let details_start = text.find("<details>").unwrap();
        let mut editor = super::Editor::new(
            vec![Tab::new("note.md".into(), Document::new(text.into()))],
            false,
        );
        editor.tabs[0].details_open.insert(details_start, true);
        editor.tabs[0].selection = Selection::at(6);
        let start = Instant::now();
        let send_at = |editor: &mut super::Editor, code: KeyCode, mods: KeyModifiers, ms: u64| {
            editor.send(
                Event::Key(KeyEvent::new(code, mods)),
                60,
                12,
                start + Duration::from_millis(ms),
            );
        };

        // Three quick backspaces coalesce into one undo step, then a pause
        // starts a second undo step.
        send_at(&mut editor, KeyCode::Backspace, KeyModifiers::NONE, 0);
        send_at(&mut editor, KeyCode::Backspace, KeyModifiers::NONE, 200);
        send_at(&mut editor, KeyCode::Backspace, KeyModifiers::NONE, 400);
        send_at(&mut editor, KeyCode::Backspace, KeyModifiers::NONE, 1200);
        assert_eq!(
            editor.tabs[0].document.source(),
            "ab\n<details>\n<summary>First</summary>\nBody\n</details>\n"
        );
        assert_eq!(
            editor.tabs[0].details_open.get(&(details_start - 4)),
            Some(&true)
        );

        // Undo restores the post-pause backspace first, then the 3-char burst,
        // rebasing details_open at each step.
        send_at(&mut editor, KeyCode::Char('z'), KeyModifiers::CONTROL, 1300);
        assert_eq!(
            editor.tabs[0].document.source(),
            "abc\n<details>\n<summary>First</summary>\nBody\n</details>\n"
        );
        assert_eq!(editor.tabs[0].selection, Selection::at(3));
        assert_eq!(
            editor.tabs[0].details_open.get(&(details_start - 3)),
            Some(&true)
        );

        send_at(&mut editor, KeyCode::Char('z'), KeyModifiers::CONTROL, 1400);
        assert_eq!(editor.tabs[0].document.source(), text);
        assert_eq!(editor.tabs[0].selection, Selection::at(6));
        assert_eq!(editor.tabs[0].details_open.get(&details_start), Some(&true));

        // Redo re-applies the 3-char backspace burst in one step.
        send_at(&mut editor, KeyCode::Char('y'), KeyModifiers::CONTROL, 1500);
        assert_eq!(
            editor.tabs[0].document.source(),
            "abc\n<details>\n<summary>First</summary>\nBody\n</details>\n"
        );
        assert_eq!(
            editor.tabs[0].details_open.get(&(details_start - 3)),
            Some(&true)
        );

        // Arrow navigation breaks a backspace group even within TYPING_PAUSE.
        send_at(&mut editor, KeyCode::Backspace, KeyModifiers::NONE, 1600);
        send_at(&mut editor, KeyCode::Left, KeyModifiers::NONE, 1700);
        send_at(&mut editor, KeyCode::Right, KeyModifiers::NONE, 1800);
        send_at(&mut editor, KeyCode::Backspace, KeyModifiers::NONE, 1900);
        assert_eq!(
            editor.tabs[0].document.source(),
            "a\n<details>\n<summary>First</summary>\nBody\n</details>\n"
        );
        send_at(&mut editor, KeyCode::Char('z'), KeyModifiers::CONTROL, 2000);
        assert_eq!(
            editor.tabs[0].document.source(),
            "ab\n<details>\n<summary>First</summary>\nBody\n</details>\n"
        );
        send_at(&mut editor, KeyCode::Char('z'), KeyModifiers::CONTROL, 2100);
        assert_eq!(
            editor.tabs[0].document.source(),
            "abc\n<details>\n<summary>First</summary>\nBody\n</details>\n"
        );

        // Plain Delete keys also coalesce within TYPING_PAUSE.
        editor.tabs[0].selection = Selection::at(0);
        send_at(&mut editor, KeyCode::Delete, KeyModifiers::NONE, 2200);
        send_at(&mut editor, KeyCode::Delete, KeyModifiers::NONE, 2400);
        assert_eq!(
            editor.tabs[0].document.source(),
            "c\n<details>\n<summary>First</summary>\nBody\n</details>\n"
        );
        send_at(&mut editor, KeyCode::Char('z'), KeyModifiers::CONTROL, 2500);
        assert_eq!(
            editor.tabs[0].document.source(),
            "abc\n<details>\n<summary>First</summary>\nBody\n</details>\n"
        );
        assert_eq!(editor.tabs[0].selection, Selection::at(0));
    }

    #[test]
    fn triple_clicking_in_lists_selects_the_clicked_item_not_the_full_list() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;
        use crate::terminal::event::MouseButton;
        use crate::terminal::event::MouseEvent;
        use crate::terminal::event::MouseEventKind;

        let triple_click = |editor: &mut super::Editor, column: u16, row: u16, start: Instant| {
            for step in 0..3 {
                let t = start + Duration::from_millis(step * 100);
                for kind in [
                    MouseEventKind::Down(MouseButton::Left),
                    MouseEventKind::Up(MouseButton::Left),
                ] {
                    editor.send(
                        Event::Mouse(MouseEvent {
                            kind,
                            column,
                            row,
                            modifiers: KeyModifiers::NONE,
                        }),
                        60,
                        20,
                        t,
                    );
                }
            }
        };

        let now = Instant::now();

        // 1. Tight bullet list with inline Markdown that reveals and shifts
        //    text on the first click.
        let bullets = "- first\n- **bold** item\n- third";
        let mut ed = super::Editor::new(
            vec![Tab::new("list.md".into(), Document::new(bullets.into()))],
            false,
        );
        triple_click(&mut ed, 4, 1, now);
        assert_eq!(&bullets[ed.tabs[0].selection.range()], "- **bold** item");
        // Clicking the rendered bullet glyph also selects only that item.
        triple_click(&mut ed, 0, 0, now + Duration::from_millis(600));
        assert_eq!(&bullets[ed.tabs[0].selection.range()], "- first");

        // 2. Auto-renumbered ordered list selects only the clicked item.
        let ordered = "1. alpha\n1. beta\n1. gamma";
        let mut ord_ed = super::Editor::new(
            vec![Tab::new("ord.md".into(), Document::new(ordered.into()))],
            false,
        );
        triple_click(&mut ord_ed, 4, 1, now);
        assert_eq!(&ordered[ord_ed.tabs[0].selection.range()], "1. beta");

        // 3. Task list: triple-clicking item text selects only that task item.
        let tasks = "- [ ] one\n- [x] two\n- [ ] three";
        let mut task_ed = super::Editor::new(
            vec![Tab::new("task.md".into(), Document::new(tasks.into()))],
            false,
        );
        triple_click(&mut task_ed, 6, 1, now);
        assert_eq!(&tasks[task_ed.tabs[0].selection.range()], "- [x] two");

        // 4. Nested list: parent selects only parent text, child selects only
        //    child with its indentation.
        let nested = "- parent\n  - child 1\n  - child 2\n- sibling";
        let mut nested_ed = super::Editor::new(
            vec![Tab::new("nested.md".into(), Document::new(nested.into()))],
            false,
        );
        triple_click(&mut nested_ed, 3, 0, now);
        assert_eq!(&nested[nested_ed.tabs[0].selection.range()], "- parent");
        triple_click(&mut nested_ed, 6, 1, now + Duration::from_millis(600));
        assert_eq!(&nested[nested_ed.tabs[0].selection.range()], "  - child 1");

        // 5. Code block with an internal blank line inside a list item stops at
        //    the internal blank line and does not bleed into the next item.
        let code_in_list = "- ```rust\n  fn a() {}\n\n  fn b() {}\n  ```\n- next";
        let mut code_ed = super::Editor::new(
            vec![Tab::new(
                "code_list.md".into(),
                Document::new(code_in_list.into()),
            )],
            false,
        );
        triple_click(&mut code_ed, 4, 1, now);
        assert_eq!(
            &code_in_list[code_ed.tabs[0].selection.range()],
            "- ```rust\n  fn a() {}"
        );
        triple_click(&mut code_ed, 4, 3, now + Duration::from_millis(600));
        assert_eq!(
            &code_in_list[code_ed.tabs[0].selection.range()],
            "  fn b() {}\n  ```"
        );

        // 6. Multi-line list item selects all lines of the item's paragraph and
        //    records jump history so Alt-Left returns to before the jump.
        let multi = "- line 1\n  line 2\n  line 3\n- next";
        let mut multi_ed = super::Editor::new(
            vec![Tab::new("multi.md".into(), Document::new(multi.into()))],
            false,
        );
        triple_click(&mut multi_ed, 3, 0, now);
        assert_eq!(
            &multi[multi_ed.tabs[0].selection.range()],
            "- line 1\n  line 2\n  line 3"
        );
        multi_ed.send(
            Event::Key(KeyEvent::new(KeyCode::Left, KeyModifiers::ALT)),
            60,
            20,
            now + Duration::from_millis(600),
        );
        assert_eq!(multi_ed.tabs[0].selection.cursor, 6);

        // 7. Blank line inside a loose list still selects the blank line.
        let loose = "- one\n\n- two";
        let mut loose_ed = super::Editor::new(
            vec![Tab::new("loose.md".into(), Document::new(loose.into()))],
            false,
        );
        triple_click(&mut loose_ed, 0, 1, now);
        assert_eq!(&loose[loose_ed.tabs[0].selection.range()], "\n");
    }

    #[test]
    fn triple_clicking_in_table_cells_selects_cell_content_not_full_table() {
        use crate::terminal::event::Event;
        use crate::terminal::event::MouseButton;
        use crate::terminal::event::MouseEvent;
        use crate::terminal::event::MouseEventKind;

        let triple_click =
            |editor: &mut super::Editor, column: u16, row: u16, width: u16, start: Instant| {
                for step in 0..3 {
                    let t = start + Duration::from_millis(step * 100);
                    for kind in [
                        MouseEventKind::Down(MouseButton::Left),
                        MouseEventKind::Up(MouseButton::Left),
                    ] {
                        editor.send(
                            Event::Mouse(MouseEvent {
                                kind,
                                column,
                                row,
                                modifiers: KeyModifiers::NONE,
                            }),
                            width,
                            20,
                            t,
                        );
                    }
                }
            };

        let now = Instant::now();

        // 1. Standard table: header, body with inline Markdown that reveals and
        //    shifts columns on click 1, escaped pipe, and delimiter cell.
        let table = "| Header One | Header Two |\n| :--- | ---: |\n| **bold** and `code` | a \\| \
                     b |\n|   ||";
        let mut ed = super::Editor::new(
            vec![Tab::new("table.md".into(), Document::new(table.into()))],
            false,
        );
        // Header cell 0 ("Header One") at row 0, col 2.
        triple_click(&mut ed, 2, 0, 80, now);
        assert_eq!(&table[ed.tabs[0].selection.range()], "Header One");

        // Delimiter cell 0 (":---") at row 1, col 2.
        triple_click(&mut ed, 2, 1, 80, now + Duration::from_millis(600));
        assert_eq!(&table[ed.tabs[0].selection.range()], ":---");

        // Body row 0, cell 0 ("**bold** and `code`") at row 2, col 3.
        triple_click(&mut ed, 3, 2, 80, now + Duration::from_millis(1200));
        assert_eq!(&table[ed.tabs[0].selection.range()], "**bold** and `code`");

        // Body row 0, right-aligned cell 1 ("a \| b"): click on leading visual
        // padding inside column 1 (rendered width of col 0 is 15 -> divider at
        // col 16 -> col 1 starts at x=17).
        triple_click(&mut ed, 18, 2, 80, now + Duration::from_millis(1800));
        assert_eq!(&table[ed.tabs[0].selection.range()], r"a \| b");

        // Body row 1 (after decorative row separator at row 3 -> visual row 4):
        // whitespace-only cell 0 and zero-width empty cell 1 must stay empty
        // inside the clicked cell rather than selecting the full table.
        triple_click(&mut ed, 2, 4, 80, now + Duration::from_millis(2400));
        let empty_start = table.rfind("|   ||").unwrap() + 1;
        assert_eq!(ed.tabs[0].selection.range(), empty_start..empty_start);

        triple_click(&mut ed, 17, 4, 80, now + Duration::from_millis(3000));
        let zero_cell = table.rfind('|').unwrap();
        assert_eq!(ed.tabs[0].selection.range(), zero_cell..zero_cell);

        // 2. Wrapped multi-line cell and unpadded cell visual padding.
        let wrapped =
            "| ID | Notes |\n| --- | --- |\n|1|alpha beta gamma|\n| 2 | line 1<br>line 2 |";
        let mut wrap_ed = super::Editor::new(
            vec![Tab::new("wrap.md".into(), Document::new(wrapped.into()))],
            false,
        );
        // At width 16: row 2 is `┃1  ┃alpha    ┃`, row 3 is `┃   ┃beta     ┃`.
        // Clicking the blank continuation row under `1` selects "1", and
        // clicking `beta` on row 3 selects "alpha beta gamma".
        triple_click(&mut wrap_ed, 2, 3, 16, now);
        assert_eq!(&wrapped[wrap_ed.tabs[0].selection.range()], "1");
        triple_click(&mut wrap_ed, 6, 3, 16, now + Duration::from_millis(600));
        assert_eq!(
            &wrapped[wrap_ed.tabs[0].selection.range()],
            "alpha beta gamma"
        );
        // Clicking the visual right padding of unpadded `|1|` on row 2 also
        // selects "1".
        triple_click(&mut wrap_ed, 3, 2, 16, now + Duration::from_millis(1200));
        assert_eq!(&wrapped[wrap_ed.tabs[0].selection.range()], "1");
        // Row 5 is separator, row 6 is `line 1`, row 7 is `line 2` (`<br>`).
        triple_click(&mut wrap_ed, 6, 7, 16, now + Duration::from_millis(1800));
        assert_eq!(
            &wrapped[wrap_ed.tabs[0].selection.range()],
            "line 1<br>line 2"
        );

        // 3. Table with extra cell beyond header column count and table without
        //    outer pipes.
        let extra = "A | B\n--- | ---\nfirst | second | extra cell";
        let mut extra_ed = super::Editor::new(
            vec![Tab::new("extra.md".into(), Document::new(extra.into()))],
            false,
        );
        // Row 2 renders `first┃second┃extra cell` (cols 0..5, 6..12, 13..23).
        triple_click(&mut extra_ed, 1, 2, 80, now);
        assert_eq!(&extra[extra_ed.tabs[0].selection.range()], "first");
        triple_click(&mut extra_ed, 15, 2, 80, now + Duration::from_millis(600));
        assert_eq!(&extra[extra_ed.tabs[0].selection.range()], "extra cell");

        // 4. Table inside a list item: triple-clicking a cell selects the cell,
        //    while triple-clicking the list marker selects that list item.
        let list_table = "- | A | B |\n  | --- | --- |\n  | one | two |\n- next";
        let mut list_ed = super::Editor::new(
            vec![Tab::new(
                "list_table.md".into(),
                Document::new(list_table.into()),
            )],
            false,
        );
        let one_col = list_table.lines().nth(2).unwrap().find("one").unwrap() as u16;
        triple_click(&mut list_ed, one_col, 2, 80, now);
        assert_eq!(&list_table[list_ed.tabs[0].selection.range()], "one");
        triple_click(&mut list_ed, 0, 0, 80, now + Duration::from_millis(600));
        assert_eq!(
            &list_table[list_ed.tabs[0].selection.range()],
            "- | A | B |\n  | --- | --- |\n  | one | two |"
        );

        // 5. Table inside a blockquote selects only the clicked cell.
        let quote_table = "> | A | B |\n> | --- | --- |\n> | alpha | beta |";
        let mut quote_ed = super::Editor::new(
            vec![Tab::new(
                "quote_table.md".into(),
                Document::new(quote_table.into()),
            )],
            false,
        );
        let beta_col = quote_table.lines().nth(2).unwrap().find("beta").unwrap() as u16;
        triple_click(&mut quote_ed, beta_col, 2, 80, now);
        assert_eq!(&quote_table[quote_ed.tabs[0].selection.range()], "beta");
    }

    #[test]
    fn clicking_inside_revealed_link_moves_cursor_while_pretty_and_ctrl_click_open() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;
        use crate::terminal::event::MouseButton;
        use crate::terminal::event::MouseEvent;
        use crate::terminal::event::MouseEventKind;

        let click_at = |ed: &mut crate::editor::Editor,
                        column: u16,
                        row: u16,
                        modifiers: KeyModifiers,
                        t: Instant| {
            for kind in [
                MouseEventKind::Down(MouseButton::Left),
                MouseEventKind::Up(MouseButton::Left),
            ] {
                ed.send(
                    Event::Mouse(MouseEvent {
                        kind,
                        column,
                        row,
                        modifiers,
                    }),
                    80,
                    15,
                    t,
                );
            }
        };

        let dir = tempfile::tempdir().unwrap();
        let main_path = dir.path().join("main.md");
        let other_path = dir.path().join("other.md");
        std::fs::write(&other_path, "# Other File\n").unwrap();

        let text = "See [docs](other.md) and [sec](#heading)\n\n# Heading\n";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new(main_path.clone(), Document::new(text.into()))],
            false,
        );
        let mut now = Instant::now();

        // 1. Alt-click `[docs](other.md)` to enter editing mode. In pretty
        //    display mode row 0 is `See docs and sec`, so col 5 hits `o`
        //    (offset 6).
        click_at(&mut editor, 5, 0, KeyModifiers::ALT, now);
        assert_eq!(editor.tabs.len(), 1);
        assert_eq!(editor.tabs[0].selection, Selection::at(6));

        // 2. While editing inside `[docs](other.md)`, row 0 renders `See
        //    [docs](other.md) and sec`. Plain clicks inside the URL, label,
        //    opening `[`, and closing `)` move the cursor without opening
        //    `other.md`.
        now += Duration::from_secs(1);
        let other_col = text.find("other").unwrap() as u16 + 2;
        click_at(&mut editor, other_col, 0, KeyModifiers::NONE, now);
        assert_eq!(editor.tabs.len(), 1);
        assert_eq!(editor.tabs[0].path.as_deref(), Some(main_path.as_path()));
        assert_eq!(
            editor.tabs[0].selection,
            Selection::at(usize::from(other_col))
        );

        now += Duration::from_secs(1);
        let close_col = text.find(')').unwrap() as u16;
        click_at(&mut editor, close_col, 0, KeyModifiers::NONE, now);
        assert_eq!(editor.tabs.len(), 1);
        assert_eq!(
            editor.tabs[0].selection,
            Selection::at(usize::from(close_col))
        );

        // Double-clicking a word inside the revealed link selects that word
        // instead of opening the link.
        now += Duration::from_secs(1);
        let word_col = text.find("other").unwrap() as u16 + 1;
        click_at(&mut editor, word_col, 0, KeyModifiers::NONE, now);
        now += Duration::from_millis(100);
        click_at(&mut editor, word_col, 0, KeyModifiers::NONE, now);
        assert_eq!(editor.tabs.len(), 1);
        assert_eq!(&text[editor.tabs[0].selection.range()], "other.md");

        // Clicking `[` moves cursor to the start boundary without opening the
        // link (and collapses the link on the next frame).
        now += Duration::from_secs(1);
        let open_col = text.find('[').unwrap() as u16;
        click_at(&mut editor, open_col, 0, KeyModifiers::NONE, now);
        assert_eq!(editor.tabs.len(), 1);
        assert_eq!(
            editor.tabs[0].selection,
            Selection::at(usize::from(open_col))
        );

        // 3. Now cursor is at `[` (pretty display mode again). Plain click on
        //    `sec` follows `#heading`.
        now += Duration::from_secs(1);
        let sec_pretty_col = "See docs and ".len() as u16 + 1;
        click_at(&mut editor, sec_pretty_col, 0, KeyModifiers::NONE, now);
        assert_eq!(
            editor.tabs[0].selection,
            Selection::at(text.find("# Heading").unwrap())
        );

        // 4. Re-enter `[docs](other.md)` via Alt-click, then verify clicking
        //    the second (still pretty) link `sec` opens `#heading`, and verify
        //    Ctrl-click inside the revealed `[docs](other.md)` opens `other.md`
        //    in a new tab.
        now += Duration::from_secs(1);
        click_at(&mut editor, 5, 0, KeyModifiers::ALT, now);
        assert_eq!(editor.tabs[0].selection, Selection::at(6));

        now += Duration::from_secs(1);
        let sec_when_first_revealed = "See [docs](other.md) and ".len() as u16 + 1;
        click_at(
            &mut editor,
            sec_when_first_revealed,
            0,
            KeyModifiers::NONE,
            now,
        );
        assert_eq!(
            editor.tabs[0].selection,
            Selection::at(text.find("# Heading").unwrap())
        );

        // Enter `[docs](other.md)` again and Ctrl-click inside its URL.
        now += Duration::from_secs(1);
        click_at(&mut editor, 5, 0, KeyModifiers::ALT, now);
        assert_eq!(editor.tabs[0].selection, Selection::at(6));

        now += Duration::from_secs(1);
        click_at(&mut editor, other_col, 0, KeyModifiers::CONTROL, now);
        assert_eq!(editor.tabs.len(), 2);
        assert_eq!(editor.active, 1);
        assert_eq!(editor.tabs[1].path.as_deref(), Some(other_path.as_path()));

        // 5. After Ctrl-K inserts `[text](url)`, clicking on `url` moves the
        //    cursor inside `url` instead of trying to follow it.
        let mut ctrl_k_ed = crate::editor::Editor::new(
            vec![Tab::new("new.md".into(), Document::new("hello ".into()))],
            false,
        );
        ctrl_k_ed.tabs[0].selection = Selection::at(6);
        ctrl_k_ed.send(
            Event::Key(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL)),
            80,
            10,
            now,
        );
        assert_eq!(ctrl_k_ed.tabs[0].document.source(), "hello [text](url)");
        now += Duration::from_secs(1);
        let url_col = "hello [text](u".len() as u16;
        click_at(&mut ctrl_k_ed, url_col, 0, KeyModifiers::NONE, now);
        assert_eq!(
            ctrl_k_ed.tabs[0].selection,
            Selection::at(usize::from(url_col))
        );
        assert!(
            !ctrl_k_ed.message().contains("Cannot follow link"),
            "unexpected message: {}",
            ctrl_k_ed.message()
        );
    }

    #[test]
    fn revealed_multiline_html_table_footnote_and_linked_image_clicks_stay_in_place() {
        use crate::terminal::event::Event;
        use crate::terminal::event::MouseButton;
        use crate::terminal::event::MouseEvent;
        use crate::terminal::event::MouseEventKind;

        let click_at = |ed: &mut crate::editor::Editor,
                        column: u16,
                        row: u16,
                        modifiers: KeyModifiers,
                        t: Instant| {
            for kind in [
                MouseEventKind::Down(MouseButton::Left),
                MouseEventKind::Up(MouseButton::Left),
            ] {
                ed.send(
                    Event::Mouse(MouseEvent {
                        kind,
                        column,
                        row,
                        modifiers,
                    }),
                    80,
                    15,
                    t,
                );
            }
        };

        let mut now = Instant::now();

        // 1. Multiline blockquoted HTML link: editing on line 1 suppresses
        //    plain click on line 2, while Ctrl-click still jumps.
        let html_text = "> <a href=\"#dest\">first\n> second</a>\n\n# Dest\n";
        let mut html_ed = crate::editor::Editor::new(
            vec![Tab::new("h.md".into(), Document::new(html_text.into()))],
            false,
        );
        let first_off = html_text.find("first").unwrap();
        let second_off = html_text.find("second").unwrap();
        html_ed.tabs[0].selection = Selection::at(first_off);
        click_at(&mut html_ed, 4, 1, KeyModifiers::NONE, now);
        assert_eq!(html_ed.tabs[0].selection, Selection::at(second_off + 2));
        now += Duration::from_secs(1);
        click_at(&mut html_ed, 4, 1, KeyModifiers::CONTROL, now);
        assert_eq!(
            html_ed.tabs[0].selection,
            Selection::at(html_text.find("# Dest").unwrap())
        );

        // 2. Link inside a GFM table: pretty click jumps; editing inside moves
        //    cursor; Ctrl-click still jumps.
        let table_text = "| [go](#dest) |\n| --- |\n\n# Dest\n";
        let mut table_ed = crate::editor::Editor::new(
            vec![Tab::new("t.md".into(), Document::new(table_text.into()))],
            false,
        );
        table_ed.tabs[0].selection = Selection::at(table_text.len());
        // Pretty table row 0 is ` go `; col 1 is `g` (offset 3), col 2 is `o`
        // (offset 4).
        now += Duration::from_secs(1);
        click_at(&mut table_ed, 1, 0, KeyModifiers::ALT, now);
        assert_eq!(
            table_ed.tabs[0].selection,
            Selection::at(table_text.find("go").unwrap())
        );
        // Revealed row 0 is ` [go](#dest) `; col 7 is `d` in `#dest`.
        now += Duration::from_secs(1);
        click_at(&mut table_ed, 7, 0, KeyModifiers::NONE, now);
        assert_eq!(
            table_ed.tabs[0].selection,
            Selection::at(table_text.find("dest").unwrap())
        );
        now += Duration::from_secs(1);
        click_at(&mut table_ed, 7, 0, KeyModifiers::CONTROL, now);
        assert_eq!(
            table_ed.tabs[0].selection,
            Selection::at(table_text.find("# Dest").unwrap())
        );

        // 3. Inline image wrapped in a Markdown link: click 1 reveals image and
        //    link; click 2 inside revealed image or URL moves cursor;
        //    Ctrl-click follows the wrapping link.
        let dir = tempfile::tempdir().unwrap();
        write_test_png(&dir.path().join("thumb.png"), 40, 20, [200, 100, 50, 255]);
        let img_text = "Click [![alt](thumb.png)](#dest) now\n\n# Dest\n";
        let mut img_ed = crate::editor::Editor::new(
            vec![Tab::new(
                dir.path().join("img.md"),
                Document::new(img_text.into()),
            )],
            true,
        );
        img_ed.images = crate::images::ImageStore::synchronous();
        now += Duration::from_secs(1);
        // Click collapsed thumbnail at col 7: reveals inline image and link.
        click_at(&mut img_ed, 7, 0, KeyModifiers::NONE, now);
        let img_start = img_text.find("![").unwrap();
        assert_eq!(img_ed.tabs[0].selection, Selection::at(img_start));
        assert_eq!(img_ed.tabs[0].revealed_inline_image, Some(img_start));

        // Plain click inside revealed image source `thumb.png` moves cursor
        // instead of following `#dest`.
        now += Duration::from_secs(1);
        let thumb_col = img_text.find("thumb").unwrap() as u16 + 2;
        click_at(&mut img_ed, thumb_col, 0, KeyModifiers::NONE, now);
        assert_eq!(
            img_ed.tabs[0].selection,
            Selection::at(usize::from(thumb_col))
        );

        // Ctrl-click inside revealed image source still follows `#dest`.
        now += Duration::from_secs(1);
        click_at(&mut img_ed, thumb_col, 0, KeyModifiers::CONTROL, now);
        assert_eq!(
            img_ed.tabs[0].selection,
            Selection::at(img_text.find("# Dest").unwrap())
        );

        // 4. Footnote reference: plain click from outside jumps, editing inside
        //    moves cursor, Ctrl-click still jumps.
        let foot_text = "See [^note]\n\n[^note]: body\n";
        let mut foot_ed = crate::editor::Editor::new(
            vec![Tab::new("f.md".into(), Document::new(foot_text.into()))],
            false,
        );
        now += Duration::from_secs(1);
        click_at(&mut foot_ed, 6, 0, KeyModifiers::NONE, now);
        let def_off = foot_text.find("[^note]:").unwrap();
        assert_eq!(foot_ed.tabs[0].selection, Selection::at(def_off));
        // Clicking `[^note]:` while cursor is at its start boundary jumps back.
        now += Duration::from_secs(1);
        click_at(&mut foot_ed, 2, 2, KeyModifiers::NONE, now);
        let ref_off = foot_text.find("[^note]").unwrap();
        assert_eq!(foot_ed.tabs[0].selection, Selection::at(ref_off));
        // Move strictly inside `[^note]` via Alt-click, then plain click
        // inside moves cursor instead of jumping.
        now += Duration::from_secs(1);
        click_at(&mut foot_ed, 6, 0, KeyModifiers::ALT, now);
        assert_eq!(foot_ed.tabs[0].selection, Selection::at(6));
        now += Duration::from_secs(1);
        click_at(&mut foot_ed, 8, 0, KeyModifiers::NONE, now);
        assert_eq!(foot_ed.tabs[0].selection, Selection::at(8));
        now += Duration::from_secs(1);
        click_at(&mut foot_ed, 8, 0, KeyModifiers::CONTROL, now);
        assert_eq!(foot_ed.tabs[0].selection, Selection::at(def_off));
    }

    #[test]
    fn double_click_drag_handles_entities_images_preview_rows_and_shift_continuation() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyCode;
        use crate::terminal::event::KeyEvent;
        use crate::terminal::event::MouseButton;
        use crate::terminal::event::MouseEvent;
        use crate::terminal::event::MouseEventKind;

        let now = Instant::now();

        // 1. Rendered HTML entities and backslash escapes stay whole words when
        //    extending a double-click drag, and Shift+Arrow continues from the
        //    moving cursor end after release.
        let ent_src = "See clich&eacute; isn&apos;t end";
        let mut ent_ed = crate::editor::Editor::new(
            vec![Tab::new("ent.md".into(), Document::new(ent_src.into()))],
            false,
        );
        let send_mouse = |ed: &mut crate::editor::Editor, kind, col, row, t| {
            ed.send(
                Event::Mouse(MouseEvent {
                    kind,
                    column: col,
                    row,
                    modifiers: KeyModifiers::NONE,
                }),
                80,
                10,
                t,
            );
        };
        send_mouse(
            &mut ent_ed,
            MouseEventKind::Down(MouseButton::Left),
            1,
            0,
            now,
        );
        send_mouse(
            &mut ent_ed,
            MouseEventKind::Up(MouseButton::Left),
            1,
            0,
            now,
        );
        let t1 = now + Duration::from_millis(50);
        send_mouse(
            &mut ent_ed,
            MouseEventKind::Down(MouseButton::Left),
            1,
            0,
            t1,
        );
        assert_eq!(&ent_src[ent_ed.tabs[0].selection.range()], "See");
        assert!(ent_ed.is_dragging());

        // Rendered line is "See cliché isn't end": col 9 hits the decoded 'é'
        // (&eacute;) and must extend across the full "clich&eacute;" token.
        send_mouse(
            &mut ent_ed,
            MouseEventKind::Drag(MouseButton::Left),
            9,
            0,
            t1,
        );
        assert_eq!(
            &ent_src[ent_ed.tabs[0].selection.range()],
            "See clich&eacute;"
        );
        // Col 14 hits the decoded '\'' (&apos;) in "isn't".
        send_mouse(
            &mut ent_ed,
            MouseEventKind::Drag(MouseButton::Left),
            14,
            0,
            t1,
        );
        assert_eq!(
            &ent_src[ent_ed.tabs[0].selection.range()],
            "See clich&eacute; isn&apos;t"
        );
        send_mouse(
            &mut ent_ed,
            MouseEventKind::Up(MouseButton::Left),
            14,
            0,
            t1,
        );
        assert!(!ent_ed.is_dragging());
        assert_eq!(
            &ent_src[ent_ed.tabs[0].selection.range()],
            "See clich&eacute; isn&apos;t"
        );

        // Shift+Right after release extends from the cursor end while keeping
        // the original anchor at 0.
        ent_ed.send(
            Event::Key(KeyEvent::new(KeyCode::Right, KeyModifiers::SHIFT)),
            80,
            10,
            t1 + Duration::from_millis(50),
        );
        assert_eq!(
            &ent_src[ent_ed.tabs[0].selection.range()],
            "See clich&eacute; isn&apos;t "
        );

        // 2. Dragging across a collapsed inline image selects the full image
        //    element atomically, and Esc cancels an in-progress word drag.
        let dir = tempfile::tempdir().unwrap();
        write_test_png(&dir.path().join("dot.png"), 20, 20, [10, 120, 220, 255]);
        let inline_src = "One ![alt](dot.png) two";
        let mut inline_ed = crate::editor::Editor::new(
            vec![Tab::new(
                dir.path().join("inline.md"),
                Document::new(inline_src.into()),
            )],
            true,
        );
        inline_ed.images = crate::images::ImageStore::synchronous();
        send_mouse(
            &mut inline_ed,
            MouseEventKind::Down(MouseButton::Left),
            1,
            0,
            now,
        );
        send_mouse(
            &mut inline_ed,
            MouseEventKind::Up(MouseButton::Left),
            1,
            0,
            now,
        );
        send_mouse(
            &mut inline_ed,
            MouseEventKind::Down(MouseButton::Left),
            1,
            0,
            t1,
        );
        assert_eq!(&inline_src[inline_ed.tabs[0].selection.range()], "One");
        // Col 4 is the collapsed inline image placeholder.
        send_mouse(
            &mut inline_ed,
            MouseEventKind::Drag(MouseButton::Left),
            4,
            0,
            t1,
        );
        assert_eq!(
            &inline_src[inline_ed.tabs[0].selection.range()],
            "One ![alt](dot.png)"
        );
        // Pressing Esc ends the drag cleanly.
        inline_ed.send(
            Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            80,
            10,
            t1,
        );
        assert!(!inline_ed.is_dragging());

        // 3. Dragging from a word in revealed block-image source down onto its
        //    preview-only row extends to the end of the image line instead of
        //    pulling backward to the start of the image element.
        let block_src = "![name](dir/dot.png)\nnext word\n";
        let mut block_ed = crate::editor::Editor::new(
            vec![Tab::new(
                dir.path().join("block.md"),
                Document::new(block_src.into()),
            )],
            true,
        );
        block_ed.images = crate::images::ImageStore::synchronous();
        block_ed.tabs[0].selection = Selection::at(0);
        let dir_col = block_src.find("dir").unwrap() as u16 + 1;
        send_mouse(
            &mut block_ed,
            MouseEventKind::Down(MouseButton::Left),
            dir_col,
            0,
            now,
        );
        send_mouse(
            &mut block_ed,
            MouseEventKind::Up(MouseButton::Left),
            dir_col,
            0,
            now,
        );
        send_mouse(
            &mut block_ed,
            MouseEventKind::Down(MouseButton::Left),
            dir_col,
            0,
            t1,
        );
        assert_eq!(&block_src[block_ed.tabs[0].selection.range()], "dir");
        // Row 1 is the preview_only row below the revealed source row.
        send_mouse(
            &mut block_ed,
            MouseEventKind::Drag(MouseButton::Left),
            1,
            1,
            t1,
        );
        assert_eq!(
            &block_src[block_ed.tabs[0].selection.range()],
            "dir/dot.png)"
        );
        // Row 2 is "next word"; dragging onto 'e' in "next" selects through
        // "next".
        send_mouse(
            &mut block_ed,
            MouseEventKind::Drag(MouseButton::Left),
            1,
            2,
            t1,
        );
        assert_eq!(
            &block_src[block_ed.tabs[0].selection.range()],
            "dir/dot.png)\nnext"
        );
        send_mouse(
            &mut block_ed,
            MouseEventKind::Up(MouseButton::Left),
            1,
            2,
            t1,
        );
        assert!(!block_ed.is_dragging());
    }

    #[test]
    fn shift_click_selects_between_anchor_and_clicked_cell_across_markdown_and_scroll() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyCode;
        use crate::terminal::event::KeyEvent;
        use crate::terminal::event::MouseButton;
        use crate::terminal::event::MouseEvent;
        use crate::terminal::event::MouseEventKind;

        let click = |ed: &mut crate::editor::Editor,
                     col: u16,
                     row: u16,
                     modifiers: KeyModifiers,
                     w: u16,
                     h: u16,
                     at: Instant| {
            for kind in [
                MouseEventKind::Down(MouseButton::Left),
                MouseEventKind::Up(MouseButton::Left),
            ] {
                ed.send(
                    Event::Mouse(MouseEvent {
                        kind,
                        column: col,
                        row,
                        modifiers,
                    }),
                    w,
                    h,
                    at,
                );
            }
        };

        let mut now = Instant::now();

        // 1. Plain prose, Markdown delimiters, repeated Shift-click,
        //    Shift+Arrow continuation, past EOL, and below EOF.
        let md = "Hello **world** today\nsecond line";
        let mut ed = crate::editor::Editor::new(
            vec![Tab::new("doc.md".into(), Document::new(md.into()))],
            false,
        );
        // Cursor starts at 0; pretty row 0 is "Hello world today".
        // Shift-click 'o' in "today" (col 13 -> offset 17 in raw source).
        click(&mut ed, 13, 0, KeyModifiers::SHIFT, 40, 10, now);
        assert_eq!(
            (ed.tabs[0].selection.anchor, ed.tabs[0].selection.cursor),
            (0, 17)
        );
        assert_eq!(&md[ed.tabs[0].selection.range()], "Hello **world** t");

        // Second Shift-click past EOL on row 0 keeps anchor 0 and extends to
        // EOL.
        now += Duration::from_millis(50);
        click(&mut ed, 35, 0, KeyModifiers::SHIFT, 40, 10, now);
        assert_eq!(&md[ed.tabs[0].selection.range()], "Hello **world** today");

        // Shift-click below EOF selects to end of file, keeping anchor 0.
        now += Duration::from_millis(50);
        click(&mut ed, 2, 5, KeyModifiers::SHIFT, 40, 10, now);
        assert_eq!(ed.tabs[0].selection.range(), 0..md.len());

        // Plain click on 's' of "second" sets cursor at line 1 start, then
        // Shift-click backward on 'w' of "world" selects backward, and
        // Shift+Left continues extending from the moving cursor end.
        now += Duration::from_secs(1);
        click(&mut ed, 0, 1, KeyModifiers::NONE, 40, 10, now);
        let line1 = md.find("second").unwrap();
        assert_eq!(ed.tabs[0].selection, Selection::at(line1));
        now += Duration::from_millis(100);
        click(&mut ed, 6, 0, KeyModifiers::SHIFT, 40, 10, now);
        let bold_start = md.find("**world**").unwrap();
        assert_eq!(
            (ed.tabs[0].selection.anchor, ed.tabs[0].selection.cursor),
            (line1, bold_start)
        );
        assert_eq!(&md[ed.tabs[0].selection.range()], "**world** today\n");
        ed.send(
            Event::Key(KeyEvent::new(KeyCode::Left, KeyModifiers::SHIFT)),
            40,
            10,
            now,
        );
        assert_eq!(
            (ed.tabs[0].selection.anchor, ed.tabs[0].selection.cursor),
            (line1, bold_start - 1)
        );

        // 2. Shift-click onto links, checkboxes, and collapsed details selects
        //    without activating them, while Alt-click still edits them.
        let interactive = "See [go](#dest) now\n- [ ] \
                           Todo\n<details>\n<summary>Info</summary>\nBody\n</details>\nafter\n\n# \
                           Dest\n";
        let mut ied = crate::editor::Editor::new(
            vec![Tab::new("i.md".into(), Document::new(interactive.into()))],
            false,
        );
        // Shift-click onto pretty link "go" (col 5 -> 'o') from offset 0
        // selects without jumping to `# Dest`.
        click(&mut ied, 5, 0, KeyModifiers::SHIFT, 50, 12, now);
        let o_off = interactive.find("go").unwrap() + 1;
        assert_eq!(
            (ied.tabs[0].selection.anchor, ied.tabs[0].selection.cursor),
            (0, o_off)
        );

        // Place cursor on "Todo" (row 1, col 4 -> offset of 'T'), then
        // Shift-click onto the checkbox glyph (row 1, col 2): selects "[ ] "
        // without toggling the checkbox.
        now += Duration::from_secs(1);
        click(&mut ied, 4, 1, KeyModifiers::NONE, 50, 12, now);
        let todo_off = interactive.find("Todo").unwrap();
        assert_eq!(ied.tabs[0].selection, Selection::at(todo_off));
        now += Duration::from_millis(100);
        click(&mut ied, 2, 1, KeyModifiers::SHIFT, 50, 12, now);
        let box_off = interactive.find("[ ]").unwrap();
        assert_eq!(
            (ied.tabs[0].selection.anchor, ied.tabs[0].selection.cursor),
            (todo_off, box_off)
        );
        assert!(ied.tabs[0].document.source().contains("- [ ] Todo"));

        // Place cursor on "after" (row 3 in collapsed view: row 0 link, row 1
        // task, row 2 collapsed details header, row 3 "after"), then
        // Shift-click collapsed details header (row 2, col 2): selects the
        // collapsed block without expanding or revealing it.
        now += Duration::from_secs(1);
        click(&mut ied, 0, 3, KeyModifiers::NONE, 50, 12, now);
        let after_off = interactive.find("after").unwrap();
        assert_eq!(ied.tabs[0].selection, Selection::at(after_off));
        now += Duration::from_millis(100);
        click(&mut ied, 2, 2, KeyModifiers::SHIFT, 50, 12, now);
        let details_off = interactive.find("<details>").unwrap();
        assert_eq!(
            (ied.tabs[0].selection.anchor, ied.tabs[0].selection.cursor),
            (after_off, details_off)
        );
        assert!(ied.tabs[0].details_open.is_empty());
        assert_eq!(ied.tabs[0].revealed_details, None);

        // 3. Shift-click while scrolled away from the cursor selects across the
        //    scrolled distance and records jump history.
        let long_text: String = (0..60).map(|i| format!("line {i:02} body\n")).collect();
        let line_len = "line 00 body\n".len();
        let mut long_ed = crate::editor::Editor::new(
            vec![Tab::new("long.md".into(), Document::new(long_text))],
            false,
        );
        long_ed.tabs[0].selection = Selection::at(line_len + 2); // line 1, col 2
        for _ in 0..10 {
            long_ed.send(
                Event::Mouse(MouseEvent {
                    kind: MouseEventKind::ScrollDown,
                    column: 0,
                    row: 0,
                    modifiers: KeyModifiers::NONE,
                }),
                40,
                8,
                now,
            );
        }
        assert!(long_ed.scrolled);
        let top_before = long_ed.tabs[0].top.offset;
        assert_eq!(top_before, 30 * line_len);
        // Shift-click on body row 2 (line 32), col 5.
        click(&mut long_ed, 5, 2, KeyModifiers::SHIFT, 40, 8, now);
        assert_eq!(
            (
                long_ed.tabs[0].selection.anchor,
                long_ed.tabs[0].selection.cursor
            ),
            (line_len + 2, 32 * line_len + 5)
        );
        assert!(long_ed.follow);
        assert!(!long_ed.scrolled);
        // Alt+Left jumps back to the pre-Shift-click line.
        long_ed.send(
            Event::Key(KeyEvent::new(KeyCode::Left, KeyModifiers::ALT)),
            40,
            8,
            now,
        );
        assert_eq!(long_ed.tabs[0].selection, Selection::at(line_len + 2));

        // 4. Shift-click onto a revealed block image preview row selects
        //    through the end of the image source line.
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("dir");
        std::fs::create_dir_all(&sub).unwrap();
        write_test_png(&sub.join("dot.png"), 10, 10, [10, 200, 30, 255]);
        let img_src = "![alt](dir/dot.png)\nnext line";
        let mut img_ed = crate::editor::Editor::new(
            vec![Tab::new(
                dir.path().join("p.md"),
                Document::new(img_src.into()),
            )],
            true,
        );
        img_ed.images = crate::images::ImageStore::synchronous();
        img_ed.tabs[0].selection = Selection::at(0);
        // Row 0 is source `![alt](dir/dot.png)`, row 1 is preview_only slice.
        click(&mut img_ed, 1, 1, KeyModifiers::SHIFT, 60, 10, now);
        assert_eq!(
            &img_src[img_ed.tabs[0].selection.range()],
            "![alt](dir/dot.png)"
        );

        // 5. Shift-Down + edge-drag scroll keeps the original anchor.
        let scroll_text: String = (0..30).map(|i| format!("row {i:02} content\n")).collect();
        let s_len = "row 00 content\n".len();
        let mut sed = crate::editor::Editor::new(
            vec![Tab::new("s.md".into(), Document::new(scroll_text))],
            false,
        );
        sed.tabs[0].selection = Selection::at(s_len + 3); // row 1, col 3
        sed.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 2,
                row: 3,
                modifiers: KeyModifiers::SHIFT,
            }),
            40,
            6,
            now,
        );
        assert_eq!(
            (sed.tabs[0].selection.anchor, sed.tabs[0].selection.cursor),
            (s_len + 3, 3 * s_len + 2)
        );
        sed.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Drag(MouseButton::Left),
                column: 4,
                row: 5, // status bar -> scrolls down 1 row
                modifiers: KeyModifiers::NONE,
            }),
            40,
            6,
            now,
        );
        assert_eq!(sed.tabs[0].top.offset, s_len);
        assert_eq!(
            (sed.tabs[0].selection.anchor, sed.tabs[0].selection.cursor),
            (s_len + 3, 5 * s_len + 4)
        );
        sed.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column: 4,
                row: 5,
                modifiers: KeyModifiers::NONE,
            }),
            40,
            6,
            now,
        );
        assert!(!sed.is_dragging());
        assert_eq!(
            (sed.tabs[0].selection.anchor, sed.tabs[0].selection.cursor),
            (s_len + 3, 5 * s_len + 4)
        );
    }

    #[test]
    fn selecting_collapsed_link_text_includes_opening_bracket_in_both_directions() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;
        use crate::terminal::event::MouseButton;
        use crate::terminal::event::MouseEvent;
        use crate::terminal::event::MouseEventKind;

        let now = Instant::now();
        let drag = |ed: &mut crate::editor::Editor,
                    from: (u16, u16),
                    to: (u16, u16),
                    w: u16,
                    h: u16,
                    at: Instant| {
            ed.send(
                Event::Mouse(MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Left),
                    column: from.0,
                    row: from.1,
                    modifiers: KeyModifiers::NONE,
                }),
                w,
                h,
                at,
            );
            ed.send(
                Event::Mouse(MouseEvent {
                    kind: MouseEventKind::Drag(MouseButton::Left),
                    column: to.0,
                    row: to.1,
                    modifiers: KeyModifiers::NONE,
                }),
                w,
                h,
                at,
            );
            ed.send(
                Event::Mouse(MouseEvent {
                    kind: MouseEventKind::Up(MouseButton::Left),
                    column: to.0,
                    row: to.1,
                    modifiers: KeyModifiers::NONE,
                }),
                w,
                h,
                at,
            );
        };

        let text = "Visit [Example Site](https://example.com) today";
        let link_start = text.find('[').unwrap();
        let link_end = text.find(')').unwrap() + 1;
        let full_link = "[Example Site](https://example.com)";
        let displayed_start = "Visit ".len() as u16; // col 6 ('E')
        let displayed_end = "Visit Example Site".len() as u16; // col 18 (' ' after 'e')

        // 1. Drag start -> end of displayed link text: selects full link
        //    including `[` and copy/paste reproduces the full Markdown link.
        let mut ed = crate::editor::Editor::new(
            vec![Tab::new("doc.md".into(), Document::new(text.into()))],
            false,
        );
        drag(
            &mut ed,
            (displayed_start, 0),
            (displayed_end, 0),
            80,
            10,
            now,
        );
        assert_eq!(
            (ed.tabs[0].selection.anchor, ed.tabs[0].selection.cursor),
            (link_start, link_end)
        );
        assert_eq!(&text[ed.tabs[0].selection.range()], full_link);
        ed.send(
            Event::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            80,
            10,
            now,
        );
        assert_eq!(ed.clipboard.paste().unwrap(), full_link);

        // Shrinking a full link selection by one character with Shift+Left
        // keeps the opening `[` intact and only drops `)`.
        ed.send(
            Event::Key(KeyEvent::new(KeyCode::Left, KeyModifiers::SHIFT)),
            80,
            10,
            now,
        );
        assert_eq!(
            &text[ed.tabs[0].selection.range()],
            "[Example Site](https://example.com"
        );

        // 2. Drag end -> start of displayed link text: places cursor before `[`
        //    (not after `[`), selects the full link, and copies it completely.
        let mut rev = crate::editor::Editor::new(
            vec![Tab::new("doc.md".into(), Document::new(text.into()))],
            false,
        );
        drag(
            &mut rev,
            (displayed_end, 0),
            (displayed_start, 0),
            80,
            10,
            now,
        );
        assert_eq!(
            (rev.tabs[0].selection.anchor, rev.tabs[0].selection.cursor),
            (link_end, link_start)
        );
        assert_eq!(&text[rev.tabs[0].selection.range()], full_link);
        rev.send(
            Event::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            80,
            10,
            now,
        );
        assert_eq!(rev.clipboard.paste().unwrap(), full_link);

        // 3. Partial drag within the displayed label selects only the label
        //    substring without `[` or `](url)`, and dragging back and forth
        //    within one gesture updates the anchor reversibly.
        let mut partial = crate::editor::Editor::new(
            vec![Tab::new("doc.md".into(), Document::new(text.into()))],
            false,
        );
        let mid_col = "Visit Example".len() as u16;
        partial.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: displayed_start,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
            80,
            10,
            now,
        );
        partial.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Drag(MouseButton::Left),
                column: displayed_end,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
            80,
            10,
            now,
        );
        assert_eq!(&text[partial.tabs[0].selection.range()], full_link);
        partial.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Drag(MouseButton::Left),
                column: mid_col,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
            80,
            10,
            now,
        );
        partial.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column: mid_col,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
            80,
            10,
            now,
        );
        assert_eq!(&text[partial.tabs[0].selection.range()], "Example");

        // Dragging the second word `Site` up to the displayed end selects
        // `Site` without trailing `](https://example.com)`.
        let site_col = "Visit Example ".len() as u16;
        let mut site_ed = crate::editor::Editor::new(
            vec![Tab::new("doc.md".into(), Document::new(text.into()))],
            false,
        );
        drag(&mut site_ed, (site_col, 0), (displayed_end, 0), 80, 10, now);
        assert_eq!(&text[site_ed.tabs[0].selection.range()], "Site");

        // Link ending immediately before a backslash hard break: partial drags
        // in both directions select only `Site` (excluding `](url)\`), and full
        // displayed drags in both directions select `[Example Site](url)`.
        let hb_doc = "[Example Site](url)\\\nnext";
        for (from, to, expected) in [
            (8u16, 12u16, "Site"),
            (12u16, 8u16, "Site"),
            (0u16, 12u16, "[Example Site](url)"),
            (12u16, 0u16, "[Example Site](url)"),
        ] {
            let mut hb_ed = crate::editor::Editor::new(
                vec![Tab::new("hb.md".into(), Document::new(hb_doc.into()))],
                false,
            );
            hb_ed.tabs[0].selection = Selection::at(hb_doc.len());
            drag(&mut hb_ed, (from, 0), (to, 0), 80, 10, now);
            assert_eq!(
                &hb_doc[hb_ed.tabs[0].selection.range()],
                expected,
                "from={from} to={to}"
            );
        }

        // Dragging preceding prose up to the start of the link does not steal
        // `[`, and dragging backward from the first displayed character then
        // pressing Shift+Left keeps the anchor before `[`.
        let mut pre_ed = crate::editor::Editor::new(
            vec![Tab::new("doc.md".into(), Document::new(text.into()))],
            false,
        );
        drag(&mut pre_ed, (0, 0), (displayed_start, 0), 80, 10, now);
        assert_eq!(&text[pre_ed.tabs[0].selection.range()], "Visit ");

        let mut back_ed = crate::editor::Editor::new(
            vec![Tab::new("back.md".into(), Document::new(text.into()))],
            false,
        );
        drag(&mut back_ed, (displayed_start, 0), (2, 0), 80, 10, now);
        assert_eq!(&text[back_ed.tabs[0].selection.range()], "sit ");
        back_ed.send(
            Event::Key(KeyEvent::new(KeyCode::Left, KeyModifiers::SHIFT)),
            80,
            10,
            now,
        );
        assert_eq!(&text[back_ed.tabs[0].selection.range()], "isit ");

        // Adjacent spans: dragging backward from `bar` to `o` in `**foo**[bar](url)`
        // selects `o`, and pressing Shift+Left extends to `oo` without `**`.
        let adj = "**foo**[bar](https://example.com)";
        let mut adj_ed = crate::editor::Editor::new(
            vec![Tab::new("adj.md".into(), Document::new(adj.into()))],
            false,
        );
        adj_ed.tabs[0].selection = Selection::at(adj.len());
        drag(&mut adj_ed, (3, 0), (2, 0), 80, 10, now);
        assert_eq!(&adj[adj_ed.tabs[0].selection.range()], "o");
        adj_ed.send(
            Event::Key(KeyEvent::new(KeyCode::Left, KeyModifiers::SHIFT)),
            80,
            10,
            now,
        );
        assert_eq!(&adj[adj_ed.tabs[0].selection.range()], "oo");

        // Alt-clicking the first visible character of a link still reveals it
        // for in-place editing with the cursor right before the label text.
        let mut alt_ed = crate::editor::Editor::new(
            vec![Tab::new("doc.md".into(), Document::new(text.into()))],
            false,
        );
        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
        ] {
            alt_ed.send(
                Event::Mouse(MouseEvent {
                    kind,
                    column: displayed_start,
                    row: 0,
                    modifiers: KeyModifiers::ALT,
                }),
                80,
                10,
                now,
            );
        }
        assert_eq!(alt_ed.tabs[0].selection, Selection::at(link_start + 1));

        // 4. Standalone link: Shift+Home from EOL puts cursor at 0 (before `[`)
        //    and selects the complete link; Shift+Up / Shift+Down onto a link
        //    on an adjacent line keeps `[` balanced.
        let multi = "above\n[Example](https://example.com)\nbelow";
        let mut kb = crate::editor::Editor::new(
            vec![Tab::new("kb.md".into(), Document::new(multi.into()))],
            false,
        );
        let line1_start = multi.find('[').unwrap();
        let line1_end = multi.find(')').unwrap() + 1;
        kb.tabs[0].selection = Selection::at(line1_end);
        kb.send(
            Event::Key(KeyEvent::new(KeyCode::Home, KeyModifiers::SHIFT)),
            80,
            10,
            now,
        );
        assert_eq!(
            (kb.tabs[0].selection.anchor, kb.tabs[0].selection.cursor),
            (line1_end, line1_start)
        );
        assert_eq!(
            &multi[kb.tabs[0].selection.range()],
            "[Example](https://example.com)"
        );

        // Pressing Home from EOL places the collapsed caret before `[`;
        // Shift-clicking inside the label excludes `[`, while Shift-clicking
        // past EOL selects the full link. Repeated Shift-clicks on col 0 from
        // EOL stay idempotent.
        let standalone = "[Example](https://example.com)";
        let mut home_ed = crate::editor::Editor::new(
            vec![Tab::new("home.md".into(), Document::new(standalone.into()))],
            false,
        );
        home_ed.tabs[0].selection = Selection::at(standalone.len());
        home_ed.send(
            Event::Key(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE)),
            80,
            10,
            now,
        );
        assert_eq!(home_ed.tabs[0].selection, Selection::at(0));
        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
        ] {
            home_ed.send(
                Event::Mouse(MouseEvent {
                    kind,
                    column: 2,
                    row: 0,
                    modifiers: KeyModifiers::SHIFT,
                }),
                80,
                10,
                now,
            );
        }
        assert_eq!(&standalone[home_ed.tabs[0].selection.range()], "Ex");

        home_ed.tabs[0].selection = Selection::at(standalone.len());
        home_ed.send(
            Event::Key(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE)),
            80,
            10,
            now,
        );
        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
        ] {
            home_ed.send(
                Event::Mouse(MouseEvent {
                    kind,
                    column: 20,
                    row: 0,
                    modifiers: KeyModifiers::SHIFT,
                }),
                80,
                10,
                now,
            );
        }
        assert_eq!(&standalone[home_ed.tabs[0].selection.range()], standalone);

        home_ed.tabs[0].selection = Selection::at(standalone.len());
        for _ in 0..2 {
            for kind in [
                MouseEventKind::Down(MouseButton::Left),
                MouseEventKind::Up(MouseButton::Left),
            ] {
                home_ed.send(
                    Event::Mouse(MouseEvent {
                        kind,
                        column: 0,
                        row: 0,
                        modifiers: KeyModifiers::SHIFT,
                    }),
                    80,
                    10,
                    now,
                );
            }
            assert_eq!(
                (
                    home_ed.tabs[0].selection.anchor,
                    home_ed.tabs[0].selection.cursor
                ),
                (standalone.len(), 0)
            );
            assert_eq!(&standalone[home_ed.tabs[0].selection.range()], standalone);
        }

        // Once a partial Shift-click reveals a link, a subsequent separate
        // Shift+Home extends from the now-visible anchor without jumping it
        // across visible delimiters.
        home_ed.tabs[0].selection = Selection::at(standalone.len());
        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
        ] {
            home_ed.send(
                Event::Mouse(MouseEvent {
                    kind,
                    column: 3,
                    row: 0,
                    modifiers: KeyModifiers::SHIFT,
                }),
                80,
                10,
                now,
            );
        }
        assert_eq!(&standalone[home_ed.tabs[0].selection.range()], "mple");
        home_ed.send(
            Event::Key(KeyEvent::new(KeyCode::Home, KeyModifiers::SHIFT)),
            80,
            10,
            now,
        );
        assert_eq!(&standalone[home_ed.tabs[0].selection.range()], "[Example");

        // Shift+Down from row 0 col 0 stops before `[`, and Shift+Up from
        // row 2 col 0 includes `[`.
        kb.tabs[0].selection = Selection::at(0);
        kb.send(
            Event::Key(KeyEvent::new(KeyCode::Down, KeyModifiers::SHIFT)),
            80,
            10,
            now,
        );
        assert_eq!(&multi[kb.tabs[0].selection.range()], "above\n");

        let below_start = multi.find("below").unwrap();
        kb.tabs[0].selection = Selection::at(below_start);
        kb.send(
            Event::Key(KeyEvent::new(KeyCode::Up, KeyModifiers::SHIFT)),
            80,
            10,
            now,
        );
        assert_eq!(
            (kb.tabs[0].selection.anchor, kb.tabs[0].selection.cursor),
            (below_start, line1_start)
        );
        assert_eq!(
            &multi[kb.tabs[0].selection.range()],
            "[Example](https://example.com)\n"
        );

        // 5. Partial selection anchored inside a link reveals the link syntax
        //    even when the cursor is outside the link.
        let partial_page = crate::layout::test_selected_layout(
            text,
            Selection {
                anchor: text.find("Site").unwrap(),
                cursor: text.len(),
                drag_reveal: None,
            },
            80,
            10,
            false,
        );
        let partial_row: String = partial_page.rows[0].glyphs.iter().map(|g| g.text).collect();
        assert_eq!(partial_row, text);

        // 6. Autolink, reference link, HTML link, and table link all select
        //    their full syntax cleanly in both directions.
        for (doc, from_col, to_col, expected) in [
            (
                "Go <https://example.com> now",
                3u16,
                22u16,
                "<https://example.com>",
            ),
            (
                "See [docs][r] now\n\n[r]: https://example.com",
                4,
                8,
                "[docs][r]",
            ),
            (
                "See <a href=\"https://example.com\">docs</a> now",
                4,
                8,
                "<a href=\"https://example.com\">docs</a>",
            ),
            (
                "| [docs](https://example.com) |\n| --- |\n| longer cell |\n",
                1,
                5,
                "[docs](https://example.com)",
            ),
        ] {
            for (a, b) in [(from_col, to_col), (to_col, from_col)] {
                let mut e = crate::editor::Editor::new(
                    vec![Tab::new("forms.md".into(), Document::new(doc.into()))],
                    false,
                );
                // Put cursor at EOF so row 0 is collapsed.
                e.tabs[0].selection = Selection::at(doc.len());
                e.tabs[0].top = crate::layout::Anchor::at_offset(0);
                e.follow = false;
                drag(&mut e, (a, 0), (b, 0), 80, 10, now);
                assert_eq!(
                    &doc[e.tabs[0].selection.range()],
                    expected,
                    "doc={doc:?} from={a} to={b}"
                );
            }
        }

        // 7. Drag-scrolling offscreen from the first displayed character of a
        //    link preserves its opening `[` even after line 0 leaves the layout
        //    window.
        let mut long_doc = String::from("[Top](https://example.com)\n");
        for i in 0..50 {
            long_doc.push_str(&format!("line {i:02}\n"));
        }
        let mut scroll_ed = crate::editor::Editor::new(
            vec![Tab::new("long.md".into(), Document::new(long_doc.clone()))],
            false,
        );
        scroll_ed.tabs[0].selection = Selection::at(long_doc.len());
        scroll_ed.tabs[0].top = crate::layout::Anchor::at_offset(0);
        scroll_ed.follow = false;
        let mut t = now;
        scroll_ed.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 0,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
            40,
            6,
            t,
        );
        for _ in 0..40 {
            scroll_ed.send(
                Event::Mouse(MouseEvent {
                    kind: MouseEventKind::Drag(MouseButton::Left),
                    column: 4,
                    row: 5,
                    modifiers: KeyModifiers::NONE,
                }),
                40,
                6,
                t,
            );
            t += crate::selection::DRAG_SCROLL_INTERVAL;
        }
        scroll_ed.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column: 4,
                row: 5,
                modifiers: KeyModifiers::NONE,
            }),
            40,
            6,
            t,
        );
        assert!(scroll_ed.tabs[0].top.offset > 100);
        assert_eq!(scroll_ed.tabs[0].selection.anchor, 0);
        assert!(
            long_doc[scroll_ed.tabs[0].selection.range()]
                .starts_with("[Top](https://example.com)\n")
        );

        // Nested multiline emphasis enclosing a link on line 0: scrolling the
        // link out of the layout window while staying inside the emphasis must
        // still preserve the link's opening `[`.
        let mut nested_long = String::from("**before [Top](https://example.com)\n");
        for i in 0..50 {
            nested_long.push_str(&format!("emph line {i:02}\n"));
        }
        nested_long.push_str("tail**");
        let top_link_start = nested_long.find("[Top]").unwrap();
        let mut nested_scroll = crate::editor::Editor::new(
            vec![Tab::new(
                "nested_long.md".into(),
                Document::new(nested_long.clone()),
            )],
            false,
        );
        nested_scroll.tabs[0].selection = Selection::at(nested_long.len());
        nested_scroll.tabs[0].top = crate::layout::Anchor::at_offset(0);
        nested_scroll.follow = false;
        let mut nt = now;
        // Displayed row 0 is "before Top" -> 'T' is at column 7.
        nested_scroll.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 7,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
            40,
            6,
            nt,
        );
        for _ in 0..35 {
            nested_scroll.send(
                Event::Mouse(MouseEvent {
                    kind: MouseEventKind::Drag(MouseButton::Left),
                    column: 4,
                    row: 5,
                    modifiers: KeyModifiers::NONE,
                }),
                40,
                6,
                nt,
            );
            nt += crate::selection::DRAG_SCROLL_INTERVAL;
        }
        nested_scroll.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column: 4,
                row: 5,
                modifiers: KeyModifiers::NONE,
            }),
            40,
            6,
            nt,
        );
        assert!(nested_scroll.tabs[0].top.offset > 100);
        assert_eq!(nested_scroll.tabs[0].selection.anchor, top_link_start);
        assert!(
            nested_long[nested_scroll.tabs[0].selection.range()]
                .starts_with("[Top](https://example.com)\n")
        );

        // 8. Combining marks adjacent to hidden link delimiters never split a
        //    grapheme cluster on Shift-click or partial drag.
        let comb_open = "[\u{301}abc](url)";
        let mut comb_ed = crate::editor::Editor::new(
            vec![Tab::new("c1.md".into(), Document::new(comb_open.into()))],
            false,
        );
        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
        ] {
            comb_ed.send(
                Event::Mouse(MouseEvent {
                    kind,
                    column: 2, // 'c' in displayed "abc"
                    row: 0,
                    modifiers: KeyModifiers::SHIFT,
                }),
                80,
                10,
                now,
            );
        }
        assert_eq!(&comb_open[comb_ed.tabs[0].selection.range()], "ab");

        let comb_close = "[abc](url)\u{301} xyz";
        let mut comb_close_ed = crate::editor::Editor::new(
            vec![Tab::new("c2.md".into(), Document::new(comb_close.into()))],
            false,
        );
        comb_close_ed.tabs[0].selection = Selection::at(comb_close.len());
        drag(&mut comb_close_ed, (1, 0), (3, 0), 80, 10, now);
        assert_eq!(&comb_close[comb_close_ed.tabs[0].selection.range()], "bc");

        // A link whose entire label is a combining mark merged with `[` has no
        // visible text; selecting `a` up to the following space excludes both
        // delimiters instead of leaving `[\u{301}` selected.
        let comb_only = "a[\u{301}](url) b";
        for (from, to) in [(0u16, 1u16), (1u16, 0u16)] {
            let mut comb_only_ed = crate::editor::Editor::new(
                vec![Tab::new("c3.md".into(), Document::new(comb_only.into()))],
                false,
            );
            comb_only_ed.tabs[0].selection = Selection::at(comb_only.len());
            drag(&mut comb_only_ed, (from, 0), (to, 0), 80, 10, now);
            assert_eq!(&comb_only[comb_only_ed.tabs[0].selection.range()], "a");
        }

        // Nested empty link immediately after a hidden opening delimiter
        // (`a **[\u{301}](x)bar** z`, rendered as `a bar z`): dragging between
        // `a` and `b` in either direction stops before `**`, and dragging
        // across `bar` in either direction selects the complete bold span.
        let nested_empty = "a **[\u{301}](x)bar** z";
        for (from, to, expected) in [
            (0u16, 2u16, "a "),
            (2u16, 0u16, "a "),
            (2u16, 5u16, "**[\u{301}](x)bar**"),
            (5u16, 2u16, "**[\u{301}](x)bar**"),
        ] {
            let mut ne_ed = crate::editor::Editor::new(
                vec![Tab::new("c4.md".into(), Document::new(nested_empty.into()))],
                false,
            );
            ne_ed.tabs[0].selection = Selection::at(nested_empty.len());
            drag(&mut ne_ed, (from, 0), (to, 0), 80, 10, now);
            assert_eq!(
                &nested_empty[ne_ed.tabs[0].selection.range()],
                expected,
                "from={from} to={to}"
            );
        }

        // 9. Backward drag-scroll from the displayed end of a line ending in a
        //    hidden backslash hard break preserves the stripped hard-break
        //    boundary even after the starting line scrolls out of the window.
        let mut hb_scroll_doc = String::new();
        for i in 0..50 {
            hb_scroll_doc.push_str(&format!("row {i:02}\n"));
        }
        let hb_line_start = hb_scroll_doc.len();
        hb_scroll_doc.push_str("tail\\\nend");
        let hb_before_slash = hb_line_start + "tail".len();
        let mut hb_scroll_ed = crate::editor::Editor::new(
            vec![
                Tab::new("hb_scroll.md".into(), Document::new(hb_scroll_doc.clone())),
                Tab::new("other.md".into(), Document::new("other".into())),
            ],
            false,
        );
        // Position cursor at offset 0 (so `tail\` on row 50 is collapsed),
        // scrolled to show the bottom of the file (row 0 = tab bar, rows
        // 1..=4 = body, row 5 = status bar).
        hb_scroll_ed.tabs[0].top = crate::layout::Anchor::at_offset(hb_line_start - 14);
        hb_scroll_ed.follow = false;
        let mut ht = now;
        // Displayed body rows: row 1 = "row 48", row 2 = "row 49",
        // row 3 = "tail" (cols 0..4, displayed end at col 4), row 4 = "end".
        // Screen row for "tail" is 1 (tab bar) + 2 = 3.
        hb_scroll_ed.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 4,
                row: 3,
                modifiers: KeyModifiers::NONE,
            }),
            40,
            6,
            ht,
        );
        for _ in 0..55 {
            hb_scroll_ed.send(
                Event::Mouse(MouseEvent {
                    kind: MouseEventKind::Drag(MouseButton::Left),
                    column: 0,
                    row: 0, // tab bar -> drag-scroll up
                    modifiers: KeyModifiers::NONE,
                }),
                40,
                6,
                ht,
            );
            ht += crate::selection::DRAG_SCROLL_INTERVAL;
        }
        hb_scroll_ed.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column: 0,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
            40,
            6,
            ht,
        );
        assert_eq!(hb_scroll_ed.tabs[0].top.offset, 0);
        assert_eq!(hb_scroll_ed.tabs[0].selection.anchor, hb_before_slash);
        assert!(hb_scroll_doc[hb_scroll_ed.tabs[0].selection.range()].ends_with("tail"));

        // 10. Pressing Home and Shift-clicking after `b` in
        //     `**[\u{301}](x)bar**` skips both `**` and the invisible link,
        //     selecting only `b` (matching dragging over `b`).
        let empty_home = "**[\u{301}](x)bar**";
        let mut empty_home_ed = crate::editor::Editor::new(
            vec![Tab::new("eh.md".into(), Document::new(empty_home.into()))],
            false,
        );
        empty_home_ed.tabs[0].selection = Selection::at(empty_home.len());
        empty_home_ed.send(
            Event::Key(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE)),
            80,
            10,
            now,
        );
        assert_eq!(empty_home_ed.tabs[0].selection, Selection::at(0));
        empty_home_ed.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 1, // right after displayed `b`
                row: 0,
                modifiers: KeyModifiers::SHIFT,
            }),
            80,
            10,
            now,
        );
        empty_home_ed.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column: 1,
                row: 0,
                modifiers: KeyModifiers::SHIFT,
            }),
            80,
            10,
            now,
        );
        assert_eq!(&empty_home[empty_home_ed.tabs[0].selection.range()], "b");

        // 11. Scrolling away with the mouse wheel and Shift-clicking inside a
        //     multiline collapsed emphasis span resolves the offscreen anchor
        //     (skipping the opening `**` for a partial selection, and keeping
        //     it for a full selection through the closing `**`).
        let mut wheel_doc = String::from("**start\n");
        for i in 0..50 {
            wheel_doc.push_str(&format!("row {i:02}\n"));
        }
        wheel_doc.push_str("end**");
        let mut wheel_ed = crate::editor::Editor::new(
            vec![Tab::new(
                "wheel.md".into(),
                Document::new(wheel_doc.clone()),
            )],
            false,
        );
        // Cursor starts at 0 (before `**`), so the multiline bold span is
        // collapsed. Scroll down until the bottom of the file is visible.
        for _ in 0..25 {
            wheel_ed.send(
                Event::Mouse(MouseEvent {
                    kind: MouseEventKind::ScrollDown,
                    column: 0,
                    row: 0,
                    modifiers: KeyModifiers::NONE,
                }),
                40,
                6,
                now,
            );
        }
        assert!(wheel_ed.tabs[0].top.offset > "**start\n".len());
        // Shift-click strictly inside the multiline span (row 1 = "row 48",
        // col 3): shrinks the offscreen anchor past opening `**`.
        wheel_ed.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 3,
                row: 1,
                modifiers: KeyModifiers::SHIFT,
            }),
            40,
            6,
            now,
        );
        wheel_ed.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column: 3,
                row: 1,
                modifiers: KeyModifiers::SHIFT,
            }),
            40,
            6,
            now,
        );
        assert_eq!(wheel_ed.tabs[0].selection.anchor, 2);
        assert!(wheel_doc[wheel_ed.tabs[0].selection.range()].starts_with("start\n"));

        // 12. Collapsed links whose destination or title spans multiple lines
        //     (`[abc](url\n "title") rest` and `[abc](\nurl) rest`): dragging
        //     across `abc` in either direction selects the complete link (never
        //     broken `abc](url`), dragging a suffix like `bc` selects only
        //     `bc`, and dragging from row 0's end across ` rest` skips the
        //     hidden closing delimiter.
        for (doc, full_link) in [
            ("[abc](url\n \"title\") rest", "[abc](url\n \"title\")"),
            ("[abc](\nurl) rest", "[abc](\nurl)"),
        ] {
            for (from, to, expected) in [
                ((0u16, 0u16), (3u16, 0u16), full_link),
                ((3u16, 0u16), (0u16, 0u16), full_link),
                ((1u16, 0u16), (3u16, 0u16), "bc"),
                ((3u16, 0u16), (1u16, 0u16), "bc"),
                ((3u16, 0u16), (5u16, 1u16), " rest"),
            ] {
                let mut ml_ed = crate::editor::Editor::new(
                    vec![Tab::new("ml.md".into(), Document::new(doc.into()))],
                    false,
                );
                ml_ed.tabs[0].selection = Selection::at(doc.len());
                drag(&mut ml_ed, from, to, 80, 10, now);
                assert_eq!(
                    &doc[ml_ed.tabs[0].selection.range()],
                    expected,
                    "doc={doc:?} from={from:?} to={to:?}"
                );
            }
        }

        // 13. Wrapped closed table rows: Shift+End stops at that visual row's
        //     logical end, and Shift+Down from `alpha` to `beta` selects `alpha
        //     ` rather than collapsing on the repeated cell divider.
        let wrapped_table = "| ID | Notes |\n| --- | --- |\n| 1 | alpha beta gamma |";
        let alpha = wrapped_table.find("alpha").unwrap();
        let beta = wrapped_table.find("beta").unwrap();
        let mut wt_ed = crate::editor::Editor::new(
            vec![Tab::new(
                "wt.md".into(),
                Document::new(wrapped_table.into()),
            )],
            false,
        );
        wt_ed.tabs[0].selection = Selection::at(beta);
        wt_ed.send(
            Event::Key(KeyEvent::new(KeyCode::End, KeyModifiers::SHIFT)),
            16,
            24,
            now,
        );
        assert_eq!(&wrapped_table[wt_ed.tabs[0].selection.range()], "beta");
        wt_ed.tabs[0].selection = Selection::at(alpha);
        wt_ed.send(
            Event::Key(KeyEvent::new(KeyCode::Down, KeyModifiers::SHIFT)),
            16,
            24,
            now,
        );
        assert_eq!(&wrapped_table[wt_ed.tabs[0].selection.range()], "alpha ");

        // 14. Shift+Down from column 0 above a collapsed `<details>` block
        //     stops before `<details>` instead of swallowing the hidden block.
        let details_doc = "before\n<details>\n<summary>Info</summary>\nsecret\n</details>\nafter";
        let mut det_ed = crate::editor::Editor::new(
            vec![Tab::new("det.md".into(), Document::new(details_doc.into()))],
            false,
        );
        det_ed.tabs[0].selection = Selection::at(0);
        det_ed.send(
            Event::Key(KeyEvent::new(KeyCode::Down, KeyModifiers::SHIFT)),
            80,
            10,
            now,
        );
        assert_eq!(&details_doc[det_ed.tabs[0].selection.range()], "before\n");

        // 15. Dragging across an inline image followed by a combining mark
        //     keeps the combining mark attached (never splits the grapheme).
        let img_comb = "![a](b.png)\u{0301} next";
        let img_comb_end = "![a](b.png)\u{0301}".len();
        let ic_width = "[img: a]".len() as u16;
        for (from, to) in [(0u16, ic_width), (ic_width, 0u16)] {
            let mut ic_ed = crate::editor::Editor::new(
                vec![Tab::new("ic.md".into(), Document::new(img_comb.into()))],
                false,
            );
            ic_ed.tabs[0].selection = Selection::at(img_comb.len());
            drag(&mut ic_ed, (from, 0), (to, 0), 80, 10, now);
            assert_eq!(
                &img_comb[ic_ed.tabs[0].selection.range()],
                &img_comb[..img_comb_end]
            );
        }
    }

    #[test]
    fn up_down_stops_on_hidden_html_container_lines_and_row_zero_reveals_container() {
        use std::num::NonZeroU16;

        use crate::ProseConfig;
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let send_key = |ed: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            ed.send(Event::Key(KeyEvent::new(code, mods)), 80, 12, now);
        };
        let render_state = |ed: &mut crate::editor::Editor, width: u16, height: u16| {
            let view = crate::layout::View {
                width,
                height,
                kitty: ed.kitty,
                explicit_width: ed.explicit_width,
                prose: ed.prose.mode(),
            };
            let tab = &ed.tabs[0];
            let tree = tab.document.tree();
            let window = view.window_with_state(
                &tab.document.text,
                tree,
                tab.selection.cursor,
                tab.stable_image_preview.as_ref(),
                &tab.details_open,
            );
            let mut img_ctx = crate::layout::ImageContext {
                store: &mut ed.images,
                base_dir: tab.path.as_deref().and_then(std::path::Path::parent),
                cell: ed.cell,
                revealed_inline: tab.revealed_inline_image,
                stable_preview: tab.stable_image_preview.as_ref(),
                kitty_graphics: ed.kitty_graphics,
                theme: ed.theme,
            };
            let details_ctx = crate::layout::DetailsContext {
                open: &tab.details_open,
                revealed: tab.revealed_details,
            };
            let mut page = view.page_with_state(
                &window,
                tree,
                tab.selection,
                Default::default(),
                Some(&mut img_ctx),
                Some(&details_ctx),
                None,
            );
            page.prefer_hint(tab.preferred_caret, tab.selection.cursor);
            let top = page.follow(page.resolve(tab.top), height);
            (crate::layout::row_texts(&page), page.caret, top)
        };

        // 1. Mid-document container: Up/Down stops on opening and closing tag
        //    lines and reveals them without needing Left/Right arrows.
        let mid = "before\n<div align=\"center\">\nHello\n</div>\nafter";
        let open_start = mid.find("<div").unwrap();
        let hello_start = mid.find("Hello").unwrap();
        let close_start = mid.find("</div>").unwrap();
        let after_start = mid.find("after").unwrap();
        let mut ed = crate::editor::Editor::new(
            vec![Tab::new("mid.md".into(), Document::new(mid.into()))],
            false,
        );
        ed.tabs[0].selection = Selection::at(2); // "be|fore"
        let (rows, _, _) = render_state(&mut ed, 80, 10);
        assert_eq!(rows, vec!["before", "Hello", "after"]);

        // Down from "be|fore" stops at column 2 on `<div align="center">`.
        send_key(&mut ed, KeyCode::Down, KeyModifiers::NONE);
        assert_eq!(ed.tabs[0].selection.cursor, open_start + 2);
        let (rows, caret, _) = render_state(&mut ed, 80, 10);
        assert_eq!(
            rows,
            vec![
                "before",
                "<div align=\"center\">",
                "Hello",
                "</div>",
                "after"
            ]
        );
        assert_eq!(caret, (1, 2));

        // Down again moves into `Hello`, hiding the tags again.
        send_key(&mut ed, KeyCode::Down, KeyModifiers::NONE);
        assert_eq!(ed.tabs[0].selection.cursor, hello_start);
        let (rows, _, _) = render_state(&mut ed, 80, 10);
        assert_eq!(rows, vec!["before", "Hello", "after"]);

        // Down from `Hello` stops on `</div>` and reveals both tags.
        send_key(&mut ed, KeyCode::Down, KeyModifiers::NONE);
        assert!(
            (close_start..=close_start + "</div>".len()).contains(&ed.tabs[0].selection.cursor)
        );
        let (rows, _, _) = render_state(&mut ed, 80, 10);
        assert_eq!(
            rows,
            vec![
                "before",
                "<div align=\"center\">",
                "Hello",
                "</div>",
                "after"
            ]
        );

        // Down again moves to `after`, hiding both tags.
        send_key(&mut ed, KeyCode::Down, KeyModifiers::NONE);
        assert!(ed.tabs[0].selection.cursor >= after_start);
        let (rows, _, _) = render_state(&mut ed, 80, 10);
        assert_eq!(rows, vec!["before", "Hello", "after"]);

        // Up from `after` stops on `</div>`, then `Hello`, then `<div ...>`,
        // then `before`.
        send_key(&mut ed, KeyCode::Up, KeyModifiers::NONE);
        assert!(
            (close_start..=close_start + "</div>".len()).contains(&ed.tabs[0].selection.cursor)
        );
        send_key(&mut ed, KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(ed.tabs[0].selection.cursor, hello_start);
        send_key(&mut ed, KeyCode::Up, KeyModifiers::NONE);
        assert!(
            (open_start..=open_start + "<div align=\"center\">".len())
                .contains(&ed.tabs[0].selection.cursor)
        );
        send_key(&mut ed, KeyCode::Up, KeyModifiers::NONE);
        assert!(ed.tabs[0].selection.cursor <= "before".len());

        // Centered prose mode maps column relative to `prose_margin`.
        ed.prose = ProseConfig {
            centered: true,
            line_wrap: NonZeroU16::new(40).unwrap(),
        };
        ed.tabs[0].selection = Selection::at(2); // "be|fore" at prose_margin + 2
        send_key(&mut ed, KeyCode::Down, KeyModifiers::NONE);
        assert_eq!(ed.tabs[0].selection.cursor, open_start + 2);
        ed.prose = ProseConfig {
            centered: false,
            line_wrap: NonZeroU16::new(80).unwrap(),
        };

        // 2. Shift+Down extends selection across visible rows without getting
        //    stuck on hidden container lines, preserving balanced selection.
        ed.tabs[0].selection = Selection::at(hello_start);
        send_key(&mut ed, KeyCode::Down, KeyModifiers::SHIFT);
        assert!(ed.tabs[0].selection.cursor >= after_start);

        // 3. Container starting at row 0: moving Up onto row 0 reveals the
        //    opening tag AND keeps row 0 visible in the viewport (`top == 0`).
        let top_div = "<div align=\"center\">\nLine 1\nLine 2\n</div>\nafter";
        let line1 = top_div.find("Line 1").unwrap();
        let line2 = top_div.find("Line 2").unwrap();
        let top_close = top_div.find("</div>").unwrap();
        let mut top_ed = crate::editor::Editor::new(
            vec![Tab::new("top.md".into(), Document::new(top_div.into()))],
            false,
        );
        top_ed.tabs[0].selection = Selection::at(line2);
        top_ed.tabs[0].top = crate::layout::Anchor::at_offset(line1);
        let (rows, _, top) = render_state(&mut top_ed, 80, 10);
        assert_eq!(rows, vec!["Line 1", "Line 2", "after"]);
        assert_eq!(top, 0);

        send_key(&mut top_ed, KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(top_ed.tabs[0].selection.cursor, line1);
        let (rows, caret, top) = render_state(&mut top_ed, 80, 10);
        assert_eq!(
            rows,
            vec![
                "<div align=\"center\">",
                "Line 1",
                "Line 2",
                "</div>",
                "after"
            ]
        );
        assert_eq!(caret.0, 1);
        assert_eq!(top, 0);

        send_key(&mut top_ed, KeyCode::Up, KeyModifiers::NONE);
        assert!(top_ed.tabs[0].selection.cursor < line1);
        let (_, caret, top) = render_state(&mut top_ed, 80, 10);
        assert_eq!(caret.0, 0);
        assert_eq!(top, 0);

        top_ed.tabs[0].selection = Selection::at(line2);
        send_key(&mut top_ed, KeyCode::Down, KeyModifiers::NONE);
        assert!(
            (top_close..=top_close + "</div>".len()).contains(&top_ed.tabs[0].selection.cursor)
        );

        // 4. Nested containers at row 0 and mid-document stop on every tag in
        //    document order.
        let nested_top = "<div>\n<p>\nHello\n</p>\n</div>\nafter";
        let nt_hello = nested_top.find("Hello").unwrap();
        let nt_p = nested_top.find("<p>").unwrap();
        let nt_p_close = nested_top.find("</p>").unwrap();
        let nt_div_close = nested_top.find("</div>").unwrap();
        let nt_after = nested_top.find("after").unwrap();
        let mut nt_ed = crate::editor::Editor::new(
            vec![Tab::new("nt.md".into(), Document::new(nested_top.into()))],
            false,
        );
        nt_ed.tabs[0].selection = Selection::at(nt_after);
        let (rows, _, _) = render_state(&mut nt_ed, 80, 10);
        assert_eq!(rows, vec!["Hello", "after"]);
        send_key(&mut nt_ed, KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(nt_ed.tabs[0].selection.cursor, nt_div_close);
        send_key(&mut nt_ed, KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(nt_ed.tabs[0].selection.cursor, nt_p_close);
        send_key(&mut nt_ed, KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(nt_ed.tabs[0].selection.cursor, nt_hello);
        let (rows, _, top) = render_state(&mut nt_ed, 80, 10);
        assert_eq!(
            rows,
            vec!["<div>", "<p>", "Hello", "</p>", "</div>", "after"]
        );
        assert_eq!(top, 0);
        send_key(&mut nt_ed, KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(nt_ed.tabs[0].selection.cursor, nt_p);
        let (rows, _, top) = render_state(&mut nt_ed, 80, 10);
        assert_eq!(
            rows,
            vec!["<div>", "<p>", "Hello", "</p>", "</div>", "after"]
        );
        assert_eq!(top, 0);
        send_key(&mut nt_ed, KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(nt_ed.tabs[0].selection.cursor, 0);

        let nested_mid = "before\n<div>\n<p>\nHello\n</p>\n</div>\nafter";
        let nm_div = nested_mid.find("<div>").unwrap();
        let nm_p = nested_mid.find("<p>").unwrap();
        let nm_hello = nested_mid.find("Hello").unwrap();
        let nm_p_close = nested_mid.find("</p>").unwrap();
        let nm_div_close = nested_mid.find("</div>").unwrap();
        let nm_after = nested_mid.find("after").unwrap();
        let mut nm_ed = crate::editor::Editor::new(
            vec![Tab::new("nm.md".into(), Document::new(nested_mid.into()))],
            false,
        );
        nm_ed.tabs[0].selection = Selection::at(0);
        for expected in [nm_div, nm_p, nm_hello, nm_p_close, nm_div_close, nm_after] {
            send_key(&mut nm_ed, KeyCode::Down, KeyModifiers::NONE);
            assert_eq!(nm_ed.tabs[0].selection.cursor, expected);
        }
        for expected in [nm_div_close, nm_p_close, nm_hello, nm_p, nm_div, 0] {
            send_key(&mut nm_ed, KeyCode::Up, KeyModifiers::NONE);
            assert_eq!(nm_ed.tabs[0].selection.cursor, expected);
        }

        // 5. Closing container tag at EOF without a trailing newline is
        //    reachable by pressing Down from the last visible row.
        let eof_div = "before\n<div>\nHello\n</div>";
        let eof_hello = eof_div.find("Hello").unwrap();
        let eof_close = eof_div.find("</div>").unwrap();
        let mut eof_ed = crate::editor::Editor::new(
            vec![Tab::new("eof.md".into(), Document::new(eof_div.into()))],
            false,
        );
        eof_ed.tabs[0].selection = Selection::at(eof_hello);
        send_key(&mut eof_ed, KeyCode::Down, KeyModifiers::NONE);
        assert_eq!(eof_ed.tabs[0].selection.cursor, eof_close);
        let (rows, _, _) = render_state(&mut eof_ed, 80, 10);
        assert_eq!(rows, vec!["before", "<div>", "Hello", "</div>"]);

        // 6. Indented mixed-line container at row 0 reveals when resting on
        //    leading whitespace (bytes 0 and 1) or anywhere on line 0, and
        //    stops on `</p>` when moving Up from below.
        let mixed_top = "  <p>Hello\n</p>\nafter";
        let mixed_close = mixed_top.find("</p>").unwrap();
        let mixed_after = mixed_top.find("after").unwrap();
        let mut mixed_ed = crate::editor::Editor::new(
            vec![Tab::new("mx.md".into(), Document::new(mixed_top.into()))],
            false,
        );
        mixed_ed.tabs[0].selection = Selection::at(mixed_after);
        let (rows, _, _) = render_state(&mut mixed_ed, 80, 10);
        assert_eq!(rows, vec!["  Hello", "after"]);
        send_key(&mut mixed_ed, KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(mixed_ed.tabs[0].selection.cursor, mixed_close);
        let (rows, _, _) = render_state(&mut mixed_ed, 80, 10);
        assert_eq!(rows, vec!["  <p>Hello", "</p>", "after"]);
        for pos in [0, 1, mixed_top.find("llo").unwrap()] {
            mixed_ed.tabs[0].selection = Selection::at(pos);
            let (rows, _, _) = render_state(&mut mixed_ed, 80, 10);
            assert_eq!(rows, vec!["  <p>Hello", "</p>", "after"]);
        }

        // 7. Setext underlines and containers inside collapsed `<details>` are
        //    not treated as hidden HTML container stops.
        let setext = "Title\n===\nafter";
        let mut sx_ed = crate::editor::Editor::new(
            vec![Tab::new("sx.md".into(), Document::new(setext.into()))],
            false,
        );
        sx_ed.tabs[0].selection = Selection::at(setext.find("after").unwrap());
        send_key(&mut sx_ed, KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(sx_ed.tabs[0].selection.cursor, 0);

        let folded =
            "before\n<details>\n<summary>Fold</summary>\n<div>\ninner\n</div>\n</details>\nafter";
        let folded_details = folded.find("<details>").unwrap();
        let folded_after = folded.find("after").unwrap();
        let mut fd_ed = crate::editor::Editor::new(
            vec![Tab::new("fd.md".into(), Document::new(folded.into()))],
            false,
        );
        fd_ed.tabs[0].selection = Selection::at(0);
        send_key(&mut fd_ed, KeyCode::Down, KeyModifiers::NONE);
        assert_eq!(fd_ed.tabs[0].selection.cursor, folded_details);
        send_key(&mut fd_ed, KeyCode::Down, KeyModifiers::NONE);
        assert_eq!(fd_ed.tabs[0].selection.cursor, folded_after);

        // 8. Revealed block image preview rows do not block stopping on a
        //    hidden `</div>` directly after the image.
        let dir = tempfile::tempdir().unwrap();
        let img_path = dir.path().join("logo.png");
        write_test_png(&img_path, 100, 40, [40, 80, 120, 255]);
        let img_div = "before\n<div>\n<img src=\"logo.png\" alt=\"Logo\" />\n</div>\nafter";
        let img_line = img_div.find("<img").unwrap();
        let img_close = img_div.find("</div>").unwrap();
        let mut img_ed = crate::editor::Editor::new(
            vec![Tab::new(
                dir.path().join("img.md"),
                Document::new(img_div.into()),
            )],
            true,
        );
        img_ed.images = crate::images::ImageStore::synchronous();
        img_ed.kitty_graphics = true;
        img_ed.tabs[0].selection = Selection::at(img_line);
        send_key(&mut img_ed, KeyCode::Down, KeyModifiers::NONE);
        assert_eq!(img_ed.tabs[0].selection.cursor, img_close);

        // 9. Wrapped first line in a leading row-0 container keeps tags
        //    revealed across line 1 (source-line-0 rule), while `Page::follow`
        //    only pulls `top` back to 0 when the caret is on visual row 0.
        let wrap_top = "<div>\nalpha beta gamma delta epsilon zeta\n</div>";
        let wt_alpha = wrap_top.find("alpha").unwrap();
        let wt_gamma = wrap_top.find("gamma").unwrap();
        let wt_zeta = wrap_top.find("zeta").unwrap();
        let mut wt_ed = crate::editor::Editor::new(
            vec![Tab::new("wt_top.md".into(), Document::new(wrap_top.into()))],
            false,
        );
        wt_ed.tabs[0].selection = Selection::at(wt_zeta);
        wt_ed.tabs[0].top = crate::layout::Anchor::at_offset(wt_zeta);
        let (rows, caret, top) = render_state(&mut wt_ed, 16, 3);
        assert_eq!(
            rows,
            vec![
                "<div>",
                "alpha beta",
                "gamma delta",
                "epsilon zeta",
                "</div>"
            ]
        );
        assert_eq!(caret.0, 3);
        // On wrapped continuation row 2 (`epsilon zeta`), `follow` does not
        // yank `top` back to row 0.
        assert!(
            top >= 1,
            "expected wrapped continuation not to yank top to 0, got {top}"
        );

        // Moving onto visual row 0 (`alpha`) pulls `top` to 0 so `<div>` shows.
        wt_ed.tabs[0].selection = Selection::at(wt_gamma);
        wt_ed.tabs[0].top = crate::layout::Anchor::at_offset(wt_alpha);
        wt_ed.send(
            Event::Key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE)),
            16,
            6,
            now,
        );
        assert_eq!(wt_ed.tabs[0].selection.cursor, wt_alpha);
        let (_, caret, top) = render_state(&mut wt_ed, 16, 6);
        assert_eq!(caret, (1, 0));
        assert_eq!(top, 0);

        // 10. Scrolling far below row 0 (`window.start > 0`) while the cursor
        //     stays on line 1 keeps the closing `</div>` revealed.
        let mut long_div = String::from("<div>\nfirst line\n");
        for i in 0..80 {
            long_div.push_str(&format!("line {i}\n"));
        }
        long_div.push_str("</div>\nend");
        let long_tree = crate::markdown::test_tree(&long_div);
        let tail_start = long_div.find("line 70").unwrap();
        let md_tail = crate::markdown::viewport_markdown(
            &long_tree,
            &long_div[tail_start..],
            tail_start..long_div.len(),
            long_div.find("first").unwrap(),
            long_div.find("first").unwrap(),
            None,
            false,
            None,
            &crate::theme::DEFAULT_THEME,
        );
        assert!(
            md_tail.hidden_lines.is_empty(),
            "closing </div> must remain revealed when scrolled away from row 0"
        );
    }
}
