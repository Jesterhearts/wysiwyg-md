use std::fs;
use std::path::Path;

use super::Editor;
use crate::cli::startup_path_key;
use crate::document::Document;
use crate::navigation::Direction;
use crate::navigation::Location;
use crate::tabs::Tab;
use crate::tabs::TabId;

pub(super) fn tab_location(tab: &Tab) -> Location {
    Location {
        tab_id: tab.id,
        path: tab.path.clone(),
        offset: tab.selection.cursor,
    }
}

pub(super) fn location_at(
    tab: &Tab,
    offset: usize,
) -> Location {
    Location {
        tab_id: tab.id,
        path: tab.path.clone(),
        offset,
    }
}

impl Editor {
    pub(super) fn current_location(&self) -> Location {
        tab_location(&self.tabs[self.active])
    }

    pub(super) fn origin_line_distance_to_current(
        &self,
        origin: &Location,
    ) -> usize {
        let Some(current_offset) = self.history.current_offset_in(origin.tab_id) else {
            return usize::MAX;
        };
        self.tabs
            .iter()
            .find(|t| t.id == origin.tab_id)
            .map_or(usize::MAX, |t| {
                t.document.line_distance(current_offset, origin.offset)
            })
    }

    pub(super) fn record_jump_from(
        &mut self,
        origin: Location,
    ) {
        let origin_dist = self.origin_line_distance_to_current(&origin);
        self.record_jump_with_origin_distance(origin, origin_dist);
    }

    pub(super) fn record_jump_with_origin_distance(
        &mut self,
        origin: Location,
        origin_dist: usize,
    ) {
        let destination = self.current_location();
        self.history
            .record_jump(origin, destination, |_, _| origin_dist);
    }

    pub(super) fn record_motion(&mut self) {
        let destination = self.current_location();
        let tab = &self.tabs[self.active];
        self.history
            .record_motion(destination, |a, b| tab.document.line_distance(a, b));
    }

    pub(super) fn record_edit(&mut self) {
        let location = self.current_location();
        let tab = &self.tabs[self.active];
        self.history
            .record_edit(location, |a, b| tab.document.line_distance(a, b));
    }

    pub(super) fn rebind_path_in_history(
        &mut self,
        tab_id: TabId,
        path: &Path,
    ) {
        let key = startup_path_key(path);
        self.history.rebind_matching_path(
            |existing| startup_path_key(existing) == key,
            tab_id,
            path,
        );
    }

    pub(super) fn jump_active_to(
        &mut self,
        offset: usize,
    ) {
        let tab = &mut self.tabs[self.active];
        tab.jump(offset);
        let cursor = tab.selection.cursor;
        let blocks = tab.document.details_blocks_if_present();
        tab.expand_details_for(&blocks, &(cursor..cursor.saturating_add(1)));
    }

    pub(super) fn navigate_history(
        &mut self,
        direction: Direction,
        was_scrolled: bool,
    ) {
        if self.tabs.is_empty() {
            return;
        }
        let live = self.current_location();
        let mut last_error: Option<String> = None;
        while let Some(candidate) = self.history.peek(direction).cloned() {
            if self.is_same_live_spot(&candidate, &live) {
                self.history.discard_next(direction);
                continue;
            }
            match self.activate_location(&candidate) {
                Ok(resolved) => {
                    let old_id = candidate.tab_id;
                    let new_id = resolved.tab_id;
                    let new_path = resolved.path.clone();
                    self.history.commit_step(direction, live, resolved);
                    if old_id != new_id {
                        self.history.rebind_tab(old_id, new_id, new_path.as_deref());
                        if let Some(ref path) = new_path {
                            self.rebind_path_in_history(new_id, path);
                        }
                    }
                    self.follow = true;
                    self.scrolled = false;
                    return;
                }
                Err(err) => {
                    self.history.discard_next(direction);
                    if let Some(msg) = err {
                        last_error = Some(msg);
                    }
                }
            }
        }
        self.follow = !was_scrolled;
        self.scrolled = was_scrolled;
        if let Some(msg) = last_error {
            self.set_message(msg);
        }
    }

    fn is_same_live_spot(
        &self,
        candidate: &Location,
        live: &Location,
    ) -> bool {
        if candidate.same_spot(live) {
            return true;
        }
        let active_tab = &self.tabs[self.active];
        if candidate.tab_id == live.tab_id {
            return active_tab.document.snap_clamped_cursor(candidate.offset) == live.offset;
        }
        let target_still_open = self.tabs.iter().any(|t| t.id == candidate.tab_id);
        if !target_still_open
            && let (Some(cand_path), Some(live_path)) =
                (candidate.path.as_ref(), live.path.as_ref())
            && startup_path_key(cand_path) == startup_path_key(live_path)
        {
            return active_tab.document.snap_clamped_cursor(candidate.offset) == live.offset;
        }
        false
    }

