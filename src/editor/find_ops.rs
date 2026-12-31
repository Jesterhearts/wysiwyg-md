use std::collections::HashMap;
use std::ops::Range;

use super::Editor;
use super::nav_ops::tab_location;
use super::update_stable_preview;
use crate::editing::EditDelta;
use crate::find;
use crate::markdown;
use crate::navigation::NavigationHistory;
use crate::selection::Selection;
use crate::tabs::Tab;

pub fn active_highlights<'a>(
    find: &'a find::Find,
    tab: &'a Tab,
) -> find::Highlights<'a> {
    let mut highlights = find.highlights();
    if highlights.active.is_none()
        && let Some(matched) = tab.last_match.as_ref()
        && (tab.selection.drag_reveal.is_some() || matched.selection == tab.selection.range())
    {
        highlights.active = Some(&matched.exact);
    }
    highlights
}

pub fn set_details_open(
    overrides: &mut HashMap<usize, bool>,
    open_tag_start: usize,
    default_open: bool,
    next_open: bool,
) {
    if next_open == default_open {
        overrides.remove(&open_tag_start);
    } else {
        overrides.insert(open_tag_start, next_open);
    }
}

#[allow(clippy::too_many_arguments)]
#[cfg_attr(not(test), allow(dead_code))]
pub fn apply_find(
    outcome: find::FindOutcome,
    tabs: &mut [Tab],
    active: &mut usize,
    first_visible: &mut Option<usize>,
    find: &mut find::Find,
    syntax: &mut markdown::SyntaxCache,
    follow: &mut bool,
    scrolled: &mut bool,
) {
    apply_find_with_history(
        outcome,
        tabs,
        active,
        first_visible,
        find,
        syntax,
        follow,
        scrolled,
        None,
        false,
    );
}

#[allow(clippy::too_many_arguments)]
pub(super) fn apply_find_with_history(
    outcome: find::FindOutcome,
    tabs: &mut [Tab],
    active: &mut usize,
    first_visible: &mut Option<usize>,
    find: &mut find::Find,
    syntax: &mut markdown::SyntaxCache,
    follow: &mut bool,
    scrolled: &mut bool,
    mut history: Option<&mut NavigationHistory>,
    step: bool,
) {
    match outcome {
        find::FindOutcome::Stay => *follow = false,
        find::FindOutcome::Closed => {
            *follow = !*scrolled;
            if let Some(history) = history {
                history.pin_current();
            }
        }
        find::FindOutcome::Jump(range) => {
            let tab = &mut tabs[*active];
            let origin = tab_location(tab);
            let origin_dist = history
                .as_deref()
                .and_then(|h| h.current_offset_in(origin.tab_id))
                .map_or(usize::MAX, |cur| {
                    tab.document.line_distance(cur, origin.offset)
                });
            let blocks = tab.document.details_blocks_if_present(syntax);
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
            if let Some(history) = history {
                let destination = tab_location(tab);
                if step {
                    history.record_jump(origin, destination, |_, _| origin_dist);
                } else {
                    history.record_find_preview(origin, destination, |_, _| origin_dist);
                }
            }
            *follow = true;
            *scrolled = false;
        }
        find::FindOutcome::RestoreOrigin { selection, reveal } => {
            let tab = &mut tabs[*active];
            tab.selection = Selection {
                anchor: tab.document.snap_boundary(selection.anchor, false),
                cursor: tab.document.snap_boundary(selection.cursor, true),
                drag_reveal: None,
            };
            let restored = tab.selection.range();
            tab.last_match = reveal.map(|exact| find::MatchReveal {
                exact,
                selection: restored,
            });
            tab.preferred_caret = None;
            tab.revealed_inline_image = None;
            if let Some(history) = history {
                history.restore_find_roam(tab_location(tab));
            }
            *follow = true;
            *scrolled = false;
        }
        find::FindOutcome::Copy
        | find::FindOutcome::Cut
        | find::FindOutcome::Paste
        | find::FindOutcome::ReplaceOne { .. }
        | find::FindOutcome::ReplaceAll { .. } => {
            unreachable!("editor-owned find outcomes are handled by Editor")
        }
        find::FindOutcome::NextTab | find::FindOutcome::PrevTab => {
            let count = tabs.len();
            let origin = tab_location(&tabs[*active]);
            let origin_dist = history
                .as_deref()
                .and_then(|h| h.current_offset_in(origin.tab_id))
                .map_or(usize::MAX, |cur| {
                    tabs[*active].document.line_distance(cur, origin.offset)
                });
            *first_visible = None;
            *active = if outcome == find::FindOutcome::NextTab {
                (*active + 1) % count
            } else {
                (*active + count - 1) % count
            };
            if let Some(history) = history.as_deref_mut() {
                let destination = tab_location(&tabs[*active]);
                history.record_jump(origin, destination, |_, _| origin_dist);
            }
            let tab = &tabs[*active];
            let switched = find.switch_tab(
                &tab.document.text,
                tab.selection,
                tab.active_match().cloned(),
            );
            apply_find_with_history(
                switched,
                tabs,
                active,
                first_visible,
                find,
                syntax,
                follow,
                scrolled,
                history,
                false,
            );
        }
    }
}

