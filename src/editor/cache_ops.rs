use std::path::Path;
use std::time::Instant;

use super::Editor;
use crate::cache;
use crate::layout;
use crate::selection::Selection;
use crate::tabs;
use crate::tabs::Tab;

impl Editor {
    pub(super) fn probe_initial_caches(&mut self) {
        let initial_tab_id = self.tabs.first().map(|t| t.id);
        let mut unreadable = Vec::new();
        for index in 0..self.tabs.len() {
            if let Some(warn) = self.probe_cache_for_tab_with_return(index, initial_tab_id) {
                unreadable.push((self.tabs[index].display_path().to_string(), warn));
            }
        }
        let warning = match unreadable.as_slice() {
            [] => None,
            [(display, warn)] => Some(format!("{display}: {warn}")),
            many => {
                let names = many
                    .iter()
                    .map(|(display, _)| display.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                Some(format!(
                    "Cached changes unreadable for {names}; caching disabled"
                ))
            }
        };
        if let Some(msg) = warning {
            if self.recovery.is_open() {
                self.recovery.push_deferred_warning(msg);
            } else {
                self.set_message(format!(" {msg}"));
            }
        }
    }

    pub(crate) fn probe_cache_for_tab(
        &mut self,
        index: usize,
    ) -> Option<String> {
        self.probe_cache_for_tab_with_return(index, None)
    }

    fn probe_cache_for_tab_with_return(
        &mut self,
        index: usize,
        return_to_tab: Option<tabs::TabId>,
    ) -> Option<String> {
        if !self.cache.is_enabled() {
            return None;
        }
        let (tab_id, path) = self
            .tabs
            .get(index)
            .and_then(|tab| tab.path.clone().map(|path| (tab.id, path)))?;
        match self.cache.load(&path) {
            Ok(Some(cached_text)) => {
                self.tabs[index].cache.mark_pending_recovery();
                self.context_menu.close();
                self.palette.close();
                self.save_as.close();
                self.find.close();
                self.help.close();
                self.recovery.enqueue(
                    cache::PendingRecovery {
                        tab_id,
                        path,
                        cached_text,
                    },
                    return_to_tab,
                );
                self.focus_recovery_tab();
                None
            }
            Ok(None) => None,
            Err(err) => {
                self.tabs[index].cache.disable();
                Some(format!(
                    "cached changes unreadable: {err}; caching disabled"
                ))
            }
        }
    }

    fn focus_recovery_tab(&mut self) {
        if let Some(tab_id) = self.recovery.current_tab_id()
            && let Some(index) = self.tabs.iter().position(|t| t.id == tab_id)
        {
            self.active = index;
            self.first_visible = None;
        }
    }

    pub(crate) fn apply_recovery_choice(
        &mut self,
        choice: cache::RecoveryChoice,
    ) {
        let Some(entry) = self.recovery.pop_current() else {
            return;
        };
        let mut choice_message: Option<(String, bool)> = None;
        if let Some(index) = self.tabs.iter().position(|t| t.id == entry.tab_id) {
            match choice {
                cache::RecoveryChoice::Restore => {
                    let tab = &mut self.tabs[index];
                    tab.newline =
                        tab.document
                            .restore_cached(&entry.cached_text, tab.selection, tab.newline);
                    // Cache files store plain Markdown text with no editor
                    // state, so restoring intentionally starts at byte 0.
                    tab.selection = Selection::at(0);
                    tab.top = layout::Anchor::default();
                    tab.last_match = None;
                    tab.preferred_caret = None;
                    tab.revealed_inline_image = None;
                    tab.revealed_details = None;
                    tab.details_open.clear();
                    tab.stable_image_preview = None;
                    tab.diff.invalidate_baseline();
                    let rev = tab.document.revision();
                    let dirty = tab.document.dirty();
                    let max_offset = tab.document.text.byte_len();
                    if dirty {
                        tab.cache.mark_restored(rev);
                    } else {
                        tab.cache.mark_clean(rev);
                        self.cache.submit_remove(entry.path.clone());
                    }
                    self.diffs.cancel_tab(entry.tab_id);
                    self.history.clamp_tab(entry.tab_id, max_offset, 0);
                    choice_message = Some((
                        format!(" Restored cached changes for {}", entry.path.display()),
                        false,
                    ));
                }
                cache::RecoveryChoice::ContinueWithoutCaching => {
                    self.tabs[index].cache.disable();
                    choice_message = Some((
                        format!(" Continued without caching for {}", entry.path.display()),
                        false,
                    ));
                }
                cache::RecoveryChoice::DeleteAndContinue => match self.cache.remove(&entry.path) {
                    Ok(()) => {
                        let rev = self.tabs[index].document.revision();
                        self.tabs[index].cache.mark_clean(rev);
                        choice_message = Some((
                            format!(" Deleted cached changes for {}", entry.path.display()),
                            false,
                        ));
                    }
                    Err(err) => {
                        self.tabs[index].cache.disable();
                        choice_message = Some((
                            format!(
                                "Failed to delete cache for {}: {err} (caching disabled)",
                                entry.path.display()
                            ),
                            true,
                        ));
                    }
                },
            }
        }
        if self.recovery.is_open() {
            if let Some((msg, is_error)) = choice_message {
                if is_error {
                    self.recovery.push_deferred_warning(msg.clone());
                    self.set_message(format!(" {msg}"));
                } else {
                    self.set_message(msg);
                }
            }
            self.focus_recovery_tab();
        } else {
            if let Some(return_id) = self.recovery.take_return_tab()
                && let Some(index) = self.tabs.iter().position(|t| t.id == return_id)
            {
                self.active = index;
                self.first_visible = None;
            }
            self.snap_to_cursor();
            let mut warnings = self.recovery.take_deferred_warnings();
            match choice_message {
                Some((msg, true)) => {
                    warnings.push(msg);
                    self.set_message(format!(" {}", warnings.join("; ")));
                }
                Some((msg, false)) if warnings.is_empty() => {
                    self.set_message(msg);
                }
                _ if !warnings.is_empty() => {
                    self.set_message(format!(" {}", warnings.join("; ")));
                }
                _ => {}
            }
        }
    }

    pub(crate) fn observe_caches(
        &mut self,
        now: Instant,
    ) {
        self.sync_caches_with_writes(now, false);
    }

    pub(crate) fn sync_caches(
        &mut self,
        now: Instant,
    ) {
        self.sync_caches_with_writes(now, true);
    }

    fn sync_caches_with_writes(
        &mut self,
        now: Instant,
        allow_writes: bool,
    ) {
        if !self.cache.is_enabled() {
            return;
        }
        for tab in &mut self.tabs {
            let Some(path) = tab.path.as_deref() else {
                continue;
            };
            let rev = tab.document.revision();
            let action = if allow_writes {
                tab.cache.step(rev, || tab.document.dirty(), now)
            } else {
                tab.cache.observe(rev, || tab.document.dirty(), now)
            };
            match action {
                cache::CacheSyncAction::None => {}
                cache::CacheSyncAction::Write => {
                    self.cache
                        .submit_write(path.to_path_buf(), tab.document.text.clone());
                }
                cache::CacheSyncAction::Remove => {
                    self.cache.submit_remove(path.to_path_buf());
                }
            }
        }
    }

    pub(crate) fn cache_debounce_deadline(&self) -> Option<Instant> {
        if !self.cache.is_enabled() {
            return None;
        }
        self.tabs
            .iter()
            .filter(|tab| tab.path.is_some())
            .filter_map(|tab| tab.cache.debounce_deadline())
            .min()
    }

    pub(crate) fn clear_tab_cache_after_save(
        &mut self,
        index: usize,
        previous_path: Option<&Path>,
        is_new_target: bool,
    ) -> Option<String> {
        let rev = self.tabs[index].document.revision();
        let had_entry = self.tabs[index].cache.has_entry();
        self.tabs[index].cache.on_saved(rev, is_new_target);
        if had_entry && let Some(path) = previous_path {
            self.cache.submit_remove(path.to_path_buf());
        }
        if is_new_target {
            self.probe_cache_for_tab(index)
        } else {
            None
        }
    }

    pub(crate) fn clear_tab_cache_on_discard(
        &self,
        tab: &Tab,
    ) {
        if tab.cache.has_entry()
            && let Some(path) = tab.path.as_deref()
        {
            self.cache.submit_remove(path.to_path_buf());
        }
    }

    pub(crate) fn clear_all_caches_for_exit(&mut self) {
        for tab in &self.tabs {
            if tab.cache.has_entry()
                && let Some(path) = tab.path.as_deref()
            {
                self.cache.submit_remove(path.to_path_buf());
            }
        }
        self.cache.flush();
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::io;
    use std::path::PathBuf;
    use std::time::Duration;
    use std::time::Instant;

    use super::super::Editor;
    use super::super::step_editor;
    use crate::cache::CACHE_DEBOUNCE;
    use crate::cache::CacheStore;
    use crate::document::Document;
    use crate::markdown;
    use crate::selection::Selection;
    use crate::style::Size;
    use crate::tabs::Tab;
    use crate::terminal::event::Event;
    use crate::terminal::event::KeyCode;
    use crate::terminal::event::KeyEvent;
    use crate::terminal::event::KeyModifiers;
    use crate::terminal::event::MouseButton;
    use crate::terminal::event::MouseEvent;
    use crate::terminal::event::MouseEventKind;

    #[test]
    fn step_editor_debounces_blind_cache_writes_and_clears_on_undo_to_clean() {
        let path = PathBuf::from("notes.md");
        let store = CacheStore::in_memory();
        let mut editor = Editor::with_cache(
            vec![Tab::new(path.clone(), Document::new("base".into()))],
            false,
            store.clone(),
        );
        let t0 = Instant::now();
        let clock = Cell::new(t0);
        let inputs = RefCell::new(VecDeque::from([
            Event::Key(KeyEvent::new(KeyCode::Char('A'), KeyModifiers::NONE)),
            Event::Key(KeyEvent::new(KeyCode::Char('B'), KeyModifiers::NONE)),
        ]));

        // First keystroke arms debounce without writing.
        assert!(
            !step_editor(
                &mut editor,
                Size::new(80, 24),
                |_, _, _, _, _, _| Ok(()),
                |_| Ok(!inputs.borrow().is_empty()),
                || Ok(inputs.borrow_mut().pop_front().unwrap()),
                || clock.get(),
            )
            .unwrap()
        );
        assert_eq!(store.load(&path).unwrap(), None);

        // Second keystroke pushes debounce back; queued input drains ahead of
        // an elapsed deadline.
        clock.set(t0 + Duration::from_millis(400));
        assert!(
            !step_editor(
                &mut editor,
                Size::new(80, 24),
                |_, _, _, _, _, _| Ok(()),
                |_| Ok(!inputs.borrow().is_empty()),
                || Ok(inputs.borrow_mut().pop_front().unwrap()),
                || clock.get(),
            )
            .unwrap()
        );
        clock.set(t0 + Duration::from_millis(400) + CACHE_DEBOUNCE + Duration::from_millis(200));
        inputs.borrow_mut().push_back(Event::Key(KeyEvent::new(
            KeyCode::Char('Z'),
            KeyModifiers::NONE,
        )));
        assert!(
            !step_editor(
                &mut editor,
                Size::new(80, 24),
                |_, _, _, _, _, _| Ok(()),
                |_| Ok(!inputs.borrow().is_empty()),
                || Ok(inputs.borrow_mut().pop_front().unwrap()),
                || clock.get(),
            )
            .unwrap()
        );
        assert_eq!(store.load(&path).unwrap(), None);

        // Waiting the debounce window flushes the full document.
        let mut waited = Vec::new();
        assert!(
            !step_editor(
                &mut editor,
                Size::new(80, 24),
                |_, _, _, _, _, _| Ok(()),
                |timeout| {
                    if !timeout.is_zero() {
                        waited.push(timeout);
                        clock.set(clock.get() + timeout);
                    }
                    Ok(false)
                },
                || panic!("no input expected during debounce wait"),
                || clock.get(),
            )
            .unwrap()
        );
        assert_eq!(waited, vec![CACHE_DEBOUNCE]);
        assert_eq!(store.load(&path).unwrap().as_deref(), Some("ABZbase"));

        // External process tramples the cache entry; next edit blindly
        // overwrites it after debounce.
        store
            .write_rope(&path, &crop::Rope::from("from other process"))
            .unwrap();
        let t_edit = clock.get() + Duration::from_secs(2);
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('C'), KeyModifiers::NONE)),
            80,
            24,
            t_edit,
        );
        editor.sync_caches(t_edit);
        assert_eq!(
            store.load(&path).unwrap().as_deref(),
            Some("from other process")
        );
        editor.sync_caches(t_edit + CACHE_DEBOUNCE);
        assert_eq!(store.load(&path).unwrap().as_deref(), Some("ABZCbase"));