    fn activate_location(
        &mut self,
        target: &Location,
    ) -> Result<Location, Option<String>> {
        if let Some(index) = self.tabs.iter().position(|t| t.id == target.tab_id) {
            if index != self.active {
                self.active = index;
                self.first_visible = None;
            }
            self.jump_active_to(target.offset);
            return Ok(self.current_location());
        }
        let Some(path) = target.path.as_ref() else {
            return Err(None);
        };
        let target_key = startup_path_key(path);
        if let Some(index) = self.tabs.iter().position(|t| {
            t.path
                .as_deref()
                .is_some_and(|existing| startup_path_key(existing) == target_key)
        }) {
            if index != self.active {
                self.active = index;
                self.first_visible = None;
            }
            self.jump_active_to(target.offset);
            return Ok(self.current_location());
        }
        let meta = fs::metadata(path)
            .map_err(|e| Some(format!(" Cannot open {}: {e}", path.display())))?;
        if !meta.is_file() {
            return Err(Some(format!(
                " Cannot open {}: Expected a regular file",
                path.display()
            )));
        }
        let source = fs::read_to_string(path)
            .map_err(|e| Some(format!(" Cannot open {}: {e}", path.display())))?;
        let tab = Tab::new(path.clone(), Document::new(source));
        let active = &self.tabs[self.active];
        let can_replace =
            !active.document.dirty() && (active.path.is_some() || active.is_empty_untitled());
        if can_replace {
            self.tabs[self.active] = tab;
        } else {
            self.tabs.push(tab);
            self.active = self.tabs.len() - 1;
        }
        self.first_visible = None;
        self.jump_active_to(target.offset);
        if let Some(warn) = self.probe_cache_for_tab(self.active)
            && !self.recovery.is_open()
        {
            self.set_message(format!(" Opened {} ({warn})", path.display()));
        }
        Ok(self.current_location())
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;
    use std::time::Instant;

    use crate::document::Document;
    use crate::editor::Editor;
    use crate::navigation::ROAM_LINE_THRESHOLD;
    use crate::selection::Selection;
    use crate::tabs::Tab;
    use crate::terminal::event::Event;
    use crate::terminal::event::KeyCode;
    use crate::terminal::event::KeyEvent;
    use crate::terminal::event::KeyModifiers;
    use crate::terminal::event::MouseButton;
    use crate::terminal::event::MouseEvent;
    use crate::terminal::event::MouseEventKind;

    fn send_key(
        editor: &mut Editor,
        code: KeyCode,
        modifiers: KeyModifiers,
        now: Instant,
    ) {
        editor.send(Event::Key(KeyEvent::new(code, modifiers)), 60, 12, now);
    }

    fn alt_left(
        editor: &mut Editor,
        now: Instant,
    ) {
        send_key(editor, KeyCode::Left, KeyModifiers::ALT, now);
    }

    fn alt_right(
        editor: &mut Editor,
        now: Instant,
    ) {
        send_key(editor, KeyCode::Right, KeyModifiers::ALT, now);
    }

    fn click(
        editor: &mut Editor,
        column: u16,
        row: u16,
        modifiers: KeyModifiers,
        now: Instant,
    ) {
        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
        ] {
            editor.send(
                Event::Mouse(MouseEvent {
                    kind,
                    column,
                    row,
                    modifiers,
                }),
                60,
                12,
                now,
            );
        }
    }

    #[test]
    fn alt_arrows_navigate_footnote_and_heading_links_and_clear_forward_on_new_jump() {
        let now = Instant::now();
        let text = "intro [^note] and [sec](#target)\n\n# Target\n\n[^note]: body";
        let mut editor = Editor::new(
            vec![Tab::new("note.md".into(), Document::new(text.into()))],
            false,
        );

        // Click footnote reference [^note] on row 0 col 7.
        click(&mut editor, 7, 0, KeyModifiers::NONE, now);
        let def_offset = text.find("[^note]:").unwrap();
        assert_eq!(editor.tabs[0].selection, Selection::at(def_offset));

        // Alt-Left goes back to the clicked reference, Alt-Right goes forward
        // to the definition.
        alt_left(&mut editor, now);
        let ref_offset = text.find("[^note]").unwrap();
        assert!(editor.tabs[0].selection.cursor >= ref_offset);
        assert!(editor.tabs[0].selection.cursor < text.find(" and").unwrap());
        let saved_ref_cursor = editor.tabs[0].selection.cursor;

        alt_right(&mut editor, now);
        assert_eq!(editor.tabs[0].selection, Selection::at(def_offset));

        // Go back to row 0, then follow [sec](#target).
        alt_left(&mut editor, now);
        assert_eq!(editor.tabs[0].selection.cursor, saved_ref_cursor);
        // Rendered row 0 is "intro [^note] and sec" when cursor is on [^note].
        // Jump with Ctrl-End instead to branch history cleanly and clear
        // forward.
        send_key(&mut editor, KeyCode::End, KeyModifiers::CONTROL, now);
        assert_eq!(editor.tabs[0].selection.cursor, text.len());

        // Forward was cleared by the new jump.
        alt_right(&mut editor, now);
        assert_eq!(editor.tabs[0].selection.cursor, text.len());

        // Alt-Left returns to the reference spot.
        alt_left(&mut editor, now);
        assert_eq!(editor.tabs[0].selection.cursor, saved_ref_cursor);
    }