impl Editor {
    pub(super) fn apply_find_outcome(
        &mut self,
        outcome: find::FindOutcome,
        step: bool,
    ) {
        apply_find_with_history(
            outcome,
            &mut self.tabs,
            &mut self.active,
            &mut self.first_visible,
            &mut self.find,
            &mut self.syntax,
            &mut self.follow,
            &mut self.scrolled,
            Some(&mut self.history),
            step,
        );
    }

    pub(super) fn replace_one_match(
        &mut self,
        range: Range<usize>,
        replacement: &str,
    ) {
        let tab = &mut self.tabs[self.active];
        if range.end > tab.document.text.byte_len() {
            return;
        }
        let tab_id = tab.id;
        let changed = tab.document.text.byte_slice(range.clone()) != replacement;
        tab.adjust_details_after_edit(&range, replacement.len());
        update_stable_preview(
            &mut tab.stable_image_preview,
            &range,
            replacement,
            &tab.document.text,
        );
        let search_from = range.start + replacement.len();
        let end = tab
            .document
            .replace(tab.selection, range.clone(), replacement, None);
        tab.selection = Selection::at(end);
        tab.last_match = None;
        tab.preferred_caret = None;
        tab.revealed_inline_image = None;
        if changed {
            self.history
                .adjust_after_edit(tab_id, &range, replacement.len());
            self.record_edit();
        }
        let outcome =
            self.find
                .after_replace(&self.tabs[self.active].document.text, search_from, end);
        self.apply_find_outcome(outcome, true);
    }