        // Undoing back to clean removes the cache entry.
        while editor.tabs[0].document.dirty() {
            editor.send(
                Event::Key(KeyEvent::new(KeyCode::Char('z'), KeyModifiers::CONTROL)),
                80,
                24,
                t_edit + Duration::from_secs(5),
            );
        }
        editor.sync_caches(t_edit + Duration::from_secs(5));
        assert_eq!(store.load(&path).unwrap(), None);
    }

    #[test]
    fn recovery_dialog_handles_restore_continue_and_delete_via_keyboard_and_mouse() {
        let doc_dir = tempfile::tempdir().unwrap();
        let store = CacheStore::in_memory();
        let t0 = Instant::now();

        // 1. (R)estore via keyboard shortcut, preserving undo/redo newline
        //    convention without materializing the full source string.
        let restore_path = doc_dir.path().join("restore.md");
        std::fs::write(&restore_path, "disk version\n").unwrap();
        store
            .write_rope(&restore_path, &crop::Rope::from("cached version\r\n"))
            .unwrap();
        let mut editor = Editor::with_cache(
            vec![Tab::new(
                restore_path.clone(),
                Document::new("disk version\n".into()),
            )],
            false,
            store.clone(),
        );
        let original_selection = Selection {
            anchor: 5,
            cursor: 12,
            drag_reveal: None,
        };
        editor.tabs[0].selection = original_selection;
        assert!(editor.recovery.is_open());
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE)),
            80,
            24,
            t0,
        );
        assert!(!editor.recovery.is_open());
        assert_eq!(editor.tabs[0].document.source(), "cached version\r\n");
        assert_eq!(editor.tabs[0].newline, "\r\n");
        assert_eq!(editor.tabs[0].selection, Selection::at(0));
        assert!(editor.tabs[0].document.dirty());

        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('z'), KeyModifiers::CONTROL)),
            80,
            24,
            t0,
        );
        assert!(editor.tabs[0].document.source.get().is_none());
        assert_eq!(editor.tabs[0].newline, "\n");
        assert_eq!(editor.tabs[0].selection, original_selection);
        assert_eq!(editor.tabs[0].document.source(), "disk version\n");
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL)),
            80,
            24,
            t0,
        );
        assert_eq!(editor.tabs[0].newline, "\r\n");
        assert_eq!(editor.tabs[0].selection, Selection::at(0));

        // Ctrl-S saves the restored draft and removes the cache entry.
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL)),
            80,
            24,
            t0,
        );
        assert_eq!(
            std::fs::read_to_string(&restore_path).unwrap(),
            "cached version\r\n"
        );
        assert_eq!(store.load(&restore_path).unwrap(), None);

        // Restoring a single-line draft over a CRLF file preserves CRLF.
        let crlf_path = PathBuf::from("crlf.md");
        store
            .write_rope(&crlf_path, &crop::Rope::from("single line draft"))
            .unwrap();
        let mut crlf_editor = Editor::with_cache(
            vec![Tab::new(crlf_path, Document::new("one\r\ntwo".into()))],
            false,
            store.clone(),
        );
        crlf_editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE)),
            80,
            24,
            t0,
        );
        assert_eq!(crlf_editor.tabs[0].newline, "\r\n");

        // 2. (C)ontinue without caching via mouse hover and left-click.
        let continue_path = doc_dir.path().join("continue.md");
        std::fs::write(&continue_path, "disk text").unwrap();
        store
            .write_rope(&continue_path, &crop::Rope::from("cached text"))
            .unwrap();
        let mut editor = Editor::with_cache(
            vec![Tab::new(
                continue_path.clone(),
                Document::new("disk text".into()),
            )],
            false,
            store.clone(),
        );
        let view = editor.visible_recovery_dialog(80, 24).unwrap();
        editor.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Moved,
                column: view.rect.x + 3,
                row: view.options_top_y + 1,
                modifiers: KeyModifiers::NONE,
            }),
            80,
            24,
            t0,
        );
        assert_eq!(editor.visible_recovery_dialog(80, 24).unwrap().selected, 1);
        editor.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: view.rect.x + 3,
                row: view.options_top_y + 1,
                modifiers: KeyModifiers::NONE,
            }),
            80,
            24,
            t0,
        );
        assert!(!editor.recovery.is_open());
        assert!(editor.tabs[0].cache.is_disabled());
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('!'), KeyModifiers::NONE)),
            80,
            24,
            t0,
        );
        editor.sync_caches(t0);
        editor.sync_caches(t0 + CACHE_DEBOUNCE);
        assert_eq!(
            store.load(&continue_path).unwrap().as_deref(),
            Some("cached text")
        );

        // 3. (D)elete cached document and continue via arrow keys + Enter.
        let delete_path = PathBuf::from("delete.md");
        store
            .write_rope(&delete_path, &crop::Rope::from("stale cache"))
            .unwrap();
        let mut editor = Editor::with_cache(
            vec![Tab::new(delete_path.clone(), Document::new("fresh".into()))],
            false,
            store.clone(),
        );
        for code in [KeyCode::Down, KeyCode::Down, KeyCode::Enter] {
            editor.send(
                Event::Key(KeyEvent::new(code, KeyModifiers::NONE)),
                80,
                24,
                t0,
            );
        }
        assert!(!editor.recovery.is_open());
        assert_eq!(store.load(&delete_path).unwrap(), None);
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('+'), KeyModifiers::NONE)),
            80,
            24,
            t0,
        );
        editor.sync_caches(t0);
        editor.sync_caches(t0 + CACHE_DEBOUNCE);
        assert_eq!(store.load(&delete_path).unwrap().as_deref(), Some("+fresh"));
    }

    #[test]
    fn recovery_triggers_for_multi_tab_startup_open_file_links_and_history_navigation() {
        let doc_dir = tempfile::tempdir().unwrap();
        let store = CacheStore::in_memory();
        let t0 = Instant::now();

        let a = doc_dir.path().join("a.md");
        let b = doc_dir.path().join("b.md");
        let c = doc_dir.path().join("c.md");
        let d = doc_dir.path().join("d.md");
        std::fs::write(&a, "link [d](d.md)\n").unwrap();
        std::fs::write(&b, "b disk").unwrap();
        std::fs::write(&c, "c disk").unwrap();
        std::fs::write(&d, "d disk").unwrap();
        store.write_rope(&b, &crop::Rope::from("b cached")).unwrap();
        store.write_rope(&c, &crop::Rope::from("c cached")).unwrap();

        let mut editor = Editor::with_cache(
            vec![
                Tab::new(a.clone(), Document::new("link [d](d.md)\n".into())),
                Tab::new(b.clone(), Document::new("b disk".into())),
                Tab::new(c.clone(), Document::new("c disk".into())),
            ],
            false,
            store.clone(),
        );
        assert_eq!(editor.active, 1);
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE)),
            80,
            24,
            t0,
        );
        assert_eq!(editor.active, 2);
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE)),
            80,
            24,
            t0,
        );
        assert!(!editor.recovery.is_open());
        assert_eq!(editor.active, 0);
        assert_eq!(editor.tabs[1].document.source(), "b cached");
        assert_eq!(store.load(&c).unwrap(), None);

        // Open file, follow link, and history navigation all probe cache.
        store.write_rope(&d, &crop::Rope::from("d cached")).unwrap();
        editor.open_file_tab(d.clone());
        assert!(editor.recovery.is_open());
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE)),
            80,
            24,
            t0,
        );
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL)),
            80,
            24,
            t0,
        );
        assert_eq!(store.load(&d).unwrap().as_deref(), Some("d cached"));
        editor.active = 0;
        editor.follow_link(markdown::Target::Url("d.md".into()), false);
        assert!(editor.recovery.is_open());
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE)),
            80,
            24,
            t0,
        );
        assert_eq!(store.load(&d).unwrap(), None);

        store
            .write_rope(&a, &crop::Rope::from("a history cache"))
            .unwrap();
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Left, KeyModifiers::ALT)),
            80,
            24,
            t0,
        );
        assert!(editor.recovery.is_open());
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE)),
            80,
            24,
            t0,
        );
        assert_eq!(
            editor.tabs[editor.active].document.source(),
            "a history cache"
        );
    }

    #[test]
    fn cache_lifecycle_cleans_owned_entries_preserves_unowned_and_handles_small_terminals() {
        let doc_dir = tempfile::tempdir().unwrap();
        let store = CacheStore::in_memory();
        let t0 = Instant::now();

        // Reload, Save As, and confirmed Ctrl-Q clean up owned entries while
        // preserving unowned entries.
        let reload_path = doc_dir.path().join("reload.md");
        std::fs::write(&reload_path, "disk").unwrap();
        let mut editor = Editor::with_cache(
            vec![Tab::new(reload_path.clone(), Document::new("disk".into()))],
            false,
            store.clone(),
        );
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('!'), KeyModifiers::NONE)),
            80,
            24,
            t0,
        );
        editor.sync_caches(t0);
        editor.sync_caches(t0 + CACHE_DEBOUNCE);
        assert_eq!(store.load(&reload_path).unwrap().as_deref(), Some("!disk"));
        for _ in 0..2 {
            editor.send(
                Event::Key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL)),
                80,
                24,
                t0,
            );
        }
        assert_eq!(store.load(&reload_path).unwrap(), None);

        let save_as_target = doc_dir.path().join("saved_as.md");
        store
            .write_rope(&save_as_target, &crop::Rope::from("unowned draft"))
            .unwrap();
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('?'), KeyModifiers::NONE)),
            80,
            24,
            t0,
        );
        editor.sync_caches(t0);
        editor.sync_caches(t0 + CACHE_DEBOUNCE);
        editor.save_active_to(save_as_target.clone(), None);
        assert_eq!(store.load(&reload_path).unwrap(), None);
        assert!(editor.recovery.is_open());
        assert_eq!(
            store.load(&save_as_target).unwrap().as_deref(),
            Some("unowned draft")
        );
        // Choosing (C)ontinue without caching preserves the destination draft
        // even after subsequent edits and debounce expiry.
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE)),
            80,
            24,
            t0,
        );
        assert!(!editor.recovery.is_open());
        assert!(editor.tabs[0].cache.is_disabled());
        let t_after = t0 + Duration::from_secs(5);
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('+'), KeyModifiers::NONE)),
            80,
            24,
            t_after,
        );
        editor.sync_caches(t_after);
        editor.sync_caches(t_after + CACHE_DEBOUNCE);
        assert_eq!(
            store.load(&save_as_target).unwrap().as_deref(),
            Some("unowned draft")
        );

        // Save As to a destination with an existing draft where the user
        // chooses (D)elete removes the stale draft and resumes caching.
        let save_as_delete = doc_dir.path().join("saved_as_delete.md");
        store
            .write_rope(&save_as_delete, &crop::Rope::from("stale target draft"))
            .unwrap();
        editor.save_active_to(save_as_delete.clone(), None);
        assert!(editor.recovery.is_open());
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE)),
            80,
            24,
            t_after,
        );
        assert!(!editor.recovery.is_open());
        assert_eq!(store.load(&save_as_delete).unwrap(), None);
        let t_resume = t_after + Duration::from_secs(5);
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('!'), KeyModifiers::NONE)),
            80,
            24,
            t_resume,
        );
        editor.sync_caches(t_resume);
        editor.sync_caches(t_resume + CACHE_DEBOUNCE);
        assert_eq!(
            store.load(&save_as_delete).unwrap().as_deref(),
            Some("d?+!isk")
        );

        // Save As to a destination with an unreadable cache disables caching
        // and warns in the saved status message instead of overwriting it.
        let save_as_corrupt = doc_dir.path().join("saved_as_corrupt.md");
        store.fail_reads(&save_as_corrupt, io::ErrorKind::InvalidData);
        editor.save_active_to(save_as_corrupt.clone(), None);
        assert!(!editor.recovery.is_open());
        assert!(editor.tabs[0].cache.is_disabled());
        assert!(editor.status().contains("Saved"));
        assert!(editor.status().contains("unreadable"));

        // Unreadable cache and failed Delete in recovery disable caching
        // gracefully without panicking.
        let corrupt = PathBuf::from("corrupt.md");
        store.fail_reads(&corrupt, io::ErrorKind::InvalidData);
        let corrupt_editor = Editor::with_cache(
            vec![Tab::new(corrupt, Document::new("valid".into()))],
            false,
            store.clone(),
        );
        assert!(!corrupt_editor.recovery.is_open());
        assert!(corrupt_editor.tabs[0].cache.is_disabled());
        assert!(corrupt_editor.status().contains("unreadable"));

        let del_fail = PathBuf::from("del_fail.md");
        store
            .write_rope(&del_fail, &crop::Rope::from("undeletable draft"))
            .unwrap();
        store.fail_removes(&del_fail, io::ErrorKind::PermissionDenied);
        let mut del_fail_editor = Editor::with_cache(
            vec![Tab::new(del_fail, Document::new("disk".into()))],
            false,
            store.clone(),
        );
        del_fail_editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE)),
            80,
            24,
            t0,
        );
        assert!(!del_fail_editor.recovery.is_open());
        assert!(del_fail_editor.tabs[0].cache.is_disabled());
        assert!(del_fail_editor.status().contains("Failed to delete cache"));

        // Small terminal (< 44x10) blocks destructive choices while allowing
        // safe Ctrl-Q exit without touching pending recovery drafts.
        let tiny_path = PathBuf::from("tiny.md");
        store
            .write_rope(&tiny_path, &crop::Rope::from("precious draft"))
            .unwrap();
        let mut tiny_editor = Editor::with_cache(
            vec![Tab::new(tiny_path.clone(), Document::new("disk".into()))],
            false,
            store.clone(),
        );
        assert!(tiny_editor.recovery.is_open());
        tiny_editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE)),
            30,
            8,
            t0,
        );
        assert!(tiny_editor.recovery.is_open());
        assert_eq!(
            store.load(&tiny_path).unwrap().as_deref(),
            Some("precious draft")
        );
        assert!(tiny_editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL)),
            30,
            8,
            t0,
        ));
        assert_eq!(
            store.load(&tiny_path).unwrap().as_deref(),
            Some("precious draft")
        );
    }

    #[test]
    fn startup_unreadable_cache_warnings_preserve_all_paths_and_survive_recovery() {
        let store = CacheStore::in_memory();
        let t0 = Instant::now();

        let bad_a = PathBuf::from("bad_a.md");
        let bad_b = PathBuf::from("bad_b.md");
        let good = PathBuf::from("good.md");
        store.fail_reads(&bad_a, io::ErrorKind::InvalidData);
        store.fail_reads(&bad_b, io::ErrorKind::PermissionDenied);
        store
            .write_rope(&good, &crop::Rope::from("good cached"))
            .unwrap();

        // Multiple unreadable startup files report every affected path.
        let both_bad = Editor::with_cache(
            vec![
                Tab::new(bad_a.clone(), Document::new("a".into())),
                Tab::new(bad_b.clone(), Document::new("b".into())),
            ],
            false,
            store.clone(),
        );
        assert!(!both_bad.recovery.is_open());
        assert!(both_bad.tabs[0].cache.is_disabled());
        assert!(both_bad.tabs[1].cache.is_disabled());
        assert!(both_bad.status().contains("bad_a.md"));
        assert!(both_bad.status().contains("bad_b.md"));
        assert!(both_bad.status().contains("caching disabled"));

        // Mixed unreadable and recoverable startup files keep the unreadable
        // warning until the recovery queue finishes.
        let mut mixed = Editor::with_cache(
            vec![
                Tab::new(bad_a.clone(), Document::new("a".into())),
                Tab::new(good.clone(), Document::new("good disk".into())),
            ],
            false,
            store.clone(),
        );
        assert!(mixed.recovery.is_open());
        assert!(mixed.tabs[0].cache.is_disabled());
        assert_eq!(mixed.active, 1);
        mixed.send(
            Event::Key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE)),
            80,
            24,
            t0,
        );
        assert!(!mixed.recovery.is_open());
        assert_eq!(mixed.active, 0);
        assert_eq!(mixed.tabs[1].document.source(), "good cached");
        assert!(mixed.status().contains("bad_a.md"));
        assert!(mixed.status().contains("unreadable"));
        assert!(mixed.status().contains("caching disabled"));

        // A failed deletion on an earlier queued dialog stays visible after
        // subsequent dialogs finish.
        let del_fail = PathBuf::from("del_fail_first.md");
        store
            .write_rope(&del_fail, &crop::Rope::from("undeletable"))
            .unwrap();
        store.fail_removes(&del_fail, io::ErrorKind::PermissionDenied);
        let mut queued_fail = Editor::with_cache(
            vec![
                Tab::new(del_fail.clone(), Document::new("disk 1".into())),
                Tab::new(good.clone(), Document::new("disk 2".into())),
            ],
            false,
            store.clone(),
        );
        assert!(queued_fail.recovery.is_open());
        queued_fail.send(
            Event::Key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE)),
            44,
            10,
            t0,
        );
        assert!(queued_fail.recovery.is_open());
        assert!(queued_fail.tabs[0].cache.is_disabled());
        queued_fail.send(
            Event::Key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE)),
            44,
            10,
            t0,
        );
        assert!(!queued_fail.recovery.is_open());
        assert_eq!(queued_fail.tabs[1].document.source(), "good cached");
        assert!(queued_fail.status().contains("Failed to delete cache"));
        assert!(queued_fail.status().contains("del_fail_first.md"));
    }
}