    #[test]
    fn alt_arrows_reopen_link_replaced_clean_files_and_preserve_dirty_edits() {
        let now = Instant::now();
        let dir = tempfile::tempdir().unwrap();
        let a_path = dir.path().join("a.md");
        let b_path = dir.path().join("b.md");
        let a_text = "first\n\n[go](b.md#section)\n";
        let b_text = "top\n\n# Section\n\nbody";
        std::fs::write(&a_path, a_text).unwrap();
        std::fs::write(&b_path, b_text).unwrap();

        let mut editor = Editor::new(
            vec![Tab::new(a_path.clone(), Document::new(a_text.into()))],
            false,
        );

        // Click link [go](b.md#section) on row 2 col 1. Clean tab a.md is
        // replaced in-place with b.md at #section.
        click(&mut editor, 1, 2, KeyModifiers::NONE, now);
        assert_eq!(editor.tabs.len(), 1);
        assert_eq!(editor.tabs[0].path.as_deref(), Some(b_path.as_path()));
        let sec_offset = b_text.find("# Section").unwrap();
        assert_eq!(editor.tabs[0].selection.cursor, sec_offset);

        // Alt-Left reopens a.md in-place (replacing clean b.md) at the link
        // line.
        alt_left(&mut editor, now);
        assert_eq!(editor.tabs.len(), 1);
        assert_eq!(editor.tabs[0].path.as_deref(), Some(a_path.as_path()));
        let link_line = a_text.find("[go]").unwrap();
        assert!(editor.tabs[0].selection.cursor >= link_line);

        // Second Alt-Left returns to offset 0 within a.md without reloading.
        alt_left(&mut editor, now);
        assert_eq!(editor.tabs[0].path.as_deref(), Some(a_path.as_path()));
        assert_eq!(editor.tabs[0].selection.cursor, 0);

        // Alt-Right twice returns to b.md#section.
        alt_right(&mut editor, now);
        assert_eq!(editor.tabs[0].path.as_deref(), Some(a_path.as_path()));
        alt_right(&mut editor, now);
        assert_eq!(editor.tabs.len(), 1);
        assert_eq!(editor.tabs[0].path.as_deref(), Some(b_path.as_path()));
        assert_eq!(editor.tabs[0].selection.cursor, sec_offset);

        // Edit b.md so it becomes dirty, then press Alt-Left. Because b.md has
        // unsaved edits, a.md opens in a new tab instead of replacing b.md.
        send_key(&mut editor, KeyCode::Char('!'), KeyModifiers::NONE, now);
        assert!(editor.tabs[0].document.dirty());
        let dirty_cursor = editor.tabs[0].selection.cursor;

        alt_left(&mut editor, now);
        assert_eq!(editor.tabs.len(), 2);
        assert_eq!(editor.active, 1);
        assert_eq!(editor.tabs[1].path.as_deref(), Some(a_path.as_path()));
        assert!(editor.tabs[0].document.dirty());

        // Alt-Right switches back to the open dirty b.md tab at the edited
        // cursor.
        alt_right(&mut editor, now);
        assert_eq!(editor.active, 0);
        assert_eq!(editor.tabs[0].path.as_deref(), Some(b_path.as_path()));
        assert_eq!(editor.tabs[0].selection.cursor, dirty_cursor);
    }

    #[test]
    fn alt_arrows_navigate_tabs_and_prune_closed_tabs() {
        let now = Instant::now();
        let mut editor = Editor::new(
            vec![
                Tab::new("one.md".into(), Document::new("one alpha\nend".into())),
                Tab::new("two.md".into(), Document::new("two beta".into())),
                Tab::new("three.md".into(), Document::new("three gamma".into())),
            ],
            false,
        );

        // Move in tab 0, switch to tab 1 (Ctrl-N), switch to tab 2 (Ctrl-N).
        send_key(&mut editor, KeyCode::End, KeyModifiers::CONTROL, now);
        let one_end = editor.tabs[0].selection.cursor;
        send_key(&mut editor, KeyCode::Char('n'), KeyModifiers::CONTROL, now);
        assert_eq!(editor.active, 1);
        send_key(&mut editor, KeyCode::Char('n'), KeyModifiers::CONTROL, now);
        assert_eq!(editor.active, 2);

        // Alt-Left steps back 2 -> 1 -> 0.
        alt_left(&mut editor, now);
        assert_eq!(editor.active, 1);
        alt_left(&mut editor, now);
        assert_eq!(editor.active, 0);
        assert_eq!(editor.tabs[0].selection.cursor, one_end);

        // Alt-Right goes to tab 1, then close tab 1 with Ctrl-W.
        alt_right(&mut editor, now);
        assert_eq!(editor.active, 1);
        send_key(&mut editor, KeyCode::Char('w'), KeyModifiers::CONTROL, now);
        assert_eq!(editor.tabs.len(), 2);
        assert_eq!(editor.tabs[editor.active].label(), "three.md");

        // Tab 1 (two.md) was explicitly closed and pruned; Alt-Left goes
        // straight to one.md.
        alt_left(&mut editor, now);
        assert_eq!(editor.tabs[editor.active].label(), "one.md");
        assert_eq!(editor.tabs[editor.active].selection.cursor, one_end);
        assert_eq!(editor.tabs.len(), 2);
    }

    #[test]
    fn alt_arrows_track_find_jumps_and_stay_inactive_while_prompts_are_open() {
        let now = Instant::now();
        let text = "start\n\nfoo one\n\nfoobar two\n\nfoobar three";
        let mut editor = Editor::new(
            vec![Tab::new("find.md".into(), Document::new(text.into()))],
            false,
        );

        // Open Find, type "foo" then "bar" incrementally.
        send_key(&mut editor, KeyCode::Char('f'), KeyModifiers::CONTROL, now);
        for c in ['f', 'o', 'o', 'b', 'a', 'r'] {
            send_key(&mut editor, KeyCode::Char(c), KeyModifiers::NONE, now);
        }
        let first_foobar_end = text.find("foobar two").unwrap() + "foobar".len();
        assert_eq!(editor.tabs[0].selection.cursor, first_foobar_end);

        // Alt-Left while Find is open does not navigate away.
        alt_left(&mut editor, now);
        assert!(editor.find.is_open());
        assert_eq!(editor.tabs[0].selection.cursor, first_foobar_end);

        // Step to next match with Enter, then close Find with Esc.
        send_key(&mut editor, KeyCode::Enter, KeyModifiers::NONE, now);
        let second_foobar_end = text.find("foobar three").unwrap() + "foobar".len();
        assert_eq!(editor.tabs[0].selection.cursor, second_foobar_end);
        send_key(&mut editor, KeyCode::Esc, KeyModifiers::NONE, now);
        assert!(!editor.find.is_open());

        // Alt-Left steps back to first "foobar", then straight to origin 0
        // (no intermediate stops for 'f', 'fo', 'foo').
        alt_left(&mut editor, now);
        assert_eq!(editor.tabs[0].selection.cursor, first_foobar_end);
        alt_left(&mut editor, now);
        assert_eq!(editor.tabs[0].selection.cursor, 0);

        // Closed F3 jump is recorded too.
        send_key(&mut editor, KeyCode::F(3), KeyModifiers::NONE, now);
        assert_eq!(editor.tabs[0].selection.cursor, first_foobar_end);
        alt_left(&mut editor, now);
        assert_eq!(editor.tabs[0].selection.cursor, 0);

        // Open Find, type a non-matching query (restores origin), press Esc:
        // no spurious history entry is added.
        send_key(&mut editor, KeyCode::Char('f'), KeyModifiers::CONTROL, now);
        editor.send(Event::Paste("zzz_missing".into()), 60, 12, now);
        send_key(&mut editor, KeyCode::Esc, KeyModifiers::NONE, now);
        assert_eq!(editor.tabs[0].selection.cursor, 0);
        alt_left(&mut editor, now);
        assert_eq!(editor.tabs[0].selection.cursor, 0);
    }