    pub(super) fn replace_all_matches(
        &mut self,
        matches: &[Range<usize>],
        replacement: &str,
    ) {
        let Some(first) = matches.first() else {
            return;
        };
        let last = matches.last().expect("non-empty matches");
        let tab = &mut self.tabs[self.active];
        if last.end > tab.document.text.byte_len() {
            return;
        }
        let tab_id = tab.id;
        let changed_matches: Vec<Range<usize>> = matches
            .iter()
            .filter(|m| tab.document.text.byte_slice((*m).clone()) != replacement)
            .cloned()
            .collect();
        let span = first.start..last.end;
        let mut built = String::with_capacity(span.len());
        let mut cursor = span.start;
        for m in matches {
            if m.start > cursor {
                for chunk in tab.document.text.byte_slice(cursor..m.start).chunks() {
                    built.push_str(chunk);
                }
            }
            built.push_str(replacement);
            cursor = m.end;
        }
        for m in matches.iter().rev() {
            tab.adjust_details_after_edit(m, replacement.len());
        }
        update_stable_preview(
            &mut tab.stable_image_preview,
            &span,
            &built,
            &tab.document.text,
        );
        let deltas: Vec<EditDelta> = changed_matches
            .iter()
            .map(|m| EditDelta {
                start: m.start,
                removed_len: m.len(),
                inserted_len: replacement.len(),
            })
            .collect();
        let search_from = span.start + built.len();
        let end = tab
            .document
            .replace_with_deltas(tab.selection, span, &built, deltas);
        tab.selection = Selection::at(end);
        tab.last_match = None;
        tab.preferred_caret = None;
        tab.revealed_inline_image = None;
        if !changed_matches.is_empty() {
            for m in changed_matches.iter().rev() {
                self.history.adjust_after_edit(tab_id, m, replacement.len());
            }
            self.record_edit();
        }
        let outcome =
            self.find
                .after_replace(&self.tabs[self.active].document.text, search_from, end);
        self.apply_find_outcome(outcome, true);
        self.message = format!(
            " Replaced {} match{}",
            matches.len(),
            if matches.len() == 1 { "" } else { "es" }
        );
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use crate::document::Document;
    use crate::render::Screen;
    use crate::render::scaled;
    use crate::selection::Selection;
    use crate::style::AnsiColor;
    use crate::style::Effects;
    use crate::style::MATCH_STYLE;
    use crate::style::SELECTION_STYLE;
    use crate::tabs::Tab;
    use crate::terminal::event::KeyCode;
    use crate::terminal::event::KeyModifiers;

    #[test]
    fn find_highlights_matches_in_text_inline_code_tables_and_scaled_headings() {
        let text = "# Hi foo\n`foo` and foo\n|a|foo|\n|-|-|\n|foo|b|";
        let mut find = crate::find::Find::default();
        let rope = crop::Rope::from(text);
        let crate::find::FindOutcome::Jump(first) = find.open(&rope, Selection::at(0), None) else {
            // Query starts empty; paste "foo" to populate matches.
            let crate::find::FindOutcome::Jump(first) = find.paste("foo", &rope) else {
                panic!("expected match");
            };
            let selection = Selection {
                anchor: first.start,
                cursor: first.end,
                drag_reveal: None,
            };
            let page = crate::layout::layout(
                text,
                selection,
                find.highlights(),
                30,
                10,
                true,
                &mut Default::default(),
            );
            // Active match on the scaled heading uses blue selection highlight.
            let mut out = Vec::new();
            scaled(&mut out, &page.rows[0], 0).unwrap();
            let osc = String::from_utf8(out).unwrap();
            let expected_sel = SELECTION_STYLE.bold().render().to_string();
            assert!(osc.contains(&expected_sel));

            // Step to the second match (`foo`), so the heading becomes a
            // non-active yellow match and inline code is selected in blue.
            let crate::find::FindKey::Handled(crate::find::FindOutcome::Jump(second)) = find
                .handle_key(
                    crate::terminal::event::KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
                    &rope,
                )
            else {
                panic!("expected second match");
            };
            let selection = Selection {
                anchor: second.start,
                cursor: second.end,
                drag_reveal: None,
            };
            let page = crate::layout::layout(
                text,
                selection,
                find.highlights(),
                30,
                10,
                true,
                &mut Default::default(),
            );
            let mut out = Vec::new();
            scaled(&mut out, &page.rows[0], 0).unwrap();
            let osc = String::from_utf8(out).unwrap();
            let expected_match = MATCH_STYLE.bold().render().to_string();
            assert!(osc.contains(&expected_match));

            let mut buffer = Screen::new(30, 12);
            let find_bar = crate::render::FindBar::new(&find.view(), 30, 2);
            crate::render::body(
                &mut buffer,
                &page,
                0,
                11,
                &crate::render::Footer::Find(&find_bar),
                &Default::default(),
            );
            // Row 3 is "`foo` and foo" (after 3-row scaled heading).
            // `foo` is revealed because active match is inside it: '`' at x=0,
            // 'f' at x=1. The surrounding backticks remain styled as inline
            // code while the selected match drops INVERT for the blue
            // selection highlight.
            assert_eq!(buffer[(0, 3)].symbol(), "`");
            assert!(buffer[(0, 3)].style.get_effects().contains(Effects::INVERT));
            assert_eq!(buffer[(4, 3)].symbol(), "`");
            assert!(buffer[(4, 3)].style.get_effects().contains(Effects::INVERT));
            assert_eq!(buffer[(1, 3)].symbol(), "f");
            assert_eq!(
                buffer[(1, 3)].style.get_bg_color(),
                Some(AnsiColor::Blue.into())
            );
            assert_eq!(
                buffer[(1, 3)].style.get_fg_color(),
                Some(AnsiColor::BrightWhite.into())
            );
            assert!(!buffer[(1, 3)].style.get_effects().contains(Effects::INVERT));
            // Second "foo" on that line is a non-active match (black on
            // yellow).
            assert_eq!(buffer[(10, 3)].symbol(), "f");
            assert_eq!(
                buffer[(10, 3)].style.get_bg_color(),
                Some(AnsiColor::Yellow.into())
            );
            assert_eq!(
                buffer[(10, 3)].style.get_fg_color(),
                Some(AnsiColor::Black.into())
            );
            // Table cell "foo" on row 4 (header) and row 6 (body) also
            // highlight yellow.
            assert_eq!(buffer[(5, 4)].symbol(), "f");
            assert_eq!(
                buffer[(5, 4)].style.get_bg_color(),
                Some(AnsiColor::Yellow.into())
            );
            assert_eq!(buffer[(1, 6)].symbol(), "f");
            assert_eq!(
                buffer[(1, 6)].style.get_bg_color(),
                Some(AnsiColor::Yellow.into())
            );
            return;
        };
        let _ = first;
        unreachable!("empty initial find should not jump");
    }

    #[test]
    fn find_reveals_closing_inline_delimiters_and_renumbered_list_digits() {
        let text = "**bold** and **other**\n1. a\n1. b";
        let rope = crop::Rope::from(text);
        let mut find = crate::find::Find::default();
        find.open(&rope, Selection::at(0), None);
        // First match is opening "**" (0..2); second match is closing "**"
        // (6..8).
        let crate::find::FindOutcome::Jump(first) = find.paste("**", &rope) else {
            panic!("expected opening **");
        };
        assert_eq!(first, 0..2);
        let crate::find::FindKey::Handled(crate::find::FindOutcome::Jump(second)) = find
            .handle_key(
                crate::terminal::event::KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
                &rope,
            )
        else {
            panic!("expected closing **");
        };
        assert_eq!(second, 6..8);
        let selection = Selection {
            anchor: second.start,
            cursor: second.end,
            drag_reveal: None,
        };
        let page = crate::layout::layout(
            text,
            selection,
            find.highlights(),
            40,
            6,
            false,
            &mut Default::default(),
        );
        let line: String = page.rows[0].glyphs.iter().map(|g| g.text).collect();
        // First "**bold**" reveals so closing "**" is visible, while
        // "**other**" stays previewed.
        assert_eq!(line, "**bold** and other");
        let selected: String = page.rows[0]
            .glyphs
            .iter()
            .filter(|g| g.selected)
            .map(|g| g.text)
            .collect();
        assert_eq!(selected, "**");

        // Searching "1." reveals the original "1" on the second item (which
        // normally displays as "2.").
        let mut find_list = crate::find::Find::default();
        find_list.open(&rope, Selection::at(text.find("1. a").unwrap() + 1), None);
        let crate::find::FindOutcome::Jump(second_item) = find_list.paste("1.", &rope) else {
            panic!("expected second 1.");
        };
        assert_eq!(&text[second_item.clone()], "1.");
        let selection = Selection {
            anchor: second_item.start,
            cursor: second_item.end,
            drag_reveal: None,
        };
        let page = crate::layout::layout(
            text,
            selection,
            find_list.highlights(),
            40,
            6,
            false,
            &mut Default::default(),
        );
        let item_line: String = page.rows[2].glyphs.iter().map(|g| g.text).collect();
        assert_eq!(item_line, "1. b");
    }

    #[test]
    fn apply_find_snaps_combining_graphemes_switches_tabs_and_keeps_source_lazy() {
        let side = "paragraph text\n\n".repeat(3000);
        let first_text = format!("{side}cafe\u{301} end");
        let second_text = "other CAFE file".to_string();
        let mut tabs = vec![
            Tab::new("one.md".into(), Document::new(first_text.clone())),
            Tab::new("two.md".into(), Document::new(second_text.clone())),
        ];
        // Clear cached source to verify searching does not materialize it.
        tabs[0].document.source.take();
        let mut active = 0;
        let mut first_visible = Some(0);
        let mut follow = false;
        let mut scrolled = false;
        let mut find = crate::find::Find::default();

        find.open(&tabs[active].document.text, tabs[active].selection, None);
        let outcome = find.paste("cafe", &tabs[active].document.text);
        crate::editor::apply_find(
            outcome,
            &mut tabs,
            &mut active,
            &mut first_visible,
            &mut find,
            &mut Default::default(),
            &mut follow,
            &mut scrolled,
        );
        assert!(follow);
        assert!(
            tabs[0].document.source.get().is_none(),
            "searching should scan the rope without materializing source"
        );
        // "cafe" ends before U+0301, so snap_range extends cursor past the
        // combining mark.
        let expected_start = first_text.find("cafe").unwrap();
        assert_eq!(
            tabs[0].selection.range(),
            expected_start..expected_start + "cafe\u{301}".len()
        );

        // Ctrl-N while Find is open switches tabs and searches the new tab.
        let crate::find::FindKey::Handled(next_tab) = find.handle_key(
            crate::terminal::event::KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL),
            &tabs[active].document.text,
        ) else {
            panic!("expected tab switch");
        };
        crate::editor::apply_find(
            next_tab,
            &mut tabs,
            &mut active,
            &mut first_visible,
            &mut find,
            &mut Default::default(),
            &mut follow,
            &mut scrolled,
        );
        assert_eq!(active, 1);
        assert_eq!(first_visible, None);
        assert_eq!(&second_text[tabs[1].selection.range()], "CAFE");
    }