    #[test]
    fn alt_arrows_adjust_offsets_for_edits_preserve_forward_and_track_undo_jumps() {
        let now = Instant::now();
        let text = "line 0\nline 1\nline 2\nline 3\nline 4\nline 5\ntarget line";
        let mut editor = Editor::new(
            vec![Tab::new("edit.md".into(), Document::new(text.into()))],
            false,
        );

        // Jump to EOF, then Alt-Left back to 0.
        send_key(&mut editor, KeyCode::End, KeyModifiers::CONTROL, now);
        let original_end = text.len();
        assert_eq!(editor.tabs[0].selection.cursor, original_end);
        alt_left(&mut editor, now);
        assert_eq!(editor.tabs[0].selection.cursor, 0);

        // Insert "PREFIX " at offset 0. Forward stack stays alive and shifts by
        // 7 bytes.
        editor.send(Event::Paste("PREFIX ".into()), 60, 12, now);
        assert_eq!(editor.tabs[0].selection.cursor, 7);

        alt_right(&mut editor, now);
        assert_eq!(editor.tabs[0].selection.cursor, original_end + 7);

        // Undo from EOF jumps back to offset 0; Alt-Left returns to post-undo
        // EOF.
        send_key(&mut editor, KeyCode::Char('z'), KeyModifiers::CONTROL, now);
        assert_eq!(editor.tabs[0].selection.cursor, 0);
        alt_left(&mut editor, now);
        assert_eq!(editor.tabs[0].selection.cursor, original_end);
    }

    #[test]
    fn alt_arrows_handle_sequential_roaming_details_expansion_and_scroll_boundary() {
        let now = Instant::now();
        let mut lines = String::new();
        for i in 0..20 {
            lines.push_str(&format!("line {i:02}\n"));
        }
        lines.push_str("<details><summary>More</summary>\n\nhidden body\n\n</details>\n");
        let mut editor = Editor::new(
            vec![Tab::new("roam.md".into(), Document::new(lines.clone()))],
            false,
        );

        // Move down below ROAM_LINE_THRESHOLD: Alt-Left stays put.
        for _ in 0..(ROAM_LINE_THRESHOLD - 1) {
            send_key(&mut editor, KeyCode::Down, KeyModifiers::NONE, now);
        }
        let before_threshold = editor.tabs[0].selection.cursor;
        alt_left(&mut editor, now);
        assert_eq!(editor.tabs[0].selection.cursor, before_threshold);

        // Cross threshold and continue down several more lines: one roam entry,
        // Alt-Left jumps all the way back to line 0.
        for _ in 0..8 {
            send_key(&mut editor, KeyCode::Down, KeyModifiers::NONE, now);
        }
        let roamed = editor.tabs[0].selection.cursor;
        assert!(roamed > before_threshold);
        alt_left(&mut editor, now);
        assert_eq!(editor.tabs[0].selection.cursor, 0);
        alt_right(&mut editor, now);
        assert_eq!(editor.tabs[0].selection.cursor, roamed);

        // Navigate into collapsed <details> via Find, collapse it again after
        // jumping away, then Alt-Left back into it: block expands
        // automatically.
        send_key(&mut editor, KeyCode::Char('f'), KeyModifiers::CONTROL, now);
        editor.send(Event::Paste("hidden body".into()), 60, 12, now);
        send_key(&mut editor, KeyCode::Esc, KeyModifiers::NONE, now);
        let hidden_end = lines.find("hidden body").unwrap() + "hidden body".len();
        assert_eq!(editor.tabs[0].selection.cursor, hidden_end);

        send_key(&mut editor, KeyCode::Home, KeyModifiers::CONTROL, now);
        editor.tabs[0].details_open.clear();
        alt_left(&mut editor, now);
        assert_eq!(editor.tabs[0].selection.cursor, hidden_end);
        let details_start = lines.find("<details>").unwrap();
        assert_eq!(editor.tabs[0].details_open.get(&details_start), Some(&true));

        // When scrolled and at forward boundary, Alt-Right preserves scroll
        // state.
        editor.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::ScrollUp,
                column: 0,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
            60,
            12,
            now,
        );
        assert!(!editor.follow && editor.scrolled);
        alt_right(&mut editor, now);
        // That moved forward to offset 0; now we are at the forward boundary.
        editor.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: 0,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
            60,
            12,
            now,
        );
        assert!(!editor.follow && editor.scrolled);
        alt_right(&mut editor, now);
        assert!(!editor.follow && editor.scrolled);
    }

    #[test]
    fn alt_arrows_skip_deleted_files_report_errors_and_clamp_after_reload() {
        let now = Instant::now();
        let dir = tempfile::tempdir().unwrap();
        let a_path = dir.path().join("a.md");
        let b_path = dir.path().join("b.md");
        let c_path = dir.path().join("c.md");
        std::fs::write(&a_path, "[b](b.md)\n").unwrap();
        std::fs::write(&b_path, "[c](c.md)\n").unwrap();
        std::fs::write(&c_path, "final content with emoji \u{1f600}\n").unwrap();

        let mut editor = Editor::new(
            vec![Tab::new(
                a_path.clone(),
                Document::new("[b](b.md)\n".into()),
            )],
            false,
        );

        // Follow a.md -> b.md -> c.md, each replacing the clean tab in-place.
        click(&mut editor, 0, 0, KeyModifiers::NONE, now);
        assert_eq!(editor.tabs[0].path.as_deref(), Some(b_path.as_path()));
        click(
            &mut editor,
            0,
            0,
            KeyModifiers::NONE,
            now + Duration::from_secs(1),
        );
        assert_eq!(editor.tabs[0].path.as_deref(), Some(c_path.as_path()));

        // Delete b.md on disk; Alt-Left skips unreachable b.md and lands on
        // a.md.
        std::fs::remove_file(&b_path).unwrap();
        alt_left(&mut editor, now);
        assert_eq!(editor.tabs[0].path.as_deref(), Some(a_path.as_path()));

        // Delete c.md too; Alt-Right cannot open c.md and reports an error
        // while staying cleanly on a.md.
        std::fs::remove_file(&c_path).unwrap();
        alt_right(&mut editor, now);
        assert_eq!(editor.tabs[0].path.as_deref(), Some(a_path.as_path()));
        assert!(editor.message().contains("Cannot open"));

        // Reload a shorter multibyte file and navigate back safely without
        // panicking on out-of-bounds or mid-codepoint offsets.
        let long = "hello\n\n界界界界界界界界界界\n";
        std::fs::write(&a_path, long).unwrap();
        send_key(&mut editor, KeyCode::Char('r'), KeyModifiers::CONTROL, now);
        send_key(&mut editor, KeyCode::End, KeyModifiers::CONTROL, now);
        send_key(&mut editor, KeyCode::Home, KeyModifiers::CONTROL, now);
        std::fs::write(&a_path, "界").unwrap();
        send_key(&mut editor, KeyCode::Char('r'), KeyModifiers::CONTROL, now);
        alt_left(&mut editor, now);
        assert_eq!(editor.tabs[0].selection.cursor, "界".len());
    }

    #[test]
    fn alt_arrows_handle_clicks_page_keys_new_tab_open_and_save_as_path_update() {
        let now = Instant::now();
        let dir = tempfile::tempdir().unwrap();
        let saved_path = dir.path().join("saved.md");
        let linked_path = dir.path().join("linked.md");
        std::fs::write(&linked_path, "linked body").unwrap();

        let text: String = (0..30).map(|i| format!("row {i:02} content\n")).collect();
        let mut editor = Editor::new(vec![Tab::untitled(Document::new(text.clone()))], false);

        // Clicking on the same line does not push a history entry; clicking a
        // different line does.
        click(&mut editor, 5, 0, KeyModifiers::NONE, now);
        assert_eq!(editor.tabs[0].selection.cursor, 5);
        alt_left(&mut editor, now);
        assert_eq!(editor.tabs[0].selection.cursor, 5);

        click(
            &mut editor,
            2,
            4,
            KeyModifiers::NONE,
            now + Duration::from_secs(1),
        );
        let row4_offset = text.find("row 04").unwrap() + 2;
        assert_eq!(editor.tabs[0].selection.cursor, row4_offset);
        alt_left(&mut editor, now);
        assert_eq!(editor.tabs[0].selection.cursor, 5);
        alt_right(&mut editor, now);
        assert_eq!(editor.tabs[0].selection.cursor, row4_offset);

        // PageDown / PageUp record jumps.
        send_key(&mut editor, KeyCode::PageDown, KeyModifiers::NONE, now);
        let after_pgdn = editor.tabs[0].selection.cursor;
        assert!(after_pgdn > row4_offset);
        alt_left(&mut editor, now);
        assert_eq!(editor.tabs[0].selection.cursor, row4_offset);
        alt_right(&mut editor, now);
        assert_eq!(editor.tabs[0].selection.cursor, after_pgdn);

        // Save As attaches a path to the untitled tab and updates history.
        send_key(&mut editor, KeyCode::Char('s'), KeyModifiers::ALT, now);
        editor.send(Event::Paste(saved_path.display().to_string()), 60, 12, now);
        send_key(&mut editor, KeyCode::Enter, KeyModifiers::NONE, now);
        assert_eq!(editor.tabs[0].path.as_deref(), Some(saved_path.as_path()));
        assert!(!editor.tabs[0].document.dirty());

        // Ctrl-T opens a new untitled tab; Alt-Left returns to saved.md.
        send_key(&mut editor, KeyCode::Char('t'), KeyModifiers::CONTROL, now);
        assert_eq!(editor.active, 1);
        alt_left(&mut editor, now);
        assert_eq!(editor.active, 0);
        assert_eq!(editor.tabs[0].path.as_deref(), Some(saved_path.as_path()));
        assert_eq!(editor.tabs[0].selection.cursor, after_pgdn);

        // Ctrl-O prefills the current file's directory; Alt-Left while the
        // prompt is open stays in the prompt, and submitting opens linked.md.
        send_key(&mut editor, KeyCode::Char('o'), KeyModifiers::CONTROL, now);
        alt_left(&mut editor, now);
        assert!(editor.save_as.is_open());
        editor.send(Event::Paste("linked.md".into()), 60, 12, now);
        send_key(&mut editor, KeyCode::Enter, KeyModifiers::NONE, now);
        assert_eq!(
            editor.tabs[editor.active].path.as_deref(),
            Some(linked_path.as_path())
        );
        alt_left(&mut editor, now);
        assert_eq!(
            editor.tabs[editor.active].path.as_deref(),
            Some(saved_path.as_path())
        );
        alt_right(&mut editor, now);
        assert_eq!(
            editor.tabs[editor.active].path.as_deref(),
            Some(linked_path.as_path())
        );
    }

    #[test]
    fn find_preserves_roaming_origin_pins_on_passthrough_close_and_skips_unchanged_paste() {
        let now = Instant::now();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("doc.md");
        let mut text = String::new();
        for i in 0..35 {
            if i == 18 {
                text.push_str("needle target line\n");
            } else {
                text.push_str(&format!("row {i:02} body text\n"));
            }
        }
        std::fs::write(&path, &text).unwrap();
        let mut editor = Editor::new(
            vec![Tab::new(path.clone(), Document::new(text.clone()))],
            false,
        );

        // Roam down 8 lines (past ROAM_LINE_THRESHOLD), then open Find and
        // search farther down.
        for _ in 0..8 {
            send_key(&mut editor, KeyCode::Down, KeyModifiers::NONE, now);
        }
        let roamed_origin = editor.tabs[0].selection.cursor;
        send_key(&mut editor, KeyCode::Char('f'), KeyModifiers::CONTROL, now);
        editor.send(Event::Paste("needle".into()), 60, 12, now);
        let match_end = text.find("needle").unwrap() + "needle".len();
        assert_eq!(editor.tabs[0].selection.cursor, match_end);

        // Close Find via pass-through Ctrl-S, then roam down 8 more lines.
        send_key(&mut editor, KeyCode::Char('s'), KeyModifiers::CONTROL, now);
        assert!(!editor.find.is_open());
        for _ in 0..8 {
            send_key(&mut editor, KeyCode::Down, KeyModifiers::NONE, now);
        }
        assert!(editor.tabs[0].selection.cursor > match_end);

        // Alt-Left returns to the Find match first, then to where Find was
        // opened (line 8), then to line 0.
        alt_left(&mut editor, now);
        assert_eq!(editor.tabs[0].selection.cursor, match_end);
        alt_left(&mut editor, now);
        assert_eq!(editor.tabs[0].selection.cursor, roamed_origin);
        alt_left(&mut editor, now);
        assert_eq!(editor.tabs[0].selection.cursor, 0);

        // Jump to mid-document stop, select all (Ctrl-A), and paste the
        // identical document text: unchanged replacement must not corrupt the
        // saved mid-document stop to byte 0.
        alt_right(&mut editor, now);
        assert_eq!(editor.tabs[0].selection.cursor, roamed_origin);
        send_key(&mut editor, KeyCode::Char('a'), KeyModifiers::CONTROL, now);
        editor.send(Event::Paste(text.clone()), 60, 12, now);
        alt_left(&mut editor, now);
        assert_eq!(editor.tabs[0].selection.cursor, roamed_origin);
    }

    #[test]
    fn formatting_preserves_interior_stops_missed_find_restores_forward_and_open_clears_forward() {
        let now = Instant::now();
        let dir = tempfile::tempdir().unwrap();
        let opened_path = dir.path().join("opened.md");
        std::fs::write(&opened_path, "opened file").unwrap();

        // 1. Multiline formatting preserves saved interior stops (including
        //    across Undo).
        let paragraph: String = (0..12).map(|i| format!("line {i:02} needle\n")).collect();
        let mut editor = Editor::new(
            vec![Tab::new("para.md".into(), Document::new(paragraph.clone()))],
            false,
        );
        for _ in 0..7 {
            send_key(&mut editor, KeyCode::Down, KeyModifiers::NONE, now);
        }
        let line7_offset = editor.tabs[0].selection.cursor;
        assert_eq!(line7_offset, paragraph.find("line 07").unwrap());

        send_key(&mut editor, KeyCode::Char('a'), KeyModifiers::CONTROL, now);
        send_key(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL, now);
        assert!(editor.tabs[0].document.source().starts_with("**line 00"));

        alt_left(&mut editor, now);
        assert_eq!(editor.tabs[0].selection.cursor, line7_offset + 2);

        // 2. Typing a search whose prefix matches and full query misses
        //    restores the prior forward branch.
        let mut find_ed = Editor::new(
            vec![Tab::new(
                "search.md".into(),
                Document::new("start\n\nneedle here\n\nend".into()),
            )],
            false,
        );
        send_key(&mut find_ed, KeyCode::End, KeyModifiers::CONTROL, now);
        let eof = find_ed.tabs[0].selection.cursor;
        alt_left(&mut find_ed, now);
        assert_eq!(find_ed.tabs[0].selection.cursor, 0);

        send_key(&mut find_ed, KeyCode::Char('f'), KeyModifiers::CONTROL, now);
        for c in "needleX".chars() {
            send_key(&mut find_ed, KeyCode::Char(c), KeyModifiers::NONE, now);
        }
        send_key(&mut find_ed, KeyCode::Esc, KeyModifiers::NONE, now);
        assert_eq!(find_ed.tabs[0].selection.cursor, 0);
        alt_right(&mut find_ed, now);
        assert_eq!(find_ed.tabs[0].selection.cursor, eof);

        // 3. Replacing an empty untitled tab via Ctrl-O clears obsolete forward
        //    history.
        let mut tabs_ed = Editor::new(
            vec![
                Tab::untitled(Document::untitled()),
                Tab::new("other.md".into(), Document::new("other".into())),
            ],
            false,
        );
        send_key(&mut tabs_ed, KeyCode::Char('n'), KeyModifiers::CONTROL, now);
        assert_eq!(tabs_ed.active, 1);
        alt_left(&mut tabs_ed, now);
        assert_eq!(tabs_ed.active, 0);

        send_key(&mut tabs_ed, KeyCode::Char('o'), KeyModifiers::CONTROL, now);
        tabs_ed.send(Event::Paste(opened_path.display().to_string()), 60, 12, now);
        send_key(&mut tabs_ed, KeyCode::Enter, KeyModifiers::NONE, now);
        assert_eq!(
            tabs_ed.tabs[tabs_ed.active].path.as_deref(),
            Some(opened_path.as_path())
        );
        alt_right(&mut tabs_ed, now);
        assert_eq!(
            tabs_ed.tabs[tabs_ed.active].path.as_deref(),
            Some(opened_path.as_path())
        );
    }

    #[test]
    fn undo_replace_all_preserves_unchanged_match_stops_and_triple_click_records_jump() {
        let now = Instant::now();

        // 1. Case-insensitive Replace All replacing FOO and foo with foo must
        //    not shift a saved stop inside the unchanged foo on Replace All or
        //    on Undo.
        let text = "FOO\n\nfoo\n\nend";
        let mut editor = Editor::new(
            vec![Tab::new("rep.md".into(), Document::new(text.into()))],
            false,
        );
        // Move cursor inside the unchanged "foo" (after the 'f'), then jump to
        // EOF so that interior offset is saved on the back stack.
        let inner_foo = text.find("foo").unwrap() + 1;
        click(&mut editor, 1, 2, KeyModifiers::NONE, now);
        assert_eq!(editor.tabs[0].selection.cursor, inner_foo);
        send_key(&mut editor, KeyCode::End, KeyModifiers::CONTROL, now);

        // Open Replace (Ctrl-H), search "foo", replace all with "foo"
        // (Ctrl-L), then close Replace and undo (Ctrl-Z).
        send_key(&mut editor, KeyCode::Char('h'), KeyModifiers::CONTROL, now);
        editor.send(Event::Paste("foo".into()), 60, 12, now);
        send_key(&mut editor, KeyCode::Tab, KeyModifiers::NONE, now);
        editor.send(Event::Paste("foo".into()), 60, 12, now);
        send_key(&mut editor, KeyCode::Char('l'), KeyModifiers::CONTROL, now);
        send_key(&mut editor, KeyCode::Esc, KeyModifiers::NONE, now);
        assert_eq!(editor.tabs[0].document.source(), "foo\n\nfoo\n\nend");

        send_key(&mut editor, KeyCode::Char('z'), KeyModifiers::CONTROL, now);
        assert_eq!(editor.tabs[0].document.source(), text);

        // Navigate back until reaching the saved interior stop inside "foo".
        let mut saw_inner = false;
        for _ in 0..5 {
            alt_left(&mut editor, now);
            if editor.tabs[0].selection.cursor == inner_foo {
                saw_inner = true;
                break;
            }
        }
        assert!(
            saw_inner,
            "expected saved stop inside unchanged match at {inner_foo}, ended at {}",
            editor.tabs[0].selection.cursor
        );

        // 2. Triple-clicking a multiline paragraph records the jump so Alt-Left
        //    returns to the pre-triple-click position.
        let para = "abc def\nline 2\nline 3\nline 4\nline 5";
        let mut click_ed = Editor::new(
            vec![Tab::new("para.md".into(), Document::new(para.into()))],
            false,
        );
        click(&mut click_ed, 1, 0, KeyModifiers::NONE, now);
        click(
            &mut click_ed,
            1,
            0,
            KeyModifiers::NONE,
            now + Duration::from_millis(100),
        );
        let before_triple = click_ed.tabs[0].selection.cursor;
        click(
            &mut click_ed,
            1,
            0,
            KeyModifiers::NONE,
            now + Duration::from_millis(200),
        );
        assert_eq!(click_ed.tabs[0].selection.cursor, para.len());

        alt_left(&mut click_ed, now + Duration::from_millis(300));
        assert_eq!(click_ed.tabs[0].selection.cursor, before_triple);
    }

    #[test]
    fn multiparagraph_formatting_preserves_stops_and_find_returning_to_origin_keeps_forward() {
        let now = Instant::now();

        // 1. Multi-paragraph Ctrl-B uses explicit block deltas that must be
        //    refined so saved stops inside the second paragraph stay at their
        //    text position rather than collapsing to paragraph start.
        let text = "first paragraph\n\nsecond paragraph line\n\nthird paragraph";
        let mut editor = Editor::new(
            vec![Tab::new("multi.md".into(), Document::new(text.into()))],
            false,
        );
        let inner_second = text.find("paragraph line").unwrap();
        click(&mut editor, 7, 2, KeyModifiers::NONE, now);
        assert_eq!(editor.tabs[0].selection.cursor, inner_second);
        send_key(&mut editor, KeyCode::End, KeyModifiers::CONTROL, now);
        send_key(&mut editor, KeyCode::Char('a'), KeyModifiers::CONTROL, now);
        send_key(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL, now);
        assert!(
            editor.tabs[0]
                .document
                .source()
                .contains("**first paragraph**\n\n**second paragraph line**")
        );
        // Step back past EOF (and any intermediate stop) to the saved stop in
        // paragraph 2, shifted by +4 (first para "**" * 2) + 2 (second para
        // opening "**") = +6.
        alt_left(&mut editor, now);
        assert_eq!(editor.tabs[0].selection.cursor, inner_second + 6);

        // 2. Typing incremental Find that steps away on 'f', 'o' and lands back
        //    on the original cursor on 'o' ("foo") restores forward history on
        //    Esc.
        let find_text = "foo\n\nend";
        let mut tab = Tab::new("find.md".into(), Document::new(find_text.into()));
        tab.selection = Selection::at(3);
        let mut find_ed = Editor::new(vec![tab], false);
        send_key(&mut find_ed, KeyCode::End, KeyModifiers::CONTROL, now);
        alt_left(&mut find_ed, now);
        assert_eq!(find_ed.tabs[0].selection.cursor, 3);

        send_key(&mut find_ed, KeyCode::Char('f'), KeyModifiers::CONTROL, now);
        for c in "foo".chars() {
            send_key(&mut find_ed, KeyCode::Char(c), KeyModifiers::NONE, now);
        }
        send_key(&mut find_ed, KeyCode::Esc, KeyModifiers::NONE, now);
        assert_eq!(find_ed.tabs[0].selection.cursor, 3);
        alt_right(&mut find_ed, now);
        assert_eq!(find_ed.tabs[0].selection.cursor, find_text.len());
    }

    fn mouse_nav(
        editor: &mut Editor,
        button: MouseButton,
        column: u16,
        row: u16,
        modifiers: KeyModifiers,
        now: Instant,
    ) {
        editor.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(button),
                column,
                row,
                modifiers,
            }),
            60,
            12,
            now,
        );
    }

    #[test]
    fn mouse_back_and_forward_navigate_history_ignore_modifiers_and_respect_modals() {
        let now = Instant::now();
        let text = "intro [^note] and end\n\nline 2\n\n[^note]: body";
        let mut editor = Editor::new(
            vec![
                Tab::new("one.md".into(), Document::new(text.into())),
                Tab::new("two.md".into(), Document::new("second tab".into())),
            ],
            false,
        );

        // Click footnote reference [^note] on body row 0 (screen row 1 with tab
        // bar) col 7.
        click(&mut editor, 7, 1, KeyModifiers::NONE, now);
        let def_offset = text.find("[^note]:").unwrap();
        assert_eq!(editor.tabs[0].selection, Selection::at(def_offset));

        // Unmodified mouse Back returns to the reference; Forward with Shift
        // and Ctrl modifiers still navigates forward (modifiers ignored).
        mouse_nav(
            &mut editor,
            MouseButton::Back,
            4,
            2,
            KeyModifiers::NONE,
            now,
        );
        let saved_ref = editor.tabs[0].selection.cursor;
        assert!(saved_ref < def_offset);

        mouse_nav(
            &mut editor,
            MouseButton::Forward,
            0,
            0,
            KeyModifiers::SHIFT | KeyModifiers::CONTROL,
            now,
        );
        assert_eq!(editor.tabs[0].selection, Selection::at(def_offset));

        // Back button over the tab bar (row 0) still navigates back, and with
        // Alt modifier still works.
        mouse_nav(&mut editor, MouseButton::Back, 2, 0, KeyModifiers::ALT, now);
        assert_eq!(editor.tabs[0].selection.cursor, saved_ref);

        // Modal overlays and prompts block mouse Back/Forward just like
        // Alt-Left/Alt-Right.
        send_key(&mut editor, KeyCode::F(1), KeyModifiers::NONE, now);
        assert!(editor.help.is_open());
        mouse_nav(
            &mut editor,
            MouseButton::Forward,
            4,
            2,
            KeyModifiers::NONE,
            now,
        );
        assert_eq!(editor.tabs[0].selection.cursor, saved_ref);
        send_key(&mut editor, KeyCode::Esc, KeyModifiers::NONE, now);

        send_key(&mut editor, KeyCode::Char('p'), KeyModifiers::CONTROL, now);
        assert!(editor.palette.is_open());
        mouse_nav(
            &mut editor,
            MouseButton::Forward,
            4,
            2,
            KeyModifiers::NONE,
            now,
        );
        assert_eq!(editor.tabs[0].selection.cursor, saved_ref);
        send_key(&mut editor, KeyCode::Esc, KeyModifiers::NONE, now);

        send_key(&mut editor, KeyCode::Char('f'), KeyModifiers::CONTROL, now);
        assert!(editor.find.is_open());
        mouse_nav(
            &mut editor,
            MouseButton::Forward,
            4,
            2,
            KeyModifiers::NONE,
            now,
        );
        assert!(editor.find.is_open());
        assert_eq!(editor.tabs[0].selection.cursor, saved_ref);
        send_key(&mut editor, KeyCode::Esc, KeyModifiers::NONE, now);

        send_key(&mut editor, KeyCode::Char('o'), KeyModifiers::CONTROL, now);
        assert!(editor.save_as.is_open());
        mouse_nav(
            &mut editor,
            MouseButton::Forward,
            4,
            2,
            KeyModifiers::NONE,
            now,
        );
        assert!(editor.save_as.is_open());
        assert_eq!(editor.tabs[0].selection.cursor, saved_ref);
        send_key(&mut editor, KeyCode::Esc, KeyModifiers::NONE, now);

        // Right-click opens context menu; Forward stays inactive while open.
        editor.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Right),
                column: 2,
                row: 2,
                modifiers: KeyModifiers::NONE,
            }),
            60,
            12,
            now,
        );
        assert!(editor.context_menu.is_open());
        mouse_nav(
            &mut editor,
            MouseButton::Forward,
            4,
            2,
            KeyModifiers::NONE,
            now,
        );
        assert!(editor.context_menu.is_open());
        assert_eq!(editor.tabs[0].selection.cursor, saved_ref);
        send_key(&mut editor, KeyCode::Esc, KeyModifiers::NONE, now);

        // After closing overlays, mouse Forward navigates again.
        mouse_nav(
            &mut editor,
            MouseButton::Forward,
            4,
            2,
            KeyModifiers::NONE,
            now,
        );
        assert_eq!(editor.tabs[0].selection, Selection::at(def_offset));
    }
}