    #[test]
    fn closing_find_and_closed_f3_keep_delimiters_and_list_digits_revealed() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let text = "_**bold**_ and **other**\n1. a\n1. b";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("note.md".into(), Document::new(text.into()))],
            false,
        );
        let now = Instant::now();
        let render_lines = |editor: &mut crate::editor::Editor| -> Vec<String> {
            let tab = &editor.tabs[editor.active];
            let index = tab.document.preview(&mut editor.syntax);
            let view = crate::layout::View {
                width: 40,
                height: 6,
                kitty: false,
                explicit_width: false,
                prose: crate::layout::ProseMode::FullWidth,
            };
            let window = view.window(&tab.document.text, index, tab.selection.cursor);
            let page = view.page(
                &window,
                index,
                tab.selection,
                crate::editor::active_highlights(&editor.find, tab),
            );
            page.rows
                .iter()
                .map(|r| r.glyphs.iter().map(|g| g.text).collect())
                .collect()
        };

        // Open Find, search "_", step to closing "_" of "_**bold**_", then
        // press Esc.
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL)),
            40,
            8,
            now,
        );
        editor.send(Event::Paste("_".into()), 40, 8, now);
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            40,
            8,
            now,
        );
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            40,
            8,
            now,
        );
        assert!(!editor.find.is_open());
        // Nested delimiters stay revealed while the closing "_" selection
        // remains active.
        assert_eq!(render_lines(&mut editor)[0], "_**bold**_ and other");

        // Pressing Esc again clears selection and restores preview.
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            40,
            8,
            now,
        );
        assert_eq!(render_lines(&mut editor)[0], "bold and other");

        // Closed F3 on "1." reveals the original digits on the second ordered
        // list item.
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL)),
            40,
            8,
            now,
        );
        editor.send(Event::Paste("1.".into()), 40, 8, now);
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            40,
            8,
            now,
        );
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::F(3), KeyModifiers::NONE)),
            40,
            8,
            now,
        );
        assert_eq!(render_lines(&mut editor)[2], "1. b");

        // Closed F3 visits every match even when multiple matches share one
        // grapheme cluster.
        let mut combining = crate::editor::Editor::new(
            vec![Tab::new(
                "c.md".into(),
                Document::new("a\u{301}\u{301} b\u{301}".into()),
            )],
            false,
        );
        combining.send(
            Event::Key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL)),
            40,
            6,
            now,
        );
        combining.send(Event::Paste("\u{301}".into()), 40, 6, now);
        combining.send(
            Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            40,
            6,
            now,
        );
        assert_eq!(combining.tabs[0].selection.range(), 0..5);
        combining.send(
            Event::Key(KeyEvent::new(KeyCode::F(3), KeyModifiers::NONE)),
            40,
            6,
            now,
        );
        assert_eq!(combining.tabs[0].selection.range(), 0..5);
        assert_eq!(combining.message, " Match 2/3");
        combining.send(
            Event::Key(KeyEvent::new(KeyCode::F(3), KeyModifiers::NONE)),
            40,
            6,
            now,
        );
        assert_eq!(combining.tabs[0].selection.range(), 6..9);
        assert_eq!(combining.message, " Match 3/3");

        // Restoring a stepped closing-delimiter origin after a non-matching
        // query preserves the reveal when Find closes.
        let mut restored = crate::editor::Editor::new(
            vec![Tab::new("r.md".into(), Document::new("**bold**".into()))],
            false,
        );
        restored.send(
            Event::Key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL)),
            40,
            6,
            now,
        );
        restored.send(Event::Paste("**".into()), 40, 6, now);
        restored.send(
            Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            40,
            6,
            now,
        );
        restored.send(
            Event::Key(KeyEvent::new(KeyCode::Char('z'), KeyModifiers::NONE)),
            40,
            6,
            now,
        );
        restored.send(
            Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            40,
            6,
            now,
        );
        assert_eq!(restored.tabs[0].selection.range(), 6..8);
        assert_eq!(render_lines(&mut restored)[0], "**bold**");
    }

    #[test]
    fn clicking_and_dragging_revealed_markdown_after_find_keeps_targets_stationary() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;
        use crate::terminal::event::MouseButton;
        use crate::terminal::event::MouseEvent;
        use crate::terminal::event::MouseEventKind;

        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("note.md".into(), Document::new("**bold**".into()))],
            false,
        );
        let now = Instant::now();

        // Find closing "**" (6..8) so "**bold**" is revealed, then click 'b' at
        // column 2 (both Down and Up at column 2). Layout must stay stationary
        // between Down and Up so clicking places an empty cursor at offset 2.
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL)),
            40,
            6,
            now,
        );
        editor.send(Event::Paste("**".into()), 40, 6, now);
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            40,
            6,
            now,
        );
        assert_eq!(editor.tabs[0].selection.range(), 6..8);
        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
        ] {
            editor.send(
                Event::Mouse(MouseEvent {
                    kind,
                    column: 2,
                    row: 0,
                    modifiers: KeyModifiers::NONE,
                }),
                40,
                6,
                now,
            );
        }
        assert!(!editor.find.is_open());
        assert_eq!(editor.tabs[0].selection, Selection::at(2));

        // Same check after closing Find with Esc (from cursor 2, reopening Find
        // lands directly on closing "**" at 6..8), plus a full drag-and-release
        // from 'b' (column 2) to 'l' (column 4) selecting "bo".
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL)),
            40,
            6,
            now,
        );
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            40,
            6,
            now,
        );
        assert_eq!(editor.tabs[0].selection.range(), 6..8);
        for (kind, col) in [
            (MouseEventKind::Down(MouseButton::Left), 2),
            (MouseEventKind::Drag(MouseButton::Left), 4),
            (MouseEventKind::Up(MouseButton::Left), 4),
        ] {
            editor.send(
                Event::Mouse(MouseEvent {
                    kind,
                    column: col,
                    row: 0,
                    modifiers: KeyModifiers::NONE,
                }),
                40,
                6,
                now,
            );
        }
        assert_eq!(editor.tabs[0].selection.range(), 2..4);
        assert_eq!(&editor.tabs[0].document.source()[2..4], "bo");

        // Clicking a reflowed table after finding a cell word must keep the
        // table reflowed between mouse-down and mouse-up so no unintended
        // selection is created.
        let table_text = "| alpha | beta |\n| --- | --- |\n| 1 | 2 |";
        let mut table_editor = crate::editor::Editor::new(
            vec![Tab::new("t.md".into(), Document::new(table_text.into()))],
            false,
        );
        table_editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL)),
            40,
            8,
            now,
        );
        table_editor.send(Event::Paste("alpha".into()), 40, 8, now);
        // In reflowed "│alpha│beta│", column 3 is 'p' (source offset 4).
        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
        ] {
            table_editor.send(
                Event::Mouse(MouseEvent {
                    kind,
                    column: 3,
                    row: 0,
                    modifiers: KeyModifiers::NONE,
                }),
                40,
                8,
                now,
            );
        }
        assert!(!table_editor.find.is_open());
        assert_eq!(table_editor.tabs[0].selection, Selection::at(4));

        // Switching tabs and returning while Find is open retains the exact
        // match inside a multi-match grapheme cluster (2/3, not 1/3).
        let mut multi = crate::editor::Editor::new(
            vec![
                Tab::new(
                    "one.md".into(),
                    Document::new("a\u{301}\u{301} b\u{301}".into()),
                ),
                Tab::new("two.md".into(), Document::new("x\u{301}".into())),
            ],
            false,
        );
        multi.send(
            Event::Key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL)),
            40,
            6,
            now,
        );
        multi.send(Event::Paste("\u{301}".into()), 40, 6, now);
        multi.send(
            Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            40,
            6,
            now,
        );
        assert_eq!(multi.find.view().current, Some(1));
        multi.send(
            Event::Key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL)),
            40,
            6,
            now,
        );
        assert_eq!(multi.active, 1);
        multi.send(
            Event::Key(KeyEvent::new(KeyCode::PageUp, KeyModifiers::CONTROL)),
            40,
            6,
            now,
        );
        assert_eq!(multi.active, 0);
        assert_eq!(multi.find.view().current, Some(1));
    }

    #[test]
    fn clicking_after_scrolling_away_from_find_match_does_not_snap_view_back() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;
        use crate::terminal::event::MouseButton;
        use crate::terminal::event::MouseEvent;
        use crate::terminal::event::MouseEventKind;

        let text = format!("alpha\n{}", "row\n".repeat(12));
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("note.md".into(), Document::new(text.clone()))],
            false,
        );
        let now = Instant::now();
        // Match "alpha" on line 0, close Find (keeping last_match), scroll down
        // 3 rows, then click the top visible row in a 5-row body (height 6
        // total).
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL)),
            20,
            6,
            now,
        );
        editor.send(Event::Paste("alpha".into()), 20, 6, now);
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            20,
            6,
            now,
        );
        editor.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: 0,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
            20,
            6,
            now,
        );
        let expected = text.find("row\n").unwrap() + 8;
        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
        ] {
            editor.send(
                Event::Mouse(MouseEvent {
                    kind,
                    column: 0,
                    row: 0,
                    modifiers: KeyModifiers::NONE,
                }),
                20,
                6,
                now,
            );
        }
        assert_eq!(editor.tabs[0].selection, Selection::at(expected));
    }

    #[test]
    fn ctrl_x_cuts_selection_and_ctrl_h_replaces_single_and_all() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let mut editor = crate::editor::Editor::new(
            vec![Tab::new(
                "edit.md".into(),
                Document::new("alpha beta alpha gamma alpha".into()),
            )],
            false,
        );
        let now = Instant::now();

        // Select "alpha" and cut with Ctrl-X, then paste at the end.
        editor.tabs[0].selection = Selection {
            anchor: 0,
            cursor: 5,
            drag_reveal: None,
        };
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL)),
            60,
            10,
            now,
        );
        assert_eq!(editor.tabs[0].document.source(), " beta alpha gamma alpha");
        assert_eq!(editor.status(), " Cut");

        editor.tabs[0].selection = Selection::at(editor.tabs[0].document.source().len());
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('v'), KeyModifiers::CONTROL)),
            60,
            10,
            now,
        );
        assert_eq!(
            editor.tabs[0].document.source(),
            " beta alpha gamma alphaalpha"
        );

        // Open Find and Replace with Ctrl-H, search "alpha", Tab to Replace,
        // enter "aa".
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('h'), KeyModifiers::CONTROL)),
            60,
            10,
            now,
        );
        assert!(editor.find.is_replace());
        for c in "alpha".chars() {
            editor.send(
                Event::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)),
                60,
                10,
                now,
            );
        }
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)),
            60,
            10,
            now,
        );
        for c in "ALPHA!".chars() {
            editor.send(
                Event::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)),
                60,
                10,
                now,
            );
        }

        // Enter replaces the active match and advances past it (no infinite
        // loop even though "ALPHA!" contains "alpha" case-insensitively).
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            60,
            10,
            now,
        );
        assert_eq!(
            editor.tabs[0].document.source(),
            " beta ALPHA! gamma alphaalpha"
        );

        // Replace All with Ctrl-L replaces all remaining matches atomically.
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('l'), KeyModifiers::CONTROL)),
            60,
            10,
            now,
        );
        assert_eq!(
            editor.tabs[0].document.source(),
            " beta ALPHA!! gamma ALPHA!ALPHA!"
        );

        // Close Find bar and verify one Ctrl-Z undoes the entire Replace All.
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            60,
            10,
            now,
        );
        assert!(!editor.find.is_open());
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('z'), KeyModifiers::CONTROL)),
            60,
            10,
            now,
        );
        assert_eq!(
            editor.tabs[0].document.source(),
            " beta ALPHA! gamma alphaalpha"
        );
    }

    #[test]
    fn shift_enter_in_replace_field_navigates_backward() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 1. Shift-Enter in Replace field navigates backward instead of
        //    replacing.
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new(
                "rep.md".into(),
                Document::new("one foo two foo".into()),
            )],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: 4,
            cursor: 7,
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Char('h'), KeyModifiers::CONTROL);
        assert!(editor.find.is_replace());
        press(&mut editor, KeyCode::Enter, KeyModifiers::SHIFT);
        assert_eq!(editor.tabs[0].document.source(), "one foo two foo");
        assert_eq!(editor.tabs[0].selection.range(), 12..15);
    }

    #[test]
    fn single_match_replace_advances_from_exact_replacement_end() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 2. Single-match replace advances from the exact replacement end so
        //    multiple matches inside a single grapheme cluster visit each
        //    match.
        let grapheme = "a\u{0301}\u{0301}";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("gr.md".into(), Document::new(grapheme.into()))],
            false,
        );
        press(&mut editor, KeyCode::Char('h'), KeyModifiers::CONTROL);
        press(&mut editor, KeyCode::Char('\u{0301}'), KeyModifiers::NONE);
        press(&mut editor, KeyCode::Tab, KeyModifiers::NONE);
        press(&mut editor, KeyCode::Char('\u{0301}'), KeyModifiers::NONE);
        assert_eq!(editor.tabs[0].active_match(), Some(&(1..3)));
        press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(editor.tabs[0].active_match(), Some(&(3..5)));
    }

    #[test]
    fn undo_and_redo_replace_all_preserves_details_expansion_state() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 3. Undoing and redoing replace-all preserves expansion state of an
        //    untouched `<details>` block between matches.
        let doc = "foo before\n\n<details>\n<summary>Info</summary>\n\nhidden \
                   body\n</details>\n\nfoo after\n";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("ra_det.md".into(), Document::new(doc.into()))],
            false,
        );
        let open_pos = doc.find("<details>").unwrap();
        editor.tabs[0].details_open.insert(open_pos, true);

        // Replace all `foo` with `foobar` (length delta +3 before `<details>`).
        press(&mut editor, KeyCode::Char('h'), KeyModifiers::CONTROL);
        for ch in "foo".chars() {
            press(&mut editor, KeyCode::Char(ch), KeyModifiers::NONE);
        }
        press(&mut editor, KeyCode::Tab, KeyModifiers::NONE);
        for ch in "foobar".chars() {
            press(&mut editor, KeyCode::Char(ch), KeyModifiers::NONE);
        }
        press(&mut editor, KeyCode::Char('l'), KeyModifiers::CONTROL);
        press(&mut editor, KeyCode::Esc, KeyModifiers::NONE);
        assert_eq!(
            editor.tabs[0].details_open.get(&(open_pos + 3)),
            Some(&true),
            "details should stay expanded after replace-all"
        );

        // Undo restores the original offset and keeps `<details>` expanded.
        press(&mut editor, KeyCode::Char('z'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), doc);
        assert_eq!(
            editor.tabs[0].details_open.get(&open_pos),
            Some(&true),
            "details should stay expanded after undo"
        );

        // Redo shifts the offset back and keeps `<details>` expanded.
        press(&mut editor, KeyCode::Char('y'), KeyModifiers::CONTROL);
        assert_eq!(
            editor.tabs[0].details_open.get(&(open_pos + 3)),
            Some(&true),
            "details should stay expanded after redo"
        );
    }

    #[test]
    fn replace_before_combining_mark_stores_grapheme_snapped_origin() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 2. Replacing a character before a combining mark stores the grapheme-
        //    snapped caret as the Find origin so unmatched search + Esc leaves
        //    a collapsed caret instead of selecting the accented grapheme.
        let accented = "a\u{0301}";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("ro.md".into(), Document::new(accented.into()))],
            false,
        );
        press(&mut editor, KeyCode::Char('h'), KeyModifiers::CONTROL);
        press(&mut editor, KeyCode::Char('a'), KeyModifiers::NONE);
        press(&mut editor, KeyCode::Tab, KeyModifiers::NONE);
        press(&mut editor, KeyCode::Char('b'), KeyModifiers::NONE);
        press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(editor.tabs[0].document.source(), "b\u{0301}");
        assert_eq!(editor.tabs[0].selection, Selection::at(3));

        // Switch back to Find, type unmatched `z`, and close with Esc.
        press(&mut editor, KeyCode::Char('f'), KeyModifiers::CONTROL);
        press(&mut editor, KeyCode::Char('z'), KeyModifiers::NONE);
        press(&mut editor, KeyCode::Esc, KeyModifiers::NONE);
        assert_eq!(editor.tabs[0].selection, Selection::at(3));
    }
}
