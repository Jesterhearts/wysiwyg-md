use std::time::Duration;
use std::time::Instant;

use crossterm::event::KeyCode;
use crossterm::event::KeyModifiers;
use ratatui::style::Modifier;

use crate::Action;
use crate::Document;
use crate::History;
use crate::SaveOutcome;
use crate::Selection;
use crate::key_action;
use crate::markdown::Target;
use crate::render::scaled;
use crate::selection::Clicks;
use crate::tabs::Tab;
use crate::tabs::follow;

#[test]
fn typing_and_backspacing_in_the_middle_use_only_local_text() {
    let side = "A **paragraph** with some text.\r\n\r\n".repeat(5000);
    let original = format!("{side}abc\r\n\r\n{side}");
    let mut document = Document::new(original.clone());
    let mut syntax = Default::default();
    let view = crate::layout::View {
        width: 72,
        height: 12,
        kitty: false,
    };
    let mut selection = Selection::at(side.len() + 1);
    for code in [
        KeyCode::Char('x'),
        KeyCode::Char('界'),
        KeyCode::Backspace,
        KeyCode::Backspace,
    ] {
        let index = document.preview(&mut syntax);
        let window = view.window(&document.text, index, selection.cursor);
        let page = view.page(&window, index, selection, Default::default());
        assert_eq!(page.rows[page.caret.0].hit(page.caret.1), selection.cursor);
        let Action::Replace(range, value) = key_action(
            code,
            &page,
            || document.source(),
            selection,
            "\r\n",
            KeyModifiers::NONE,
        ) else {
            panic!("expected an edit");
        };
        selection = Selection::at(document.replace(selection, range, &value, None));
        document.preview(&mut syntax);
        assert!(document.source.get().is_none(), "rebuilt the whole note");
    }
    assert_eq!(document.text, original.as_str());
    assert!(!document.dirty());
}

#[test]
fn large_note_jumps_keep_global_offsets_and_markdown_context() {
    let text = format!(
        "{}[jump][id]\r\n\r\n[id]: target.md\r\n",
        "1. item\r\n".repeat(10000)
    );
    let index = crate::markdown::Preview::new(&text, &mut Default::default());
    let view = crate::layout::View {
        width: 30,
        height: 8,
        kitty: true,
    };
    let cursor = text.find("[jump]").unwrap();
    let selection = Selection {
        cursor,
        ..Selection::default()
    };
    let rope = crop::Rope::from(text.as_str());
    let window = view.window(&rope, &index, cursor);
    let page = view.page(&window, &index, selection, Default::default());
    assert!(page.rows.len() < 30);
    let (row, x) = page.caret;
    assert_eq!(page.rows[row].hit(x), cursor + 1);
    let last = &page.rows[row - 1];
    assert!(last.glyphs.iter().all(|g| g.selected));
    assert_eq!(
        last.glyphs.iter().map(|g| g.text).collect::<String>(),
        "10000. item"
    );
    assert_eq!(
        page.link(0, (row, cursor + 1)),
        Some(&Target::Url("target.md".into()))
    );
    let window = view.window(&rope, &index, 0);
    let scrolled = view.page(&window, &index, selection, Default::default());
    assert!(!scrolled.contains_cursor);
    assert_eq!(scrolled.hit(0, 2, 0, 8), Some((2, 18)));
    let window = view.window(&rope, &index, text.len());
    let end = view.page(
        &window,
        &index,
        Selection::at(text.len()),
        Default::default(),
    );
    assert_eq!(end.rows[end.caret.0].hit(0), text.len());
}

#[test]
fn scrolling_windows_match_full_layout_in_both_directions() {
    let text = format!(
        "{}{}{}{}{}",
        "# Title\r\n\r\n**start\r\n",
        "some *words* here\r\n".repeat(35),
        "end**\r\n\r\n|a|b|\r\n|-|-|\r\n",
        "|abcdefghijk|two|\r\n".repeat(30),
        "\r\n```rust\r\nfn main() {}\r\n```\r\n".repeat(10)
    );
    let view = crate::layout::View {
        width: 11,
        height: 5,
        kitty: true,
    };
    let index = crate::markdown::Preview::new(&text, &mut Default::default());
    let full = layout(&text, 0, view.width, view.height, true);
    let rope = crop::Rope::from(text.as_str());
    for i in (0..full.rows.len()).step_by(3) {
        let anchor = full.anchor(i);
        let window = view.window(&rope, &index, anchor.offset);
        let page = view.page(&window, &index, Selection::default(), Default::default());
        let top = page.resolve(anchor);
        assert_eq!(page.anchor(top), anchor);
        assert_eq!(
            page.anchor(top.saturating_sub(3)),
            full.anchor(i.saturating_sub(3))
        );
        let visible = |p: &crate::layout::Page, start| {
            p.visible(start, view.height)
                .map(|(_, y, row)| {
                    (
                        y,
                        row.scale,
                        row.hit(0),
                        row.hit(u16::MAX),
                        row.glyphs
                            .iter()
                            .map(|g| (g.offset, g.x, g.text.to_owned(), g.modifiers, g.foreground))
                            .collect::<Vec<_>>(),
                    )
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(visible(&page, top), visible(&full, i), "row {i}");
    }
}

#[test]
fn page_jumps_account_for_scaled_headings_and_tiny_windows() {
    let page = layout("a\n# title\nb\nc", 0, 40, 5, true);
    assert_eq!(page.page_jump(true, 5), (2, 0));
    assert_eq!(page.page_jump(true, 1), (1, 0));
    let page = layout("a\n# title\nb\nc", 12, 40, 5, true);
    assert_eq!(page.page_jump(false, 5), (1, 0));
    assert_eq!(page.page_jump(true, 5), (3, 0));
}

#[test]
fn editing_a_distant_fence_and_restoring_history_updates_the_preview() {
    let mut document = Document::new(format!("```\n{}**word**", "text\n".repeat(200)));
    let mut syntax = Default::default();
    let mut preview = |doc: &mut Document| {
        let index = doc.preview(&mut syntax);
        let view = crate::layout::View {
            width: 30,
            height: 8,
            kitty: false,
        };
        let window = view.window(&doc.text, index, doc.text.byte_len());
        let page = view.page(&window, index, Selection::default(), Default::default());
        page.rows
            .last()
            .unwrap()
            .glyphs
            .iter()
            .map(|g| g.text)
            .collect::<String>()
    };
    assert_eq!(preview(&mut document), "**word**");
    document.replace(Selection::default(), 0..3, "abc", None);
    assert_eq!(preview(&mut document), "word");
    document.restore(History::Undo).unwrap();
    assert_eq!(preview(&mut document), "**word**");
    document.restore(History::Redo).unwrap();
    assert_eq!(preview(&mut document), "word");
}

#[test]
fn repeated_click_after_navigation_ignores_the_new_document() {
    use crossterm::event::MouseButton::Left;
    use crossterm::event::MouseEvent;
    use crossterm::event::MouseEventKind::*;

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
fn scaled_link_jumps_to_a_heading_in_the_same_tab() {
    let text = "# [go](#next)\n\n## Next";
    let page = layout(text, text.len(), 40, 12, true);
    let target = page.link(5, page.hit(5, 2, 0, 12).unwrap()).unwrap();
    let mut tabs = vec![Tab::new("notes.md".into(), Document::new(text.into()))];
    let mut active = 0;
    follow(&mut tabs, &mut active, target.clone(), false).unwrap();
    assert_eq!(tabs.len(), 1);
    assert_eq!(tabs[0].selection.cursor, text.find("##").unwrap());
}

#[test]
fn ctrl_click_keeps_press_modifiers_and_drag_cancels_navigation() {
    use crossterm::event::MouseButton::Left;
    use crossterm::event::MouseEvent;
    use crossterm::event::MouseEventKind::*;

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
fn links_use_markdown_ranges_and_visible_cells() {
    let text = "a [**go**][ref] `[x](bad)`\n\n[ref]: next.md\n\n<https://example.org>";
    let page = layout(text, text.len(), 12, 10, false);
    assert_eq!(
        page.link(3, page.hit(3, 0, 0, 10).unwrap()),
        Some(&Target::Url("next.md".into()))
    );
    assert_eq!(page.link(11, page.hit(11, 0, 0, 10).unwrap()), None);
    for (index, row) in page.rows.iter().enumerate() {
        for glyph in &row.glyphs {
            let target = page.link(glyph.x, (index, glyph.offset));
            let expected = match glyph.offset {
                2..=14 => Some(Target::Url("next.md".into())),
                i if i >= text.find('<').unwrap() => {
                    Some(Target::Url("https://example.org".into()))
                }
                _ => None,
            };
            assert_eq!(target, expected.as_ref());
            assert_eq!(
                glyph.modifiers.contains(Modifier::UNDERLINED),
                expected.is_some()
            );
        }
    }
}

#[test]
fn footnotes_jump_both_ways_and_leave_body_editable() {
    let text = "see [^note]\n\n[^note]: body";
    let page = layout(text, 0, 40, 10, false);
    let mut tabs = vec![Tab::new("notes.md".into(), Document::new(text.into()))];
    let mut active = 0;
    for (row, column, expected) in [(0, 5, 13), (2, 2, 4)] {
        let target = page
            .link(column, page.hit(column, row, 0, 10).unwrap())
            .unwrap();
        follow(&mut tabs, &mut active, target.clone(), false).unwrap();
        assert_eq!(tabs[0].selection.cursor, expected);
    }
    assert_eq!(page.link(9, page.hit(9, 2, 0, 10).unwrap()), None);
}

#[test]
fn startup_opens_distinct_files_in_order_and_defers_creation() {
    let dir = tempfile::tempdir().unwrap();
    let first = dir.path().join("notes.md");
    let new = dir.path().join("new file.md");
    let last = dir.path().join("last.md");
    std::fs::write(&first, "first\r\n").unwrap();
    std::fs::write(&last, "last").unwrap();
    std::fs::create_dir(dir.path().join("sub")).unwrap();
    let tabs = crate::initial_tabs(
        vec![
            crate::Input::File(first.clone()),
            crate::Input::File(new.clone()),
            crate::Input::File(first.clone()),
            crate::Input::File(last.clone()),
            crate::Input::File(dir.path().join("sub/../new file.md")),
        ],
        true,
        || panic!("stdin should not be read when files are given"),
    )
    .unwrap();
    assert_eq!(tabs.len(), 3);
    assert_eq!(tabs[0].path.as_deref(), Some(first.as_path()));
    assert_eq!(tabs[0].document.source(), "first\r\n");
    assert_eq!(tabs[0].newline, "\r\n");
    assert_eq!(tabs[1].path.as_deref(), Some(new.as_path()));
    assert!(tabs[1].document.saved.is_none());
    assert!(!new.exists());
    assert_eq!(tabs[2].path.as_deref(), Some(last.as_path()));
    assert_eq!(tabs[2].document.source(), "last");
}

#[test]
fn startup_identifies_the_unreadable_file() {
    let dir = tempfile::tempdir().unwrap();
    let invalid = dir.path().join("invalid.md");
    std::fs::write(&invalid, [0xff]).unwrap();
    let result = crate::initial_tabs(
        vec![
            crate::Input::File(dir.path().join("new.md")),
            crate::Input::File(invalid),
        ],
        true,
        || panic!("stdin should not be read"),
    );
    let error = result.err().expect("invalid UTF-8 should stop startup");
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    assert!(error.to_string().contains("invalid.md"));
}

#[test]
fn file_links_replace_or_add_tabs_and_preserve_unsaved_history() {
    let dir = tempfile::tempdir().unwrap();
    let first = dir.path().join("first.md");
    let second = dir.path().join("second file.md");
    std::fs::write(&first, "first").unwrap();
    std::fs::write(&second, "intro\r\n# Next *step*\r\n").unwrap();
    let mut tabs = vec![Tab::new(first.clone(), Document::new("first".into()))];
    let mut active = 0;
    let link = Target::Url("second%20file.md#next-step".into());
    follow(&mut tabs, &mut active, link.clone(), false).unwrap();
    assert_eq!(tabs.len(), 1);
    assert_eq!(tabs[active].path.as_deref(), Some(second.as_path()));
    assert_eq!(tabs[active].newline, "\r\n");
    assert_eq!(tabs[active].selection.cursor, 7);
    follow(
        &mut tabs,
        &mut active,
        Target::Url(format!("file://{}", first.display()).into()),
        true,
    )
    .unwrap();
    assert_eq!(active, 1);
    assert_eq!(tabs[active].path.as_deref(), Some(first.as_path()));
    tabs[active]
        .document
        .replace(Selection::at(0), 0..0, "edit ", None);
    follow(&mut tabs, &mut active, link, true).unwrap();
    assert_eq!(active, 0);
    assert_eq!(tabs.len(), 2);
    follow(
        &mut tabs,
        &mut active,
        Target::Url("first.md".into()),
        false,
    )
    .unwrap();
    assert_eq!(tabs[active].document.source(), "edit first");
    std::fs::write(dir.path().join("third.md"), "third").unwrap();
    follow(
        &mut tabs,
        &mut active,
        Target::Url("third.md".into()),
        false,
    )
    .unwrap();
    assert_eq!(active, 2);
    tabs[1].document.restore(History::Undo).unwrap();
    assert_eq!(tabs[1].document.source(), "first");
}

#[test]
fn failed_navigation_keeps_the_original_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("first.md");
    std::fs::write(dir.path().join("binary"), [255]).unwrap();
    let mut tabs = vec![Tab::new(path.clone(), Document::new("# Title".into()))];
    let mut active = 0;
    for url in [
        "missing.md",
        "binary",
        ".",
        "file://remote/path",
        "javascript:test",
        "#missing",
    ] {
        assert!(follow(&mut tabs, &mut active, Target::Url(url.into()), false).is_err());
        assert_eq!(tabs.len(), 1);
        assert_eq!(tabs[active].path.as_deref(), Some(path.as_path()));
        assert_eq!(tabs[active].document.source(), "# Title");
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
    use crossterm::event::MouseButton::Left;
    use crossterm::event::MouseEvent;
    use crossterm::event::MouseEventKind::*;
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
fn rope_edit_across_chunks_snaps_to_the_joined_grapheme() {
    let mut document = Document::new(format!("a{}\n\u{301}b", "界".repeat(5000)));
    assert!(document.text.chunks().count() > 1);
    let cursor = document.replace(Selection::at(15002), 1..15002, "", None);
    assert_eq!(document.source(), "a\u{301}b");
    assert_eq!(document.text, document.source());
    assert_eq!(cursor, "a\u{301}".len());
    assert_eq!(document.restore(History::Undo).unwrap().cursor, 15002);
    assert!(!document.dirty());
    assert_eq!(document.restore(History::Redo).unwrap().cursor, cursor);
    assert_eq!(document.source(), "a\u{301}b");
}

#[test]
fn typing_pause_is_measured_from_the_last_character() {
    let mut doc = Document::new("old".into());
    let start = Instant::now();
    let mut selection = Selection {
        anchor: 3,
        cursor: 0,
        drag_reveal: None,
    };
    for (ms, value) in [(0, "a"), (500, " "), (1000, "界"), (1750, "!")] {
        let now = start + Duration::from_millis(ms);
        let cursor = doc.replace(selection, selection.range(), value, Some(now));
        selection = Selection::at(cursor);
    }
    assert_eq!(doc.source(), "a 界!");
    assert_eq!(doc.restore(History::Undo).unwrap().cursor, "a 界".len());
    assert_eq!(doc.source(), "a 界");
    let restored = doc.restore(History::Undo).unwrap();
    assert_eq!((restored.anchor, restored.cursor), (3, 0));
    assert_eq!(doc.source(), "old");
    assert_eq!(doc.restore(History::Redo).unwrap().cursor, "a 界".len());
    assert_eq!(doc.source(), "a 界");
    assert_eq!(doc.restore(History::Redo).unwrap().cursor, "a 界!".len());
    assert_eq!(doc.source(), "a 界!");
}

#[test]
fn saving_pasting_and_restoring_end_typing_groups() {
    let dir = tempfile::tempdir().unwrap();
    let mut doc = Document::new(String::new());
    let now = Some(Instant::now());
    doc.replace(Selection::at(0), 0..0, "a", now);
    doc.save(&dir.path().join("notes.md"), None).unwrap();
    doc.replace(Selection::at(1), 1..1, "b", now);
    doc.replace(Selection::at(2), 2..2, "paste", None);
    doc.replace(Selection::at(7), 7..7, "c", now);
    assert!(doc.restore(History::Undo).is_some());
    assert_eq!(doc.source(), "abpaste");
    assert!(doc.restore(History::Undo).is_some());
    assert_eq!(doc.source(), "ab");
    assert!(doc.restore(History::Undo).is_some());
    assert!(!doc.dirty());
    assert!(doc.restore(History::Redo).is_some());
    doc.replace(Selection::at(2), 2..2, "d", now);
    assert!(doc.restore(History::Undo).is_some());
    assert_eq!(doc.source(), "ab");
}

#[test]
fn history_tracks_saved_text_across_undo_redo_and_new_edits() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("notes.md");
    let mut doc = Document::new(String::new());
    assert!(doc.restore(History::Undo).is_none());
    doc.replace(Selection::at(0), 0..0, "a", Some(Instant::now()));
    doc.save(&path, None).unwrap();
    doc.replace(Selection::at(1), 1..1, "\r\n**paste**", None);
    assert!(doc.save(&dir.path().join("missing/file"), None).is_err());
    assert!(doc.dirty());
    assert_eq!(doc.restore(History::Undo).unwrap().cursor, 1);
    assert_eq!(doc.source(), "a");
    assert!(!doc.dirty());
    assert_eq!(doc.restore(History::Undo).unwrap().cursor, 0);
    assert!(doc.dirty());
    doc.replace(Selection::at(0), 0..0, "", None);
    assert_eq!(doc.restore(History::Redo).unwrap().cursor, 1);
    assert!(!doc.dirty());
    assert!(doc.restore(History::Redo).is_some());
    assert_eq!(doc.source(), "a\r\n**paste**");
    assert!(doc.restore(History::Undo).is_some());
    assert!(doc.restore(History::Undo).is_some());
    doc.replace(Selection::at(0), 0..0, "b", None);
    assert!(doc.dirty());
    assert!(doc.restore(History::Redo).is_none());
    assert_eq!(doc.source(), "b");
    assert_eq!(std::fs::read_to_string(path).unwrap(), "a");
}

#[test]
fn history_discards_the_oldest_edit_at_capacity() {
    let mut doc = Document::new(String::new());
    for i in 0..=crate::HISTORY_LIMIT {
        doc.replace(Selection::at(i), i..i, "x", None);
    }
    while doc.restore(History::Undo).is_some() {}
    assert_eq!(doc.source(), "x");
    assert!(doc.dirty());
}

#[test]
fn mouse_targets_scrolled_text_and_stops_before_the_status_line() {
    let page = layout("one\ntwo\nthree", 0, 30, 5, false);
    assert_eq!(page.hit(1, 0, 1, 5), Some((1, 5)));
    assert_eq!(page.hit(0, 4, 1, 5), Some((2, 13)));
    assert_eq!(page.hit(0, 5, 1, 5), None);
}

#[test]
fn backward_drag_across_scaled_rows_replaces_the_source_range() {
    use crossterm::event::MouseButton::Left;
    use crossterm::event::MouseEvent;
    use crossterm::event::MouseEventKind::*;

    let mut document = Document::new("# abcdef\r\n界z".into());
    let mut selection = Selection::at(document.source().len());
    let mut clicks = Clicks::default();
    for (kind, column, row) in [(Down(Left), 2, 6), (Drag(Left), 3, 1), (Up(Left), 3, 1)] {
        let page = selected_layout(document.source(), selection, 10, 8, true);
        let event = MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        };
        assert!(
            selection
                .mouse(
                    event,
                    page.hit(column, row, 0, 8),
                    document.source(),
                    &mut clicks,
                    Instant::now()
                )
                .is_some()
        );
    }
    assert_eq!(&document.source()[selection.range()], "bcdef\r\n界");
    let page = selected_layout(document.source(), selection, 10, 8, true);
    for key in [KeyCode::Backspace, KeyCode::Delete, KeyCode::Char('x')] {
        let Action::Replace(range, value) = key_action(
            key,
            &page,
            || document.source(),
            selection,
            "\r\n",
            KeyModifiers::NONE,
        ) else {
            panic!("expected a replacement")
        };
        assert_eq!(range, selection.range());
        if key == KeyCode::Char('x') {
            assert_eq!(document.replace(selection, range, &value, None), 4);
            assert_eq!(document.text, "# axz");
            let restored = document.restore(History::Undo).unwrap();
            assert_eq!(restored.anchor, selection.anchor);
            assert_eq!(restored.cursor, selection.cursor);
            assert_eq!(document.source(), "# abcdef\r\n界z");
            assert_eq!(document.restore(History::Redo).unwrap().cursor, 4);
            assert_eq!(document.source(), "# axz");
            break;
        }
        assert!(value.is_empty());
    }
}

#[test]
fn tab_bar_shows_active_and_unsaved_files_above_the_document() {
    use crate::render::TabBar;
    let mut tabs = vec![
        Tab::new("notes/a.md".into(), Document::untitled()),
        Tab::new("界.md".into(), Document::new("body".into())),
    ];
    tabs[0]
        .document
        .replace(Selection::at(0), 0..0, "edit", None);
    let bar = TabBar::new(&tabs, 1, None, 24, 5);
    let page = selected_layout("body", Selection::default(), 24, 3, false);
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(24, 5)).unwrap();
    terminal
        .draw(|frame| {
            crate::render::body(
                frame,
                &page,
                0,
                3,
                &crate::render::Footer::Status("status"),
                &bar,
            )
        })
        .unwrap();
    let buffer = terminal.backend().buffer();
    assert_eq!(buffer[(0, 0)].symbol(), "*");
    assert_eq!(buffer[(1, 0)].symbol(), "a");
    assert_eq!(buffer[(7, 0)].symbol(), "界");
    assert!(buffer[(7, 0)].modifier.contains(Modifier::REVERSED));
    assert!(!buffer[(1, 0)].modifier.contains(Modifier::REVERSED));
    assert_eq!(buffer[(0, 1)].symbol(), "b");
    assert_eq!(buffer[(0, 4)].symbol(), "s");
    assert_eq!(bar.hit(5), Some(0));
    assert_eq!(bar.hit(6), Some(1));
    assert_eq!(bar.hit(12), Some(1));
    assert_eq!(bar.hit(13), None);
    assert_eq!(TabBar::new(&tabs[..1], 0, None, 24, 5).height(), 0);
    assert_eq!(TabBar::new(&tabs, 0, None, 24, 2).height(), 0);
}

#[test]
fn tab_arrows_scroll_one_label_without_selecting_a_file() {
    use crate::render::TabBar;
    let tabs: Vec<_> = ["a.md", "b.md", "c.md", "d.md"]
        .into_iter()
        .map(|name| Tab::new(name.into(), Document::untitled()))
        .collect();
    let page = selected_layout("body", Selection::default(), 15, 3, false);
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(15, 5)).unwrap();
    for (first, left, right) in [
        (0, None, Some(1)),
        (1, Some(0), Some(2)),
        (2, Some(1), None),
    ] {
        let bar = TabBar::new(&tabs, 0, Some(first), 15, 5);
        terminal
            .draw(|frame| {
                crate::render::body(frame, &page, 0, 3, &crate::render::Footer::Status(""), &bar)
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        assert_eq!(buffer[(0, 0)].symbol() == "<", left.is_some());
        assert_eq!(buffer[(14, 0)].symbol() == ">", right.is_some());
        assert_eq!(bar.scroll_target(0), left);
        assert_eq!(bar.scroll_target(14), right);
        assert_eq!(bar.hit(0), (first == 0).then_some(0));
        assert_eq!(bar.hit(14), None);
        assert_eq!(bar.hit(13), None);
        assert_eq!(bar.hit(1), Some(first));
        assert_eq!(bar.hit(8), Some(first + 1));
        assert_eq!(
            buffer[(2, 0)].modifier.contains(Modifier::REVERSED),
            first == 0
        );
    }
    let exact = TabBar::new(&tabs, 2, None, 24, 5);
    assert_eq!(exact.hit(0), Some(0));
    assert_eq!(exact.hit(23), Some(3));
}

#[test]
fn narrow_tab_bar_keeps_the_active_tab_clickable() {
    let tabs: Vec<_> = (0..8)
        .map(|i| Tab::new(format!("long filename {i}.md").into(), Document::untitled()))
        .collect();
    for width in 1..50 {
        let bar = crate::render::TabBar::new(&tabs, 5, None, width, 6);
        assert!((0..width).any(|x| bar.hit(x) == Some(5)));
        assert_eq!(bar.hit(width), None);
    }
}

#[test]
fn fenced_code_uses_terminal_colors_and_selection_takes_priority() {
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::style::Color;

    let text = "```Rust example\nlet x = \"hi\"; // note\n```\nlet";
    let selection = Selection {
        anchor: text.find("hi").unwrap(),
        cursor: text.find("hi").unwrap() + 1,
        ..Selection::default()
    };
    let page = selected_layout(text, selection, 32, 5, true);
    let mut terminal = Terminal::new(TestBackend::new(32, 6)).unwrap();
    terminal
        .draw(|frame| {
            crate::render::body(
                frame,
                &page,
                0,
                5,
                &crate::render::Footer::Status(""),
                &Default::default(),
            )
        })
        .unwrap();
    let buffer = terminal.backend().buffer();
    assert_eq!(buffer[(3, 0)].fg, Color::Reset);
    assert_eq!(buffer[(0, 1)].fg, Color::Magenta);
    assert_eq!(buffer[(9, 1)].fg, Color::White);
    assert_eq!(buffer[(9, 1)].bg, Color::Blue);
    assert_eq!(buffer[(10, 1)].fg, Color::Green);
    assert_eq!(buffer[(17, 1)].fg, Color::DarkGray);
    assert_eq!(buffer[(0, 2)].fg, Color::Reset);
    assert_eq!(buffer[(0, 3)].fg, Color::Reset);
}

#[test]
fn syntax_colors_follow_edits_to_prefixes_language_and_code() {
    use ratatui::style::Color;

    let mut cache = crate::markdown::SyntaxCache::default();
    for (text, expected) in [
        ("```rs\n// 42\n```", Color::DarkGray),
        ("- ```rs\r\n\t// 42\r\n  ```", Color::DarkGray),
        ("```rs\r\n// 42\r\n```", Color::DarkGray),
        ("> ```rs\n> // 42\n> ```", Color::DarkGray),
        ("```py\n// 42\n```", Color::Yellow),
        ("```py\n#  42\n```", Color::DarkGray),
        ("```xx\n#  42\n```", Color::Reset),
    ] {
        let markdown =
            crate::markdown::parse(text, &mut cache).formats(text, 0..text.len(), 0, None);
        let start = text.find("42").unwrap();
        assert_eq!(markdown.formats[start].foreground, expected, "{text}");
        for (i, _) in text.match_indices('\t') {
            assert_eq!(markdown.formats[i].foreground, Color::Reset);
        }
        for (i, _) in text.match_indices('>') {
            let expected_bar = if i == 0 {
                Color::Reset
            } else {
                Color::DarkGray
            };
            assert_eq!(markdown.formats[i].foreground, expected_bar);
        }
    }
}

#[test]
fn quoted_code_preserves_source_offsets_and_multiline_state() {
    use ratatui::style::Color;

    let text = "> ~~~rs\r\n> /*\r\n> 界 */ let x = 1;\r\n> ~~~";
    let cursor = text.find("let").unwrap();
    let page = layout(text, cursor, 9, 12, false);
    assert_eq!(page.rows[2].glyphs[0].text, "\u{2502}");
    assert_eq!(page.rows[2].glyphs[0].foreground, Color::DarkGray);
    assert_eq!(page.rows[2].glyphs[2].foreground, Color::DarkGray);
    let (row, x) = page.caret;
    assert_eq!((row, x), (3, 0));
    assert_eq!(page.rows[row].hit(x), cursor);
    assert_eq!(page.rows[row].glyphs[0].foreground, Color::Magenta);
}

#[test]
fn only_recognized_fences_get_colors_even_while_typing() {
    use ratatui::style::Color;

    let text = "```\n42\n```\n```unknown-lang\n42\n```\n\n    42\n\n~~~py\n42";
    let page = layout(text, text.len(), 32, 15, false);
    let code = text.rfind("42").unwrap();
    for glyph in page.rows.iter().flat_map(|row| &row.glyphs) {
        assert_eq!(
            glyph.foreground,
            if glyph.offset >= code {
                Color::Yellow
            } else {
                Color::Reset
            }
        );
    }
}

#[test]
fn selection_highlights_inline_code_line_breaks_and_scaled_headings() {
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::style::Color;
    let source = "# Hi\n`x`\nend";
    let selection = Selection {
        cursor: 9,
        ..Selection::default()
    };
    let page = selected_layout(source, selection, 20, 5, true);
    let mut terminal = Terminal::new(TestBackend::new(20, 6)).unwrap();
    terminal
        .draw(|frame| {
            crate::render::body(
                frame,
                &page,
                0,
                5,
                &crate::render::Footer::Status(""),
                &Default::default(),
            )
        })
        .unwrap();
    let buffer = terminal.backend().buffer();
    assert_eq!(buffer[(0, 3)].bg, Color::Blue);
    assert!(!buffer[(0, 3)].modifier.contains(Modifier::REVERSED));
    assert_eq!(buffer[(1, 3)].bg, Color::Blue);
    assert_eq!(buffer[(0, 4)].bg, Color::Reset);
    let mut out = Vec::new();
    scaled(&mut out, &page.rows[0], 0).unwrap();
    assert!(String::from_utf8(out).unwrap().contains("\x1b[97;44m"));
}

fn layout(
    text: &str,
    cursor: usize,
    width: u16,
    height: u16,
    kitty: bool,
) -> crate::layout::Page<'_> {
    selected_layout(text, Selection::at(cursor), width, height, kitty)
}

fn selected_layout(
    text: &str,
    selection: Selection,
    width: u16,
    height: u16,
    kitty: bool,
) -> crate::layout::Page<'_> {
    crate::layout::layout(
        text,
        selection,
        Default::default(),
        width,
        height,
        kitty,
        &mut Default::default(),
    )
}

#[test]
fn end_and_click_target_the_same_wrap_boundary() {
    use crossterm::event::Event;
    use crossterm::event::KeyEvent;
    use crossterm::event::MouseButton;
    use crossterm::event::MouseEvent;
    use crossterm::event::MouseEventKind;

    let text = "helloworld!";
    let page = layout(text, 0, 10, 20, true);
    assert_eq!(page.rows[0].hit(9), 9);
    let Action::Move(cursor) = key_action(
        KeyCode::End,
        &page,
        || text,
        Selection::default(),
        "\n",
        KeyModifiers::NONE,
    ) else {
        panic!("End should move the cursor");
    };
    assert_eq!(cursor, 9);
    let hint = page.caret_hint(0, u16::MAX, cursor);
    let mut page = layout(text, cursor, 10, 20, true);
    assert_eq!(page.caret, (1, 0));
    page.prefer_hint(Some(hint), cursor);
    assert_eq!(page.caret, (0, 9));

    // Clicking the wrapped end of a previewed scaled heading preserves that
    // side of the wrap even after releasing reveals "# " and shifts rows down.
    let heading = "# abcdef\n";
    let mut editor = crate::Editor::new(
        vec![Tab::new("h.md".into(), Document::new(heading.into()))],
        true,
    );
    editor.tabs[0].selection = Selection::at(heading.len());
    let now = Instant::now();
    for kind in [
        MouseEventKind::Down(MouseButton::Left),
        MouseEventKind::Up(MouseButton::Left),
    ] {
        editor.send(
            Event::Mouse(MouseEvent {
                kind,
                column: 9,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
            10,
            20,
            now,
        );
    }
    assert_eq!(editor.tabs[0].selection, Selection::at(5));
    let tab = &editor.tabs[0];
    let index = tab.document.preview(&mut editor.syntax);
    let view = crate::layout::View {
        width: 10,
        height: 19,
        kitty: true,
    };
    let window = view.window(&tab.document.text, index, tab.selection.cursor);
    let mut page = view.page(&window, index, tab.selection, Default::default());
    page.prefer_hint(tab.preferred_caret, tab.selection.cursor);
    assert_eq!(page.caret, (1, 9));

    // Pressing Home from that preserved wrap end targets the start of "abc",
    // not "def".
    editor.send(
        Event::Key(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE)),
        10,
        20,
        now,
    );
    assert_eq!(editor.tabs[0].selection, Selection::at(2));

    // Clicking the start of the second preview row ("def") instead keeps the
    // caret at the start of "def" after "# " reveals, rather than snapping to
    // the end of "abc".
    let mut editor = crate::Editor::new(
        vec![Tab::new("h.md".into(), Document::new(heading.into()))],
        true,
    );
    editor.tabs[0].selection = Selection::at(heading.len());
    for kind in [
        MouseEventKind::Down(MouseButton::Left),
        MouseEventKind::Up(MouseButton::Left),
    ] {
        editor.send(
            Event::Mouse(MouseEvent {
                kind,
                column: 0,
                row: 3,
                modifiers: KeyModifiers::NONE,
            }),
            10,
            20,
            now,
        );
    }
    assert_eq!(editor.tabs[0].selection, Selection::at(5));
    let tab = &editor.tabs[0];
    let index = tab.document.preview(&mut editor.syntax);
    let view = crate::layout::View {
        width: 10,
        height: 19,
        kitty: true,
    };
    let window = view.window(&tab.document.text, index, tab.selection.cursor);
    let mut page = view.page(&window, index, tab.selection, Default::default());
    page.prefer_hint(tab.preferred_caret, tab.selection.cursor);
    assert_eq!(page.caret, (2, 0));
    editor.send(
        Event::Key(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE)),
        10,
        20,
        now,
    );
    assert_eq!(editor.tabs[0].selection, Selection::at(5));

    // Double-clicking a word that ends at a hard-wrap boundary preserves
    // wrap-end affinity so the caret stays on the selected word's row.
    let mut dbl = crate::Editor::new(
        vec![Tab::new("d.md".into(), Document::new("hello!".into()))],
        false,
    );
    for (step, kind) in [
        (0, MouseEventKind::Down(MouseButton::Left)),
        (1, MouseEventKind::Up(MouseButton::Left)),
        (2, MouseEventKind::Down(MouseButton::Left)),
        (3, MouseEventKind::Up(MouseButton::Left)),
    ] {
        dbl.send(
            Event::Mouse(MouseEvent {
                kind,
                column: 1,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
            6,
            2,
            now + Duration::from_millis(step * 50),
        );
    }
    assert_eq!(dbl.tabs[0].selection.range(), 0..5);
    let tab = &dbl.tabs[0];
    let index = tab.document.preview(&mut dbl.syntax);
    let view = crate::layout::View {
        width: 6,
        height: 1,
        kitty: false,
    };
    let window = view.window(&tab.document.text, index, tab.selection.cursor);
    let mut page = view.page(&window, index, tab.selection, Default::default());
    page.prefer_hint(tab.preferred_caret, tab.selection.cursor);
    assert_eq!(page.caret, (0, 5));
}

#[test]
fn extra_heading_whitespace_and_inline_markers() {
    assert_eq!(preview("#  Title\n##\tTitle\n", 18), "Title\nTitle\n");
    let source = "~~old~~ `code`";
    assert_eq!(preview(source, 0), "old code");
    assert_eq!(preview(source, 3), "~~old~~ code");
    assert_eq!(preview(source, 10), "old `code`");
}

#[test]
fn editing_a_heading_updates_source_and_scale() {
    let mut document = Document::new(String::new());
    let mut cursor = 0;
    for (key, expected, scale) in [
        (KeyCode::Char('#'), "#", 1),
        (KeyCode::Char(' '), "# ", 3),
        (KeyCode::Char('a'), "# a", 3),
        (KeyCode::Char('\u{301}'), "# a\u{301}", 3),
        (KeyCode::Backspace, "# ", 3),
        (KeyCode::Char('x'), "# x", 3),
        (KeyCode::Left, "# x", 3),
        (KeyCode::Backspace, "#x", 1),
        (KeyCode::Char('#'), "##x", 1),
        (KeyCode::Char(' '), "## x", 2),
        (KeyCode::Delete, "## ", 2),
    ] {
        let page = layout(document.source(), cursor, 80, 24, true);
        cursor = match key_action(
            key,
            &page,
            || document.source(),
            Selection::at(cursor),
            "\n",
            KeyModifiers::NONE,
        ) {
            Action::Ignore => panic!("unexpected ignored key"),
            Action::Move(i) => i,
            Action::Replace(range, value) => {
                document.replace(Selection::at(cursor), range, &value, None)
            }
        };
        assert_eq!(document.text, expected);
        assert_eq!(
            layout(document.source(), cursor, 80, 24, true).rows[0].scale,
            scale
        );
    }
}

#[test]
fn saving_keeps_source_markers_and_line_endings() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.md");
    let mut doc = Document::new("before".into());
    assert_eq!(doc.save(&path, None).unwrap(), SaveOutcome::Saved);
    let source = "# Hello\r\n_**world**_\r\n";
    doc.replace(Selection::at(0), 0..6, source, None);
    assert_eq!(doc.save(&path, None).unwrap(), SaveOutcome::Saved);
    assert_eq!(std::fs::read_to_string(path).unwrap(), source);
}

#[test]
fn overwrite_confirmation_only_applies_to_the_version_seen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("notes.md");
    let mut doc = Document::new("old".into());
    doc.replace(Selection::at(0), 0..3, "local", None);
    std::fs::write(&path, "one").unwrap();
    assert_eq!(
        doc.save(&path, None).unwrap(),
        SaveOutcome::Conflict("one".into())
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "one");
    assert!(doc.dirty());
    std::fs::write(&path, "two").unwrap();
    assert_eq!(
        doc.save(&path, Some("one")).unwrap(),
        SaveOutcome::Conflict("two".into())
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "two");
    assert_eq!(doc.save(&path, Some("two")).unwrap(), SaveOutcome::Saved);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "local");
    assert!(!doc.dirty());
    doc.restore(History::Undo).unwrap();
    assert!(doc.dirty());
    assert_eq!(doc.save(&path, None).unwrap(), SaveOutcome::Saved);
}

#[test]
fn save_preserves_unreadable_text_and_accepts_matching_edits() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("notes.md");
    let mut doc = Document::new("old".into());
    doc.replace(Selection::at(0), 0..3, "local", None);
    std::fs::write(&path, [0xff]).unwrap();
    let error = doc.save(&path, None).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    assert_eq!(std::fs::read(&path).unwrap(), [0xff]);
    assert!(doc.dirty());

    std::fs::write(&path, "local").unwrap();
    assert_eq!(doc.save(&path, None).unwrap(), SaveOutcome::Saved);
    assert!(!doc.dirty());
}

#[test]
fn first_save_protects_even_an_empty_file_created_elsewhere() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("notes.md");
    let mut doc = Document::untitled();
    assert!(!doc.dirty());
    doc.replace(Selection::at(0), 0..0, "local", None);
    std::fs::write(&path, "").unwrap();
    assert_eq!(
        doc.save(&path, None).unwrap(),
        SaveOutcome::Conflict(String::new())
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "");
    assert!(doc.dirty());
}

fn preview(
    text: &str,
    cursor: usize,
) -> String {
    layout(text, cursor, 80, 24, true)
        .rows
        .iter()
        .map(|row| row.glyphs.iter().map(|g| g.text).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn table_alignment_positions_headers_and_body_by_display_width() {
    let text = "|L|C|R|\n| :--- | :---: | ---: |\n|a|b|界|";
    let wide = text.find('界').unwrap();
    let page = layout(text, wide, 80, 24, false);
    for (y, expected) in [
        (0, [("L", 1), ("C", 8), ("R", 15)]),
        (2, [("a", 1), ("b", 8), ("界", 14)]),
    ] {
        for (letter, x) in expected {
            assert!(
                page.rows[y]
                    .glyphs
                    .iter()
                    .any(|g| g.text == letter && g.x == x)
            );
        }
    }
    assert_eq!(page.caret, (2, 14));
    assert_eq!(page.rows[2].hit(12), wide);
    assert_eq!(page.rows[2].hit(15), wide);
    assert_eq!(page.rows[2].hit(6), text.find('b').unwrap());
    assert_eq!(page.rows[2].hit(10), text.find('b').unwrap() + 1);
}

#[test]
fn table_alignment_applies_to_each_wrapped_line() {
    let text = "|a|b|\n|:---:|---:|\n|alpha x|bravo yz|";
    let yz = text.find("yz").unwrap();
    let page = layout(text, yz, 14, 24, false);
    assert_eq!(page.caret, (3, 10));
    assert_eq!(page.rows[3].hit(7), yz);
    assert!(
        page.rows[3]
            .glyphs
            .iter()
            .any(|g| g.text == "x" && g.x == 3)
    );
}

#[test]
fn wide_tables_wrap_cells_and_keep_shared_columns() {
    let text = "| ID | Notes |\n| --- | --- |\n| 1 | alpha beta gamma |\n| 2 | end |\n\nafter";
    let beta = text.find("beta").unwrap();
    let page = layout(text, beta, 16, 24, false);
    let lines: Vec<_> = page
        .rows
        .iter()
        .map(|row| {
            let mut line = String::new();
            for g in &row.glyphs {
                while line.chars().count() < g.x as usize {
                    line.push(' ');
                }
                line.push_str(g.text);
            }
            line
        })
        .collect();
    assert_eq!(
        lines,
        [
            "│ID │Notes    │",
            "├───┼─────────┤",
            "│1  │alpha    │",
            "│   │beta     │",
            "│   │gamma    │",
            "│2  │end      │",
            "",
            "after",
        ]
    );
    assert_eq!(page.caret, (3, 5));
    assert_eq!(page.hit(6, 3, 0, 24), Some((3, beta + 1)));
    let wide = layout(text, beta, 80, 24, false);
    assert_eq!(wide.caret, (2, 11));
    assert_eq!(wide.rows[2].glyphs[0].text, "│");
}

#[test]
fn table_cells_keep_unicode_styles_and_links() {
    use unicode_width::UnicodeWidthStr;
    let text = "a|b\r\n---|---\r\n**界界界**|[long link](x)\r\nx\\|y|z";
    let page = layout(text, text.len(), 12, 24, false);
    let mut wide = 0;
    let mut links = 0;
    for (y, row) in page.rows.iter().enumerate() {
        for g in &row.glyphs {
            assert!(g.x as usize + g.text.width() <= 11);
            if g.text == "界" {
                wide += 1;
                assert!(g.modifiers.contains(Modifier::BOLD));
                assert_eq!(row.hit(g.x + 1), g.offset);
            }
            if g.text == "k" {
                links += 1;
                assert_eq!(
                    page.link(g.x, (y, row.hit(g.x))),
                    Some(&Target::Url("x".into()))
                );
            }
        }
    }
    assert_eq!(wide, 3);
    assert_eq!(links, 1);
    assert_eq!(page.rows.last().unwrap().hit(3), text.find("y|").unwrap());
    assert_eq!(page.caret, (page.rows.len() - 1, 8));
}

#[test]
fn table_layout_preserves_enclosing_markers() {
    for (text, expected) in [
        (
            "> |a|b|\n> |-| -|\n> |1|2|",
            "> |a|b|\u{2502} |-| -|\u{2502} |1|2|",
        ),
        ("- |a|b|\n  |-|-|\n  |1|2|", "- |a|b|  |-|-|  |1|2|"),
        (
            "[^1]: |a|b|\n    |-|-|\n    |1|2|",
            "[^1]: |a|b|    |-|-|    |1|2|",
        ),
        ("|aaaa|b|\n|-|-|\n|c|dddddd|", "|aaaa|b||-|-||c|dddddd|"),
    ] {
        let page = layout(text, 0, 12, 24, false);
        let rendered: String = page
            .rows
            .iter()
            .flat_map(|row| &row.glyphs)
            .map(|g| g.text)
            .collect();
        assert_eq!(rendered, expected);
    }
    // Even when a footnote-prefixed table wraps at a word boundary, it does
    // not turn into box-drawing table borders.
    let wrapped = layout("[^1]: |a|b|\n    |-|-|\n    |1|2|", 0, 11, 24, false);
    assert!(
        wrapped
            .rows
            .iter()
            .flat_map(|row| &row.glyphs)
            .all(|g| g.text != "│")
    );
}

#[test]
fn end_on_a_closed_table_line_inserts_before_the_next_word() {
    let text = "| ID | Notes |\n| --- | --- |\n| 1 | alpha beta gamma |";
    let beta = text.find("beta").unwrap();
    let page = layout(text, beta, 16, 24, false);
    let Action::Move(offset) = key_action(
        KeyCode::End,
        &page,
        || text,
        Selection::at(beta),
        "\n",
        KeyModifiers::NONE,
    ) else {
        panic!("End should move the cursor")
    };
    assert_eq!(offset, beta + 4);
    assert_eq!(page.hit(15, 3, 0, 24), Some((3, offset)));
    let mut next = layout(text, offset, 16, 24, false);
    next.prefer_position((3, u16::MAX), offset);
    assert_eq!(next.caret, (3, 9));
}

#[test]
fn unfinished_table_rows_only_show_typed_pipes() {
    let header = "|one|two|three|\n|---|---|-----|\n";
    for (source, pipes, x) in [
        ("|a", 1, 2),
        ("|a ", 1, 2),
        ("|a|", 2, 5),
        ("|a| ", 2, 5),
        ("|a|b", 2, 6),
        ("|a|b ", 2, 6),
        ("|a|b|", 3, 9),
        ("|a|b| ", 3, 9),
        ("|a|b|c", 3, 10),
        ("|a|b|c|", 4, 15),
        ("a|b|c", 2, 10),
    ] {
        let text = format!("{header}{source}");
        let mut page = layout(&text, text.len(), 80, 24, false);
        assert_eq!(page.caret, (2, x), "{source}");
        assert_eq!(page.rows[2].hit(0), header.len(), "{source}");
        let borders: Vec<_> = page.rows[2]
            .glyphs
            .iter()
            .filter(|g| g.text == "│")
            .collect();
        assert_eq!(borders.len(), pipes, "{source}");
        for border in borders {
            assert_eq!(text.as_bytes()[border.offset], b'|');
        }
        let (row, offset) = page.hit(13, 2, 0, 24).unwrap();
        if !source.ends_with("c|") {
            assert_eq!(offset, text.len(), "{source}");
            page.prefer_position((row, 13), offset);
            assert_eq!(page.caret, (2, x), "{source}");
        }
    }
}

#[test]
fn typed_pipe_after_padding_has_its_own_cursor_position() {
    let text = "|one|two|\n|---|---|\n|ab |c|";
    let pipe = text.find("|c|").unwrap();
    assert_eq!(layout(text, pipe - 1, 80, 24, false).caret, (2, 3));
    let page = layout(text, pipe, 80, 24, false);
    assert_eq!(page.caret, (2, 4));
    assert_eq!(page.rows[2].hit(4), pipe);
}

#[test]
fn open_wrapped_cell_ends_at_each_visible_word() {
    let text = "| ID | Notes |\n| --- | --- |\n| 1 | alpha beta gamma";
    let mut page = layout(text, text.len(), 16, 24, false);
    assert_eq!(page.caret, (4, 10));
    for (y, word) in [(2, "alpha"), (3, "beta"), (4, "gamma")] {
        let (row, offset) = page.hit(14, y, 0, 24).unwrap();
        assert_eq!(offset, text.find(word).unwrap() + word.len());
        page.prefer_position((row, 14), offset);
        assert_eq!(page.caret, (row, 5 + word.len() as u16));
    }
}

#[test]
fn table_caret_tracks_cell_ends_and_repeated_borders() {
    let text = "|a|b|\n|---|---|\n|abcdefghij|x|\n|y|z|";
    let first = text.find("abcdefghij").unwrap();
    let end = first + 10;
    // Four columns for the long cell, three for the short one.
    let page = layout(text, end, 11, 24, false);
    assert_eq!(page.caret, (4, 3));
    assert_eq!(page.rows[4].hit(3), end);
    assert_eq!(page.rows[4].hit(7), end + 2);
    for (y, row) in page.rows.iter().enumerate().skip(2).take(3) {
        for x in 0..10 {
            let offset = row.hit(x);
            let mut next = layout(text, offset, 11, 24, false);
            next.prefer_position((y, x), offset);
            assert_eq!(next.caret, (y, x));
        }
    }
}

#[test]
fn table_caret_follows_text_in_a_short_last_column() {
    for suffix in ["", "\n", "\r\n"] {
        let text = format!("a|b\n---|---\nabcdefghij|z{suffix}");
        let end = text.find('z').unwrap() + 1;
        let page = layout(&text, end, 9, 24, false);
        assert_eq!(page.caret, (2, 6));
        assert_eq!(page.rows[2].hit(6), end);
        assert_eq!(page.rows[4].hit(6), end);
    }
}

#[test]
fn table_padding_targets_the_end_of_the_current_cell() {
    let text = "| ID | Notes |\n| --- | --- |\n| 1 | alpha beta gamma |";
    let page = layout(text, 0, 16, 24, false);
    let after_one = text.find("1 ").unwrap() + 1;
    assert_eq!(page.rows[2].hit(3), after_one);
    assert_eq!(page.rows[4].hit(2), after_one);
    assert_eq!(page.rows[2].hit(12), text.find(" beta").unwrap());
    let mut next = layout(text, after_one, 16, 24, false);
    assert_eq!(next.caret, (2, 2));
    next.prefer_position((4, 2), after_one);
    assert_eq!(next.caret, (4, 2));
}

#[test]
fn tall_cells_wrap_independently_before_the_next_record() {
    let text = "|a|b|c|\n|-|-|-|\n|abcdefgh|1234567890|z|\n|d|e|f|";
    let page = layout(text, text.find('9').unwrap(), 16, 24, false);
    // Four separators leave 11 cells, shared as 4, 4 and 3.
    assert_eq!(page.caret, (4, 6));
    assert_eq!(page.rows[3].hit(1), text.find("efgh").unwrap());
    assert_eq!(page.rows[3].hit(6), text.find('5').unwrap());
    assert_eq!(page.rows[5].hit(1), text.rfind('d').unwrap());
    assert_eq!(page.rows.len(), 6);
}

#[test]
fn wrapped_table_rows_keep_selection_and_vertical_navigation() {
    let text = "before\n\nA|B\n---|---\nx|abcdefghijk\n\nend";
    let start = text.find("abcdefghijk").unwrap();
    let selection = Selection {
        anchor: start + 4,
        cursor: start + 8,
        drag_reveal: None,
    };
    let page = selected_layout(text, selection, 9, 24, false);
    assert_eq!(page.caret, (6, 4));
    assert_eq!(page.rows[5].hit(4), start + 4);
    let selected: String = page
        .rows
        .iter()
        .flat_map(|r| &r.glyphs)
        .filter(|g| g.selected)
        .map(|g| g.text)
        .collect();
    assert_eq!(selected, "efgh");
    for (row, line) in page.rows.iter().enumerate().skip(4).take(3) {
        let offset = line.hit(0);
        let mut next = layout(text, offset, 9, 24, false);
        next.prefer_position((row, 0), offset);
        assert_eq!(next.caret.0, row);
    }
}

#[test]
fn tiny_screens_and_fenced_tables_keep_normal_wrapping() {
    let text = "|a|b|\n|---|---|\n|long|word|";
    let page = layout(text, 0, 5, 24, false);
    assert_eq!(page.rows[1].hit(0), 4);
    let fenced = format!("```\n{text}\n```");
    let page = layout(&fenced, 0, 10, 24, false);
    assert_eq!(page.rows[4].hit(0), fenced.rfind("d|").unwrap());
}

#[test]
fn ordered_lists_count_siblings_and_leave_code_alone() {
    let text = "1. one\n1. **two**\n\n   3) child\n   1) child\n   - bullet\n1. three";
    assert_eq!(
        preview(text, 0),
        "1. one\n2. two\n\n   3) child\n   4) child\n   \u{2022} bullet\n3. three"
    );
    let text = "1. one\n1. two\n\n```\n1. a\n1. b\n```\n\n8. new\n1. next";
    assert_eq!(
        preview(text, 0),
        "1. one\n2. two\n\n```\n1. a\n1. b\n```\n\n8. new\n9. next"
    );
}

#[test]
fn ordered_lists_preserve_indentation_and_quote_prefixes() {
    assert_eq!(preview("  1. a\n  1. b", 0), "  1. a\n  2. b");
    assert_eq!(preview("> 1. a\n> 1. b", 0), "> 1. a\n\u{2502} 2. b");
}

#[test]
fn correct_list_numbers_keep_individual_click_targets() {
    let page = layout("10. a\n11. b", 0, 80, 24, false);
    assert_eq!(page.rows[1].hit(0), 6);
    assert_eq!(page.rows[1].hit(1), 7);
}

#[test]
fn list_preview_maps_changed_widths_to_source() {
    let text = "9. a\n1. b\n123. c";
    assert_eq!(preview(text, 8), "9. a\n10. b\n11. c");
    let page = layout(text, 8, 80, 24, false);
    assert_eq!(page.caret, (1, 4));
    assert_eq!(page.rows[1].hit(1), 5);
    assert_eq!(page.rows[1].hit(2), 6);
    assert_eq!(page.rows[2].hit(2), 13);
    assert_eq!(preview(text, 11), "9. a\n10. b\n123. c");
    assert_eq!(preview(text, 13), "9. a\n10. b\n123. c");
    assert_eq!(layout(text, 13, 80, 24, false).caret, (2, 3));
}

#[test]
fn nested_delimiters_reveal_as_one_expression() {
    let text = "_**both**_ *one* **two**";
    let page = layout(text, 0, 80, 24, true);
    let glyphs = &page.rows[0].glyphs;
    assert_eq!(glyphs[0].modifiers, Modifier::ITALIC | Modifier::BOLD);
    assert_eq!(glyphs[5].modifiers, Modifier::ITALIC);
    assert_eq!(glyphs[9].modifiers, Modifier::BOLD);
    assert_eq!(preview(text, 0), "both one two");
    for i in 1..10 {
        assert_eq!(preview(text, i), "_**both**_ one two");
        let revealed = layout(text, i, 80, 24, true);
        let glyphs = &revealed.rows[0].glyphs;
        assert_eq!(glyphs[0].modifiers, Modifier::ITALIC);
        assert_eq!(glyphs[9].modifiers, Modifier::ITALIC);
        for g in &glyphs[1..9] {
            assert_eq!(g.modifiers, Modifier::ITALIC | Modifier::BOLD);
        }
    }
    assert_eq!(preview(text, 10), "both one two");
    assert_eq!(preview(text, 12), "both *one* two");
}

#[test]
fn inline_styles_stay_styled_including_delimiters_while_editing() {
    // Inline code, bold, italic, strikethrough, and double-backtick code all
    // keep their style on both delimiters and content while the cursor is
    // inside.
    for (source, expected) in [
        ("`some code`", Modifier::REVERSED),
        ("``a ` b``", Modifier::REVERSED),
        ("**bold**", Modifier::BOLD),
        ("*italic*", Modifier::ITALIC),
        ("~~strike~~", Modifier::CROSSED_OUT),
    ] {
        for cursor in 1..source.len() {
            let page = layout(source, cursor, 80, 24, false);
            assert_eq!(preview(source, cursor), source);
            assert!(
                page.rows[0].glyphs.iter().all(|g| g.modifiers == expected),
                "expected {expected:?} across {source:?} at cursor {cursor}"
            );
        }
    }

    // Live editing inside `some code` keeps REVERSED styling on the text and
    // both backticks until a surrounding backtick is removed, and restores it
    // once surrounded again.
    let mut doc = Document::new("`some code`".into());
    let mut cursor = doc.source().find("code").unwrap();
    let check_all_modifiers = |source: &str, cursor: usize, expected: Modifier| {
        let page = layout(source, cursor, 80, 24, false);
        assert!(
            page.rows[0].glyphs.iter().all(|g| g.modifiers == expected),
            "expected {expected:?} for {source:?} at cursor {cursor}"
        );
    };
    check_all_modifiers(doc.source(), cursor, Modifier::REVERSED);
    cursor = doc.replace(Selection::at(cursor), cursor..cursor, "my ", None);
    assert_eq!(doc.source(), "`some my code`");
    check_all_modifiers(doc.source(), cursor, Modifier::REVERSED);

    // Delete the closing backtick: styling disappears.
    let end = doc.source().len();
    cursor = doc.replace(Selection::at(end), end - 1..end, "", None);
    assert_eq!(doc.source(), "`some my code");
    check_all_modifiers(doc.source(), cursor, Modifier::empty());

    // Restore the closing backtick and move back inside: styling returns,
    // including both backticks.
    cursor = doc.replace(Selection::at(cursor), cursor..cursor, "`", None);
    assert_eq!(doc.source(), "`some my code`");
    check_all_modifiers(doc.source(), cursor - 1, Modifier::REVERSED);

    // Delete the opening backtick: styling disappears.
    cursor = doc.replace(Selection::at(1), 0..1, "", None);
    assert_eq!(doc.source(), "some my code`");
    check_all_modifiers(doc.source(), cursor, Modifier::empty());

    // Nested bold + inline code keeps BOLD on outer markers and BOLD|REVERSED
    // on the inner backticks and code while editing inside.
    let nested = "**`code`**";
    let page = layout(nested, 4, 80, 24, false);
    assert_eq!(preview(nested, 4), nested);
    for (idx, g) in page.rows[0].glyphs.iter().enumerate() {
        let expected = if (2..8).contains(&idx) {
            Modifier::BOLD | Modifier::REVERSED
        } else {
            Modifier::BOLD
        };
        assert_eq!(g.modifiers, expected, "glyph {idx} ({:?})", g.text);
    }

    // Inline code inside a table cell and inside a scaled heading keeps its
    // style including surrounding backticks while revealed.
    let table = "| a |\n| - |\n| `xy` |";
    let table_cursor = table.find("xy").unwrap();
    let table_page = layout(table, table_cursor, 40, 10, false);
    let code_glyphs: Vec<_> = table_page.rows[2]
        .glyphs
        .iter()
        .filter(|g| matches!(g.text, "`" | "x" | "y"))
        .collect();
    assert_eq!(code_glyphs.len(), 4);
    assert!(
        code_glyphs
            .iter()
            .all(|g| g.modifiers.contains(Modifier::REVERSED))
    );

    let heading = "# `xy`";
    let heading_page = layout(heading, 3, 40, 10, true);
    assert_eq!(preview(heading, 3), "# `xy`");
    for (idx, g) in heading_page.rows[0].glyphs.iter().enumerate() {
        let expected = if idx >= 2 {
            Modifier::BOLD | Modifier::REVERSED
        } else {
            Modifier::BOLD
        };
        assert_eq!(g.modifiers, expected, "heading glyph {idx} ({:?})", g.text);
    }
    let mut osc = Vec::new();
    scaled(&mut osc, &heading_page.rows[0], 0).unwrap();
    let osc = String::from_utf8(osc).unwrap();
    assert!(osc.contains("\x1b[7m"));
}

#[test]
fn heading_changes_on_space_and_stays_large_while_editing() {
    for (text, scale) in [
        ("#", 1),
        ("# ", 3),
        ("# a", 3),
        ("## a", 2),
        ("###### a", 2),
        ("####### a", 1),
        ("#a", 1),
    ] {
        for i in 0..=text.len() {
            let page = layout(text, i, 80, 24, true);
            assert_eq!(page.rows[0].scale, scale, "{text:?}");
            assert_eq!(page.caret, (0, i as u16 * scale));
            assert_eq!(preview(text, i), text);
        }
    }
    assert_eq!(preview("# *title* ##\nnext", 13), "title\nnext");
    assert_eq!(preview("```\n# **no**\n```", 0), "```\n# **no**\n```");
}

#[test]
fn scaled_hit_testing_wrapping_and_scroll() {
    let text = "# abcdef\n**hi**";
    let page = layout(text, text.len(), 10, 6, true);
    assert_eq!(page.rows.len(), 3);
    assert_eq!(page.rows[0].hit(2), 2);
    assert_eq!(page.rows[1].hit(4), 6);
    assert_eq!(page.rows[2].hit(0), 11);
    assert_eq!(page.follow(0, 6), 1);
    assert_eq!(page.first_visible_above(2, 7), 0);
    assert_eq!(
        page.visible(1, 6).map(|(_, y, _)| y).collect::<Vec<_>>(),
        [0, 3]
    );
    assert_eq!(layout(text, 0, 80, 24, false).rows[0].scale, 1);
}

#[test]
fn osc_encodes_scaled_graphemes_and_filters_controls() {
    let text = "# 界e\u{301}\x07\x1b\n";
    let page = layout(text, text.len(), 80, 24, true);
    let row = &page.rows[0];
    assert_eq!(row.hit(5), 2);
    assert_eq!(row.hit(6), 5);
    let mut out = Vec::new();
    scaled(&mut out, row, 0).unwrap();
    let output = String::from_utf8(out).unwrap();
    assert!(output.contains("\x1b]66;s=3;界\x1b\\"));
    assert!(output.contains("\x1b]66;s=3;e\u{301}\x1b\\"));
    assert!(!output.contains('\x07'));
    assert_eq!(preview(text, text.len()), "界e\u{301}??\n");
}

#[test]
fn find_highlights_matches_in_text_inline_code_tables_and_scaled_headings() {
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::style::Color;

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
        assert!(osc.contains("\x1b[97;44m"));

        // Step to the second match (`foo`), so the heading becomes a non-active
        // yellow match and inline code is selected in blue.
        let crate::find::FindKey::Handled(crate::find::FindOutcome::Jump(second)) = find
            .handle_key(
                crossterm::event::KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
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
        assert!(osc.contains("\x1b[30;43m"));

        let mut terminal = Terminal::new(TestBackend::new(30, 12)).unwrap();
        let find_bar = crate::render::FindBar::new(&find.view(), 30, 2);
        terminal
            .draw(|frame| {
                crate::render::body(
                    frame,
                    &page,
                    0,
                    11,
                    &crate::render::Footer::Find(&find_bar),
                    &Default::default(),
                )
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        // Row 3 is "`foo` and foo" (after 3-row scaled heading).
        // `foo` is revealed because active match is inside it: '`' at x=0, 'f'
        // at x=1. The surrounding backticks remain styled as inline code while
        // the selected match drops REVERSED for the blue selection highlight.
        assert_eq!(buffer[(0, 3)].symbol(), "`");
        assert!(buffer[(0, 3)].modifier.contains(Modifier::REVERSED));
        assert_eq!(buffer[(4, 3)].symbol(), "`");
        assert!(buffer[(4, 3)].modifier.contains(Modifier::REVERSED));
        assert_eq!(buffer[(1, 3)].symbol(), "f");
        assert_eq!(buffer[(1, 3)].bg, Color::Blue);
        assert_eq!(buffer[(1, 3)].fg, Color::White);
        assert!(!buffer[(1, 3)].modifier.contains(Modifier::REVERSED));
        // Second "foo" on that line is a non-active match (black on yellow).
        assert_eq!(buffer[(10, 3)].symbol(), "f");
        assert_eq!(buffer[(10, 3)].bg, Color::Yellow);
        assert_eq!(buffer[(10, 3)].fg, Color::Black);
        // Table cell "foo" on row 4 (header) and row 6 (body) also highlight
        // yellow.
        assert_eq!(buffer[(5, 4)].symbol(), "f");
        assert_eq!(buffer[(5, 4)].bg, Color::Yellow);
        assert_eq!(buffer[(1, 6)].symbol(), "f");
        assert_eq!(buffer[(1, 6)].bg, Color::Yellow);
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
    // First match is opening "**" (0..2); second match is closing "**" (6..8).
    let crate::find::FindOutcome::Jump(first) = find.paste("**", &rope) else {
        panic!("expected opening **");
    };
    assert_eq!(first, 0..2);
    let crate::find::FindKey::Handled(crate::find::FindOutcome::Jump(second)) = find.handle_key(
        crossterm::event::KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &rope,
    ) else {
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
    // First "**bold**" reveals so closing "**" is visible, while "**other**"
    // stays previewed.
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
    crate::apply_find(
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
        crossterm::event::KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL),
        &tabs[active].document.text,
    ) else {
        panic!("expected tab switch");
    };
    crate::apply_find(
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
fn find_bar_renders_selection_counts_hints_and_scrolls_wide_queries() {
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::style::Color;

    let rope = crop::Rope::from("hello world hello");
    let mut find = crate::find::Find::default();
    find.open(&rope, Selection::at(0), None);
    find.paste("hello", &rope);
    // Select entire query with Ctrl-A.
    find.handle_key(
        crossterm::event::KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL),
        &rope,
    );

    let bar = crate::render::FindBar::new(&find.view(), 70, 2);
    assert_eq!(bar.cursor_x, Some(12));
    let page = layout("hello world hello", 0, 70, 3, false);
    let mut terminal = Terminal::new(TestBackend::new(70, 4)).unwrap();
    terminal
        .draw(|frame| {
            crate::render::body(
                frame,
                &page,
                0,
                3,
                &crate::render::Footer::Find(&bar),
                &Default::default(),
            )
        })
        .unwrap();
    let buffer = terminal.backend().buffer();
    let bottom: String = (0..70).map(|x| buffer[(x, 3)].symbol()).collect();
    assert!(bottom.starts_with(" Find: hello  1/2  |  Enter Next"));
    assert_eq!(buffer[(7, 3)].bg, Color::Blue);
    assert_eq!(buffer[(11, 3)].bg, Color::Blue);
    assert!(buffer[(0, 3)].modifier.contains(Modifier::REVERSED));

    // Wide CJK query scrolls cleanly across narrow and tiny widths without
    // panicking, keeping typed characters visible even on narrow terminals.
    let mut wide_find = crate::find::Find::default();
    wide_find.open(&rope, Selection::at(0), None);
    wide_find.paste("a界界界bc", &rope);
    for width in 0..40 {
        let bar = crate::render::FindBar::new(&wide_find.view(), width, 2);
        if width == 0 {
            assert_eq!(bar.cursor_x, None);
        } else {
            let x = bar.cursor_x.expect("cursor should be placed");
            assert!(x < width, "cursor {x} out of bounds for width {width}");
        }
    }

    // Verify actual rendered text on narrow bars with wide chars, tabs,
    // reversed selection, and a cursor inside a scrolled query.
    let render_bar = |find: &crate::find::Find, width: u16| -> (String, Vec<Color>, Option<u16>) {
        let bar = crate::render::FindBar::new(&find.view(), width, 2);
        let page = layout("x", 0, width, 1, false);
        let mut terminal = Terminal::new(TestBackend::new(width, 2)).unwrap();
        terminal
            .draw(|frame| {
                crate::render::body(
                    frame,
                    &page,
                    0,
                    1,
                    &crate::render::Footer::Find(&bar),
                    &Default::default(),
                )
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        let text: String = (0..width).map(|x| buffer[(x, 1)].symbol()).collect();
        let bgs: Vec<Color> = (0..width).map(|x| buffer[(x, 1)].bg).collect();
        (text, bgs, bar.cursor_x)
    };

    // Width 9 with a single wide CJK character keeps the character visible.
    let mut narrow_cjk = crate::find::Find::default();
    narrow_cjk.open(&rope, Selection::at(0), None);
    narrow_cjk.paste("界", &rope);
    let (text, _, cursor_x) = render_bar(&narrow_cjk, 9);
    assert!(text.contains('界'), "expected CJK glyph in {text:?}");
    assert_eq!(cursor_x, Some(3));

    // Width 5 with a single tab keeps the 4-cell tab visible under "/".
    let mut narrow_tab = crate::find::Find::default();
    narrow_tab.open(&rope, Selection::at(0), None);
    narrow_tab.paste("\t", &rope);
    let (text, _, cursor_x) = render_bar(&narrow_tab, 5);
    assert_eq!(text, "/    ");
    assert_eq!(cursor_x, Some(4));

    // Reversed selection (Shift+Left from end) highlights selected cells in
    // blue.
    let mut rev = crate::find::Find::default();
    rev.open(&rope, Selection::at(0), None);
    rev.paste("abcd", &rope);
    rev.handle_key(
        crossterm::event::KeyEvent::new(KeyCode::Left, KeyModifiers::SHIFT),
        &rope,
    );
    rev.handle_key(
        crossterm::event::KeyEvent::new(KeyCode::Left, KeyModifiers::SHIFT),
        &rope,
    );
    let (text, bgs, cursor_x) = render_bar(&rev, 25);
    assert!(text.starts_with(" Find: abcd"));
    assert_eq!(bgs[7], Color::Reset);
    assert_eq!(bgs[8], Color::Reset);
    assert_eq!(bgs[9], Color::Blue);
    assert_eq!(bgs[10], Color::Blue);
    assert_eq!(cursor_x, Some(9));

    // Cursor inside a horizontally scrolled query stays visible on its char.
    let mut scrolled = crate::find::Find::default();
    scrolled.open(&rope, Selection::at(0), None);
    scrolled.paste("abcdefghijkl", &rope);
    for _ in 0..4 {
        scrolled.handle_key(
            crossterm::event::KeyEvent::new(KeyCode::Left, KeyModifiers::NONE),
            &rope,
        );
    }
    let (text, _, cursor_x) = render_bar(&scrolled, 12);
    let x = cursor_x.unwrap() as usize;
    assert_eq!(&text[x..x + 1], "i");
}

#[test]
fn closing_find_and_closed_f3_keep_delimiters_and_list_digits_revealed() {
    use crossterm::event::Event;
    use crossterm::event::KeyEvent;

    let text = "_**bold**_ and **other**\n1. a\n1. b";
    let mut editor = crate::Editor::new(
        vec![Tab::new("note.md".into(), Document::new(text.into()))],
        false,
    );
    let now = Instant::now();
    let render_lines = |editor: &mut crate::Editor| -> Vec<String> {
        let tab = &editor.tabs[editor.active];
        let index = tab.document.preview(&mut editor.syntax);
        let view = crate::layout::View {
            width: 40,
            height: 6,
            kitty: false,
        };
        let window = view.window(&tab.document.text, index, tab.selection.cursor);
        let page = view.page(
            &window,
            index,
            tab.selection,
            crate::active_highlights(&editor.find, tab),
        );
        page.rows
            .iter()
            .map(|r| r.glyphs.iter().map(|g| g.text).collect())
            .collect()
    };

    // Open Find, search "_", step to closing "_" of "_**bold**_", then press
    // Esc.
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
    // Nested delimiters stay revealed while the closing "_" selection remains
    // active.
    assert_eq!(render_lines(&mut editor)[0], "_**bold**_ and other");

    // Pressing Esc again clears selection and restores preview.
    editor.send(
        Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
        40,
        8,
        now,
    );
    assert_eq!(render_lines(&mut editor)[0], "bold and other");

    // Closed F3 on "1." reveals the original digits on the second ordered list
    // item.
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
    let mut combining = crate::Editor::new(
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

    // Restoring a stepped closing-delimiter origin after a non-matching query
    // preserves the reveal when Find closes.
    let mut restored = crate::Editor::new(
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
    use crossterm::event::Event;
    use crossterm::event::KeyEvent;
    use crossterm::event::MouseButton;
    use crossterm::event::MouseEvent;
    use crossterm::event::MouseEventKind;

    let mut editor = crate::Editor::new(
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

    // Clicking a reflowed table after finding a cell word must keep the table
    // reflowed between mouse-down and mouse-up so no unintended selection is
    // created.
    let table_text = "| alpha | beta |\n| --- | --- |\n| 1 | 2 |";
    let mut table_editor = crate::Editor::new(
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

    // Switching tabs and returning while Find is open retains the exact match
    // inside a multi-match grapheme cluster (2/3, not 1/3).
    let mut multi = crate::Editor::new(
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
        Event::Key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL)),
        40,
        6,
        now,
    );
    assert_eq!(multi.active, 0);
    assert_eq!(multi.find.view().current, Some(1));
}

#[test]
fn table_matches_on_discarded_whitespace_or_delimiters_stay_visible() {
    let text = "| a | b |\n| ----- | ----- |\n| alpha beta | c |";
    let rope = crop::Rope::from(text);

    // Search for a space that reflow trims from "| a | b |".
    let mut find = crate::find::Find::default();
    find.open(&rope, Selection::at(0), None);
    let crate::find::FindOutcome::Jump(space_match) = find.paste(" ", &rope) else {
        panic!("expected space match");
    };
    let selection = Selection {
        anchor: space_match.start,
        cursor: space_match.end,
        drag_reveal: None,
    };
    let page = crate::layout::layout(
        text,
        selection,
        find.highlights(),
        20,
        10,
        false,
        &mut Default::default(),
    );
    assert!(
        page.rows
            .iter()
            .flat_map(|r| &r.glyphs)
            .any(|g| g.selected && g.text == " "),
        "trimmed table space should remain visible as a selected source glyph"
    );

    // Search for a normal cell word keeps the table reflowed with box borders.
    let mut find_word = crate::find::Find::default();
    find_word.open(&rope, Selection::at(0), None);
    let crate::find::FindOutcome::Jump(word_match) = find_word.paste("alpha", &rope) else {
        panic!("expected word match");
    };
    let selection = Selection {
        anchor: word_match.start,
        cursor: word_match.end,
        drag_reveal: None,
    };
    let page = crate::layout::layout(
        text,
        selection,
        find_word.highlights(),
        20,
        10,
        false,
        &mut Default::default(),
    );
    assert!(
        page.rows
            .iter()
            .flat_map(|r| &r.glyphs)
            .any(|g| g.text == "│"),
        "visible cell match should keep reflowed table borders"
    );

    // Searching "-" across a compressed delimiter row ensures every match (even
    // dashes dropped by rule shrinking) renders a visible selected glyph.
    let compressed = "|a|b|\n|-----|-----|\n|1|2|";
    let comp_rope = crop::Rope::from(compressed);
    let mut find_dash = crate::find::Find::default();
    find_dash.open(&comp_rope, Selection::at(0), None);
    let crate::find::FindOutcome::Jump(mut active) = find_dash.paste("-", &comp_rope) else {
        panic!("expected dash match");
    };
    let total = find_dash.view().total;
    assert_eq!(total, 10);
    for step in 0..total {
        let selection = Selection {
            anchor: active.start,
            cursor: active.end,
            drag_reveal: None,
        };
        let page = crate::layout::layout(
            compressed,
            selection,
            find_dash.highlights(),
            10,
            10,
            false,
            &mut Default::default(),
        );
        assert!(
            page.rows.iter().flat_map(|r| &r.glyphs).any(|g| g.selected),
            "delimiter match {step} ({active:?}) should be visible"
        );
        let crate::find::FindKey::Handled(crate::find::FindOutcome::Jump(next)) = find_dash
            .handle_key(
                crossterm::event::KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
                &comp_rope,
            )
        else {
            panic!("expected next dash match");
        };
        active = next;
    }
}

#[test]
fn editor_dispatch_handles_find_mouse_tabs_and_passthrough_prompts() {
    use crossterm::event::Event;
    use crossterm::event::KeyEvent;
    use crossterm::event::MouseButton;
    use crossterm::event::MouseEvent;
    use crossterm::event::MouseEventKind;

    let dir = tempfile::tempdir().unwrap();
    let first = dir.path().join("first.md");
    let second = dir.path().join("second.md");
    let body_one = format!("alpha\n{}alpha\n", "line\n".repeat(20));
    let body_two = "second alpha".to_string();
    std::fs::write(&first, &body_one).unwrap();
    std::fs::write(&second, &body_two).unwrap();

    let mut editor = crate::Editor::new(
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

    // Drag/Up in the document without a prior document Down keeps Find open.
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

    // Clicking the second tab in the tab bar switches tabs and searches the new
    // tab.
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

    // Make tab 1 dirty and modify it on disk to test Ctrl-S conflict, Ctrl-W,
    // and Ctrl-Q passing through cleanly while Find is open.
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
    assert!(editor.conflict.is_some());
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
    assert_eq!(editor.confirm, Some('w'));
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
    assert_eq!(editor.confirm, Some('q'));
    assert!(editor.status().contains("Press Ctrl-Q again"));
}

#[test]
fn parse_args_handles_stdin_dash_double_dash_and_options() {
    use std::ffi::OsString;
    use std::path::PathBuf;

    use crate::CliAction;
    use crate::Input;

    let parse = |args: &[&str]| crate::parse_args(args.iter().map(OsString::from));

    assert_eq!(parse(&["-h"]).unwrap(), CliAction::Help);
    assert_eq!(parse(&["--help"]).unwrap(), CliAction::Help);
    assert_eq!(
        parse(&[]).unwrap(),
        CliAction::Open {
            kitty: None,
            inputs: vec![],
        }
    );
    assert_eq!(
        parse(&["--kitty", "-", "notes.md"]).unwrap(),
        CliAction::Open {
            kitty: Some(true),
            inputs: vec![Input::Stdin, Input::File(PathBuf::from("notes.md"))],
        }
    );
    assert_eq!(
        parse(&["--plain", "--", "-", "--kitty"]).unwrap(),
        CliAction::Open {
            kitty: Some(false),
            inputs: vec![
                Input::File(PathBuf::from("-")),
                Input::File(PathBuf::from("--kitty")),
            ],
        }
    );
    assert!(parse(&["--unknown"]).is_err());
}

#[test]
fn startup_reads_piped_stdin_explicit_dash_and_deduplicates_stdin() {
    use std::path::Path;

    use crate::Input;

    // Terminal stdin with no arguments opens untitled.md.
    let tabs =
        crate::initial_tabs(vec![], true, || panic!("should not read terminal stdin")).unwrap();
    assert_eq!(tabs.len(), 1);
    assert_eq!(tabs[0].path.as_deref(), Some(Path::new("untitled.md")));
    assert!(!tabs[0].document.dirty());

    // Piped stdin with no arguments opens a single clean [stdin] tab.
    let tabs = crate::initial_tabs(vec![], false, || Ok("# Piped\r\n**hi**".into())).unwrap();
    assert_eq!(tabs.len(), 1);
    assert_eq!(tabs[0].path, None);
    assert_eq!(tabs[0].label(), "[stdin]");
    assert_eq!(tabs[0].display_path(), "[stdin]");
    assert_eq!(tabs[0].document.source(), "# Piped\r\n**hi**");
    assert_eq!(tabs[0].newline, "\r\n");
    assert!(!tabs[0].document.dirty());
    assert!(tabs[0].document.saved.is_none());

    // Empty piped stdin is clean and empty.
    let empty = crate::initial_tabs(vec![], false, || Ok(String::new())).unwrap();
    assert_eq!(empty.len(), 1);
    assert_eq!(empty[0].path, None);
    assert!(!empty[0].document.dirty());

    // Explicit `-` opens alongside files and deduplicates repeated `-`.
    let dir = tempfile::tempdir().unwrap();
    let note = dir.path().join("note.md");
    std::fs::write(&note, "file body").unwrap();
    let mut calls = 0;
    let tabs = crate::initial_tabs(
        vec![Input::File(note.clone()), Input::Stdin, Input::Stdin],
        true,
        || {
            calls += 1;
            Ok("stdin body".into())
        },
    )
    .unwrap();
    assert_eq!(calls, 1);
    assert_eq!(tabs.len(), 2);
    assert_eq!(tabs[0].path.as_deref(), Some(note.as_path()));
    assert_eq!(tabs[1].path, None);
    assert_eq!(tabs[1].document.source(), "stdin body");

    // Passing file arguments with piped stdin does NOT read stdin unless `-` is
    // given.
    let tabs = crate::initial_tabs(vec![Input::File(note.clone())], false, || {
        panic!("stdin should not be read when paths are given without -")
    })
    .unwrap();
    assert_eq!(tabs.len(), 1);
    assert_eq!(tabs[0].path.as_deref(), Some(note.as_path()));

    // Non-UTF-8 or I/O error on stdin reports "stdin" context.
    let err = crate::initial_tabs(vec![], false, || {
        Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "invalid utf-8",
        ))
    })
    .err()
    .expect("stdin error should fail startup");
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    assert!(err.to_string().contains("stdin:"));
}

#[test]
fn stdin_document_stays_clean_until_edited_and_protects_existing_files() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("existing.md");
    std::fs::write(&path, "piped").unwrap();

    let mut doc = Document::from_stdin("piped".into());
    assert!(!doc.dirty());

    // Editing marks dirty; undoing back to piped text restores clean state.
    doc.replace(Selection::at(5), 5..5, " edit", None);
    assert!(doc.dirty());
    // Existing file with original stdin text is still protected because it was
    // not loaded from disk.
    assert_eq!(
        doc.save(&path, None).unwrap(),
        SaveOutcome::Conflict("piped".into())
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "piped");

    doc.restore(History::Undo).unwrap();
    assert!(!doc.dirty());

    // Saving unedited stdin content to a brand-new file writes all piped text.
    let fresh = dir.path().join("fresh.md");
    assert_eq!(doc.save(&fresh, None).unwrap(), SaveOutcome::Saved);
    assert_eq!(std::fs::read_to_string(&fresh).unwrap(), "piped");
    assert!(!doc.dirty());
    assert!(doc.saved.is_some());
}

#[test]
fn stdin_tab_navigation_and_tab_bar_label() {
    use crate::render::TabBar;

    let dir = tempfile::tempdir().unwrap();
    let linked = dir.path().join("linked.md");
    std::fs::write(&linked, "linked body").unwrap();

    // Unedited [stdin] follows internal anchors and replaces on file link.
    let mut tabs = vec![Tab::from_stdin(Document::from_stdin(
        "# Top\n\n## Section\n".into(),
    ))];
    let mut active = 0;
    follow(
        &mut tabs,
        &mut active,
        Target::Url("#section".into()),
        false,
    )
    .unwrap();
    assert_eq!(tabs[0].selection.cursor, 7);

    // Absolute file link replaces unedited [stdin] tab.
    follow(
        &mut tabs,
        &mut active,
        Target::Url(format!("file://{}", linked.display()).into()),
        false,
    )
    .unwrap();
    assert_eq!(tabs.len(), 1);
    assert_eq!(tabs[0].path.as_deref(), Some(linked.as_path()));

    // Edited [stdin] opens a new tab instead of discarding edits.
    let mut tabs = vec![
        Tab::from_stdin(Document::from_stdin("from stdin".into())),
        Tab::new(dir.path().join("other.md"), Document::new("other".into())),
    ];
    tabs[0]
        .document
        .replace(Selection::at(0), 0..0, "edit ", None);
    let bar = TabBar::new(&tabs, 0, None, 30, 5);
    let page = selected_layout("edit from stdin", Selection::default(), 30, 3, false);
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(30, 5)).unwrap();
    terminal
        .draw(|frame| {
            crate::render::body(
                frame,
                &page,
                0,
                3,
                &crate::render::Footer::Status("status"),
                &bar,
            )
        })
        .unwrap();
    let row0: String = (0..30)
        .map(|x| terminal.backend().buffer()[(x, 0)].symbol().to_owned())
        .collect();
    assert!(row0.starts_with("*[stdin] "));
    assert!(row0.contains("other.md"));

    let mut active = 0;
    follow(
        &mut tabs,
        &mut active,
        Target::Url(format!("file://{}", linked.display()).into()),
        false,
    )
    .unwrap();
    assert_eq!(tabs.len(), 3);
    assert_eq!(active, 2);
    assert_eq!(tabs[0].path, None);
}

#[test]
fn save_bar_renders_prefix_selection_hints_and_narrow_widths() {
    use crate::render::SaveBar;
    use crate::save_as::SavePrompt;

    let mut prompt = SavePrompt::default();
    prompt.open();
    let bar = SaveBar::new(&prompt.view(), 60);
    assert!(bar.cursor_x.is_some());
    let page = selected_layout("body", Selection::default(), 60, 4, false);
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(60, 5)).unwrap();
    terminal
        .draw(|frame| {
            crate::render::body(
                frame,
                &page,
                0,
                4,
                &crate::render::Footer::Save(&bar),
                &Default::default(),
            )
        })
        .unwrap();
    let buffer = terminal.backend().buffer();
    let line: String = (0..60)
        .map(|x| buffer[(x, 4)].symbol().to_owned())
        .collect();
    assert!(line.starts_with(" Save as: untitled.md"));
    assert!(line.contains("Enter Save"));
    // "untitled.md" is selected in blue.
    assert_eq!(buffer[(10, 4)].bg, ratatui::style::Color::Blue);

    // Wide Unicode and very narrow widths never panic and keep cursor in
    // bounds.
    prompt.paste("目录/文档名称很长很长.md");
    for width in 0..30 {
        let bar = SaveBar::new(&prompt.view(), width);
        if width == 0 {
            assert_eq!(bar.cursor_x, None);
        } else {
            assert!(bar.cursor_x.unwrap() < width);
        }
    }
}

#[test]
fn editor_stdin_ephemeral_quit_and_save_as_lifecycle() {
    use crossterm::event::Event;
    use crossterm::event::KeyEvent;
    use crossterm::event::MouseButton;
    use crossterm::event::MouseEvent;
    use crossterm::event::MouseEventKind;

    let now = Instant::now();
    let ctrl = |c| Event::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL));
    let key = |code| Event::Key(KeyEvent::new(code, KeyModifiers::NONE));

    // 1. Ephemeral view: unedited stdin quits immediately on Ctrl-Q and Ctrl-W.
    let mut editor = crate::Editor::new(
        vec![Tab::from_stdin(Document::from_stdin("# Hello\n".into()))],
        false,
    );
    assert!(editor.status().contains("[stdin]"));
    assert!(!editor.status().contains('*'));
    assert!(editor.send(ctrl('q'), 60, 10, now));
    assert!(editor.send(ctrl('w'), 60, 10, now));

    // 2. Edited stdin requires confirmation to quit or close; undo restores
    //    clean state.
    editor.send(key(KeyCode::Char('!')), 60, 10, now);
    assert!(editor.tabs[0].document.dirty());
    assert!(editor.status().contains("[stdin] *"));
    assert!(!editor.send(ctrl('q'), 60, 10, now));
    assert_eq!(editor.confirm, Some('q'));
    assert!(editor.send(ctrl('q'), 60, 10, now));
    editor.send(ctrl('z'), 60, 10, now);
    assert!(!editor.tabs[0].document.dirty());
    assert!(editor.send(ctrl('q'), 60, 10, now));

    // 3. Save As from unedited stdin creates a new file and attaches the tab to
    //    it.
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("saved.md");
    let existing = dir.path().join("existing.md");
    let open_other = dir.path().join("other.md");
    std::fs::write(&existing, "on disk").unwrap();
    std::fs::write(&open_other, "other").unwrap();

    let mut editor = crate::Editor::new(
        vec![
            Tab::from_stdin(Document::from_stdin("from stdin\n".into())),
            Tab::new(open_other.clone(), Document::new("other".into())),
        ],
        false,
    );

    // Ctrl-S while Find is open closes Find and opens Save As.
    editor.send(ctrl('f'), 60, 10, now);
    assert!(editor.find.is_open());
    editor.send(ctrl('s'), 60, 10, now);
    assert!(!editor.find.is_open());
    assert!(editor.save_as.is_open());
    assert_eq!(editor.save_as.view().path, "untitled.md");

    // Clicking on the Save As bar keeps it open; clicking in the document
    // closes it.
    editor.send(
        Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 10,
            row: 9,
            modifiers: KeyModifiers::NONE,
        }),
        60,
        10,
        now,
    );
    assert!(editor.save_as.is_open());
    editor.send(
        Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 2,
            row: 1,
            modifiers: KeyModifiers::NONE,
        }),
        60,
        10,
        now,
    );
    assert!(!editor.save_as.is_open());

    // Saving to a path already open in another tab is rejected.
    editor.send(ctrl('s'), 60, 10, now);
    editor.send(
        Event::Paste(open_other.to_string_lossy().into()),
        60,
        10,
        now,
    );
    editor.send(key(KeyCode::Enter), 60, 10, now);
    assert!(!editor.save_as.is_open());
    assert_eq!(editor.tabs[0].path, None);
    assert!(editor.status().contains("Already open in another tab"));
    assert_eq!(std::fs::read_to_string(&open_other).unwrap(), "other");

    // Saving to an existing file warns instead of overwriting; Esc cancels and
    // keeps [stdin].
    editor.send(ctrl('s'), 60, 10, now);
    editor.send(Event::Paste(existing.to_string_lossy().into()), 60, 10, now);
    editor.send(key(KeyCode::Enter), 60, 10, now);
    assert!(editor.conflict.is_some());
    assert_eq!(editor.tabs[0].path, None);
    assert!(editor.status().contains("File already exists on disk"));
    assert_eq!(std::fs::read_to_string(&existing).unwrap(), "on disk");

    editor.send(key(KeyCode::Esc), 60, 10, now);
    assert!(editor.conflict.is_none());
    assert_eq!(editor.tabs[0].path, None);

    // Reopening Ctrl-S remembers the previous path; confirming with Ctrl-O
    // overwrites if unchanged, or warns again if changed externally.
    editor.send(ctrl('s'), 60, 10, now);
    assert_eq!(editor.save_as.view().path, existing.to_string_lossy());
    editor.send(key(KeyCode::Enter), 60, 10, now);
    assert!(editor.conflict.is_some());
    std::fs::write(&existing, "changed again").unwrap();
    editor.send(ctrl('o'), 60, 10, now);
    assert!(editor.conflict.is_some());
    assert_eq!(editor.tabs[0].path, None);
    assert!(editor.status().contains("File changed again on disk"));
    assert_eq!(std::fs::read_to_string(&existing).unwrap(), "changed again");

    // Cancel and save to a fresh target path.
    editor.send(key(KeyCode::Esc), 60, 10, now);
    editor.send(ctrl('s'), 60, 10, now);
    editor.send(Event::Paste(target.to_string_lossy().into()), 60, 10, now);
    editor.send(key(KeyCode::Enter), 60, 10, now);
    assert!(!editor.save_as.is_open());
    assert_eq!(editor.tabs[0].path.as_deref(), Some(target.as_path()));
    assert!(!editor.tabs[0].document.dirty());
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "from stdin\n");
    assert!(editor.status().contains("Saved"));

    // Subsequent edits save directly to `target` without reopening Save As.
    editor.send(key(KeyCode::Char('>')), 60, 10, now);
    editor.send(ctrl('s'), 60, 10, now);
    assert!(!editor.save_as.is_open());
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "fr>om stdin\n");
}

#[test]
fn editor_save_as_ctrl_o_overwrites_and_attaches_path() {
    use crossterm::event::Event;
    use crossterm::event::KeyEvent;

    let dir = tempfile::tempdir().unwrap();
    let existing = dir.path().join("overwrite.md");
    std::fs::write(&existing, "old content").unwrap();

    let mut editor = crate::Editor::new(
        vec![Tab::from_stdin(Document::from_stdin("new content".into()))],
        false,
    );
    let now = Instant::now();
    let ctrl = |c| Event::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL));
    let key = |code| Event::Key(KeyEvent::new(code, KeyModifiers::NONE));

    editor.send(ctrl('s'), 60, 10, now);
    editor.send(Event::Paste(existing.to_string_lossy().into()), 60, 10, now);
    editor.send(key(KeyCode::Enter), 60, 10, now);
    assert!(editor.conflict.is_some());
    assert_eq!(editor.tabs[0].path, None);

    editor.send(ctrl('o'), 60, 10, now);
    assert!(editor.conflict.is_none());
    assert_eq!(editor.tabs[0].path.as_deref(), Some(existing.as_path()));
    assert!(!editor.tabs[0].document.dirty());
    assert_eq!(std::fs::read_to_string(&existing).unwrap(), "new content");
    assert!(editor.status().contains("Saved"));
}

fn row_texts(page: &crate::layout::Page<'_>) -> Vec<String> {
    page.rows
        .iter()
        .map(|row| row.glyphs.iter().map(|g| g.text).collect())
        .collect()
}

#[test]
fn word_wrap_flows_whole_words_and_handles_exact_width_and_spaces() {
    assert_eq!(
        row_texts(&layout("hello world", 0, 10, 10, false)),
        ["hello", "world"]
    );
    assert_eq!(
        row_texts(&layout("the quick brown fox jumps", 0, 12, 10, false)),
        ["the quick", "brown fox", "jumps"]
    );
    // Exact limit before a space does not leave a stray leading space.
    assert_eq!(
        row_texts(&layout("hello world foo", 0, 12, 10, false)),
        ["hello world", "foo"]
    );
    // Two exact-width words do not produce a blank space-only row between them.
    assert_eq!(
        row_texts(&layout("123456789 abcdefghi", 0, 10, 10, false)),
        ["123456789", "abcdefghi"]
    );
    // A trailing space at the exact line limit moves the insertion point to
    // column 0 of the next visual row.
    let trailing = layout("123456789 ", 10, 10, 10, false);
    assert_eq!(row_texts(&trailing), ["123456789", ""]);
    assert_eq!(trailing.caret, (1, 0));
    assert_eq!(layout("123456789 ", 9, 10, 10, false).caret, (0, 9));
    // Extra spaces before a wrapped word remain visible and editable.
    assert_eq!(
        row_texts(&layout("hello  world", 0, 10, 10, false)),
        ["hello ", "world"]
    );
    assert_eq!(
        row_texts(&layout("hello     world", 0, 10, 10, false)),
        ["hello    ", "world"]
    );
    assert_eq!(
        row_texts(&layout("hello      world", 0, 10, 10, false)),
        ["hello    ", " world"]
    );
}

#[test]
fn word_wrap_breaks_overlong_words_tabs_and_preserves_leading_indentation() {
    assert_eq!(
        row_texts(&layout("hi supercalifragilistic", 0, 10, 10, false)),
        ["hi", "supercali", "fragilist", "ic"]
    );
    // Leading spaces do not create a blank row above an overlong first word,
    // and overflowing indentation is hard-wrapped rather than consumed.
    assert_eq!(
        row_texts(&layout("    abcdefghij", 0, 11, 10, false)),
        ["    abcdef", "ghij"]
    );
    assert_eq!(row_texts(&layout("    x", 0, 5, 10, false)), ["    ", "x"]);
    assert_eq!(
        row_texts(&layout("     x", 0, 5, 10, false)),
        ["    ", " x"]
    );
    assert_eq!(
        row_texts(&layout("  hello world", 0, 11, 10, false)),
        ["  hello", "world"]
    );
    assert_eq!(
        row_texts(&layout("\thello world", 0, 12, 10, false)),
        ["    hello", "world"]
    );
    assert_eq!(
        row_texts(&layout("hello\tworld", 0, 12, 10, false)),
        ["hello    ", "world"]
    );
    assert_eq!(
        row_texts(&layout("hello\tworld", 0, 9, 10, false)),
        ["hello", "    worl", "d"]
    );
    // Non-breaking space keeps words together.
    assert_eq!(
        row_texts(&layout("a hello\u{00A0}world", 0, 13, 10, false)),
        ["a", "hello\u{00A0}world"]
    );
    // Wide CJK characters flow as a word and fall back to grapheme breaks.
    assert_eq!(
        row_texts(&layout("a 界界界", 0, 6, 10, false)),
        ["a", "界界", "界"]
    );
    // Tiny widths never panic, keep every glyph within the line budget, and
    // retain wrap spaces as visible glyphs at width 1 where no break column
    // fits on screen.
    for width in 0..=4 {
        let page = layout("a b\t界 hello", 0, width, 10, false);
        let limit = width.saturating_sub(1).max(1);
        for row in &page.rows {
            for g in &row.glyphs {
                assert!(g.x < limit, "glyph out of bounds at width {width}");
            }
        }
    }
    let width_one = layout("a b", 1, 1, 10, false);
    assert_eq!(row_texts(&width_one), ["a", " ", "b"]);
    assert_eq!(width_one.caret, (1, 0));
    assert_eq!(width_one.rows[1].hit(0), 1);
    assert_eq!(width_one.rows[0].break_highlight, None);
}

#[test]
fn word_wrap_keeps_inline_markdown_list_numbers_and_scaled_headings_intact() {
    // Hidden delimiters inside a word do not split it.
    assert_eq!(
        row_texts(&layout("aa foo**bar** baz", 0, 10, 10, false)),
        ["aa foobar", "baz"]
    );
    // Hidden opening delimiters stay attached to the wrapped word, and
    // Shift+Home at the wrapped row start does not jump forward over "**".
    let before_bold = layout("hello **world**", 6, 10, 10, false);
    assert_eq!(row_texts(&before_bold), ["hello", "world"]);
    assert_eq!(before_bold.rows[0].hit(u16::MAX), 5);
    assert_eq!(before_bold.caret, (1, 0));
    assert_eq!(layout("hello **world**", 5, 10, 10, false).caret, (0, 5));
    let Action::Move(home_offset) = key_action(
        KeyCode::Home,
        &before_bold,
        || "hello **world**",
        Selection::at(6),
        "\n",
        KeyModifiers::SHIFT,
    ) else {
        panic!("Shift+Home should move cursor");
    };
    assert_eq!(home_offset, 6);

    // Closing delimiters before a wrapped space keep End after the bold span.
    let after_bold = layout("**hello** world", 15, 10, 10, false);
    assert_eq!(row_texts(&after_bold), ["hello", "world"]);
    assert_eq!(after_bold.rows[0].hit(u16::MAX), 9);

    // A closing delimiter right after an overflowing consumed wrap space stays
    // outside the continuation row's Home target.
    let code_space = layout("`abc `def", 6, 4, 10, false);
    assert_eq!(row_texts(&code_space), ["abc", "def"]);
    let Action::Move(code_home) = key_action(
        KeyCode::Home,
        &code_space,
        || "`abc `def",
        Selection::at(6),
        "\n",
        KeyModifiers::SHIFT,
    ) else {
        panic!("Shift+Home should move cursor");
    };
    assert_eq!(code_home, 6);

    // Tab wrap before hidden opening delimiters places End before the markers.
    let tab_bold = layout("hello\t**world**", 0, 12, 10, false);
    assert_eq!(row_texts(&tab_bold), ["hello    ", "world"]);
    assert_eq!(tab_bold.rows[0].hit(u16::MAX), 6);
    let mut tab_end = layout("hello\t**world**", 6, 12, 10, false);
    assert_eq!(tab_end.caret, (1, 0));
    tab_end.prefer_position((0, u16::MAX), 6);
    assert_eq!(tab_end.caret, (0, 9));

    // Tab wrap before hidden closing delimiters places End outside the span.
    let tab_code = layout("`abc\t`def", 0, 8, 10, false);
    assert_eq!(row_texts(&tab_code), ["abc    ", "def"]);
    assert_eq!(tab_code.rows[0].hit(u16::MAX), 6);
    let after_tab_code = layout("`abc\t`def", 6, 8, 10, false);
    assert_eq!(row_texts(&after_tab_code), ["abc    ", "def"]);

    // Adjacent closing and opening delimiters after a tab split between them.
    let tab_both = layout("`abc\t`**def**", 0, 8, 10, false);
    assert_eq!(row_texts(&tab_both), ["abc    ", "def"]);
    assert_eq!(tab_both.rows[0].hit(u16::MAX), 6);
    assert_eq!(
        row_texts(&layout("`abc\t`**def**", 6, 8, 10, false)),
        ["abc    ", "def"]
    );

    // Nested closing delimiters after a tab stay on the first row.
    let tab_nested = layout("**`abc\t`**.def", 0, 8, 10, false);
    assert_eq!(row_texts(&tab_nested), ["abc    ", ".def"]);
    assert_eq!(tab_nested.rows[0].hit(u16::MAX), 10);

    // Renumbered ordered lists wrap cleanly at word boundaries.
    assert_eq!(
        row_texts(&layout("9. a\n1. alpha beta", 0, 10, 10, false)),
        ["9. a", "10. alpha", "beta"]
    );

    // Hard-wrap before hidden opening markers preserves the wrap-end boundary
    // across delimiter hide/reveal (e.g. clicking col 3 inside `abc**def**`).
    let hard_bold = "abc**def**";
    let mut editor = crate::Editor::new(
        vec![Tab::new("b.md".into(), Document::new(hard_bold.into()))],
        false,
    );
    editor.tabs[0].selection = Selection::at(6);
    let now = Instant::now();
    for kind in [
        crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
        crossterm::event::MouseEventKind::Up(crossterm::event::MouseButton::Left),
    ] {
        editor.send(
            crossterm::event::Event::Mouse(crossterm::event::MouseEvent {
                kind,
                column: 3,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
            4,
            10,
            now,
        );
    }
    assert_eq!(editor.tabs[0].selection, Selection::at(3));
    editor.send(
        crossterm::event::Event::Key(crossterm::event::KeyEvent::new(
            KeyCode::Home,
            KeyModifiers::NONE,
        )),
        4,
        10,
        now,
    );
    assert_eq!(editor.tabs[0].selection, Selection::at(0));

    // Scaled headings wrap whole words both hidden and revealed.
    let hidden_heading = layout("# Hello world\n", 14, 20, 10, true);
    assert_eq!(row_texts(&hidden_heading), ["Hello", "world", ""]);
    assert_eq!(hidden_heading.rows[0].scale, 3);
    assert_eq!(hidden_heading.rows[1].scale, 3);
    let revealed_heading = layout("# Hello world", 0, 20, 10, true);
    assert_eq!(row_texts(&revealed_heading), ["#", "Hello", "world"]);
}

#[test]
fn word_wrap_navigation_selection_and_find_highlight_consumed_spaces() {
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::style::Color;

    let text = "hello world";
    let page = layout(text, 0, 10, 10, false);
    let Action::Move(end) = key_action(
        KeyCode::End,
        &page,
        || text,
        Selection::at(0),
        "\n",
        KeyModifiers::NONE,
    ) else {
        panic!("End should move cursor");
    };
    assert_eq!(end, 5);
    assert_eq!(page.hit(8, 0, 0, 10), Some((0, 5)));
    let at_end = layout(text, 5, 10, 10, false);
    assert_eq!(at_end.caret, (0, 5));
    let Action::Move(next) = key_action(
        KeyCode::Right,
        &at_end,
        || text,
        Selection::at(5),
        "\n",
        KeyModifiers::NONE,
    ) else {
        panic!("Right should cross the consumed wrap space");
    };
    assert_eq!(next, 6);
    let on_second = layout(text, 6, 10, 10, false);
    assert_eq!(on_second.caret, (1, 0));
    let Action::Move(prev) = key_action(
        KeyCode::Left,
        &on_second,
        || text,
        Selection::at(6),
        "\n",
        KeyModifiers::NONE,
    ) else {
        panic!("Left should return before the consumed wrap space");
    };
    assert_eq!(prev, 5);
    assert_eq!(on_second.rows[1].hit(0), 6);

    // Selecting across the wrapped space highlights the break cell in blue.
    let selected = selected_layout(
        text,
        Selection {
            anchor: 0,
            cursor: text.len(),
            drag_reveal: None,
        },
        10,
        4,
        false,
    );
    let mut terminal = Terminal::new(TestBackend::new(10, 5)).unwrap();
    terminal
        .draw(|frame| {
            crate::render::body(
                frame,
                &selected,
                0,
                4,
                &crate::render::Footer::Status(""),
                &Default::default(),
            )
        })
        .unwrap();
    assert_eq!(terminal.backend().buffer()[(5, 0)].bg, Color::Blue);

    // Ctrl-F for " " highlights a consumed wrap space in blue when active and
    // yellow when inactive.
    let multi = "hello world foo";
    let rope = crop::Rope::from(multi);
    let mut find = crate::find::Find::default();
    find.open(&rope, Selection::at(0), None);
    let crate::find::FindOutcome::Jump(first) = find.paste(" ", &rope) else {
        panic!("expected first space match");
    };
    assert_eq!(first, 5..6);
    let page = crate::layout::layout(
        multi,
        Selection {
            anchor: first.start,
            cursor: first.end,
            drag_reveal: None,
        },
        find.highlights(),
        10,
        4,
        false,
        &mut Default::default(),
    );
    terminal
        .draw(|frame| {
            crate::render::body(
                frame,
                &page,
                0,
                4,
                &crate::render::Footer::Status(""),
                &Default::default(),
            )
        })
        .unwrap();
    assert_eq!(terminal.backend().buffer()[(5, 0)].bg, Color::Blue);
    assert_eq!(terminal.backend().buffer()[(5, 1)].bg, Color::Yellow);

    let crate::find::FindKey::Handled(crate::find::FindOutcome::Jump(second)) = find.handle_key(
        crossterm::event::KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &rope,
    ) else {
        panic!("expected second space match");
    };
    assert_eq!(second, 11..12);
    let page = crate::layout::layout(
        multi,
        Selection {
            anchor: second.start,
            cursor: second.end,
            drag_reveal: None,
        },
        find.highlights(),
        10,
        4,
        false,
        &mut Default::default(),
    );
    terminal
        .draw(|frame| {
            crate::render::body(
                frame,
                &page,
                0,
                4,
                &crate::render::Footer::Status(""),
                &Default::default(),
            )
        })
        .unwrap();
    assert_eq!(terminal.backend().buffer()[(5, 0)].bg, Color::Yellow);
    assert_eq!(terminal.backend().buffer()[(5, 1)].bg, Color::Blue);
}

#[test]
fn word_wrap_windowed_scrolling_matches_full_layout_on_wrapped_paragraphs() {
    let text = format!(
        "# Heading words\n\n{}123456789 abcdefghi\n\n{}",
        "The quick brown **fox** jumps over the lazy dog.\n".repeat(12),
        "hello\tworld supercalifragilistic end\n".repeat(8)
    );
    let view = crate::layout::View {
        width: 10,
        height: 5,
        kitty: true,
    };
    let index = crate::markdown::Preview::new(&text, &mut Default::default());
    let full = layout(&text, 0, view.width, view.height, true);
    let rope = crop::Rope::from(text.as_str());
    for i in (0..full.rows.len()).step_by(2) {
        let anchor = full.anchor(i);
        let window = view.window(&rope, &index, anchor.offset);
        let page = view.page(&window, &index, Selection::default(), Default::default());
        let top = page.resolve(anchor);
        assert_eq!(page.anchor(top), anchor);
        let visible = |p: &crate::layout::Page, start| {
            p.visible(start, view.height)
                .map(|(_, y, row)| {
                    (
                        y,
                        row.scale,
                        row.hit(0),
                        row.hit(u16::MAX),
                        row.break_highlight,
                        row.glyphs
                            .iter()
                            .map(|g| (g.offset, g.x, g.text.to_owned()))
                            .collect::<Vec<_>>(),
                    )
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(visible(&page, top), visible(&full, i), "row {i}");
    }
}

#[test]
fn word_wrap_backward_find_scrolls_consumed_space_match_into_view() {
    use crossterm::event::Event;
    use crossterm::event::KeyEvent;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::style::Color;

    let text = format!("hello world\n{}tail\n", "line\n".repeat(20));
    let mut editor = crate::Editor::new(
        vec![Tab::new("note.md".into(), Document::new(text.clone()))],
        false,
    );
    let now = Instant::now();
    // Move to EOF so the viewport scrolls far below row 0.
    editor.send(
        Event::Key(KeyEvent::new(KeyCode::End, KeyModifiers::CONTROL)),
        10,
        6,
        now,
    );
    // Open Find and search for " " which wraps backward to byte 5..6 on row 0.
    editor.send(
        Event::Key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL)),
        10,
        6,
        now,
    );
    editor.send(Event::Paste(" ".into()), 10, 6, now);
    assert_eq!(editor.tabs[0].selection.range(), 5..6);

    let tab = &mut editor.tabs[0];
    let view = crate::layout::View {
        width: 10,
        height: 5,
        kitty: false,
    };
    let index = tab.document.preview(&mut editor.syntax);
    let window = view.window(&tab.document.text, index, tab.selection.cursor);
    let page = view.page(
        &window,
        index,
        tab.selection,
        crate::active_highlights(&editor.find, tab),
    );
    let top = page.follow(page.resolve(tab.top), view.height);
    assert_eq!(top, 0);

    let mut terminal = Terminal::new(TestBackend::new(10, 6)).unwrap();
    let find_bar = crate::render::FindBar::new(&editor.find.view(), 10, 2);
    terminal
        .draw(|frame| {
            crate::render::body(
                frame,
                &page,
                top,
                view.height,
                &crate::render::Footer::Find(&find_bar),
                &Default::default(),
            )
        })
        .unwrap();
    assert_eq!(terminal.backend().buffer()[(5, 0)].bg, Color::Blue);

    // Short views that fit only one row still prioritize the active consumed
    // space match while Find owns the terminal cursor.
    assert_eq!(page.follow_match(1, 1), 0);
    let scaled_text = "# Hello world\nnext\n";
    let scaled_rope = crop::Rope::from(scaled_text);
    let mut scaled_find = crate::find::Find::default();
    scaled_find.open(&scaled_rope, Selection::at(scaled_text.len()), None);
    let crate::find::FindOutcome::Jump(space) = scaled_find.paste(" ", &scaled_rope) else {
        panic!("expected space in scaled heading");
    };
    let scaled_page = crate::layout::layout(
        scaled_text,
        Selection {
            anchor: space.start,
            cursor: space.end,
            drag_reveal: None,
        },
        scaled_find.highlights(),
        20,
        4,
        true,
        &mut Default::default(),
    );
    assert_eq!(scaled_page.follow_match(2, 4), 0);

    // Multi-row match that fits in the viewport scrolls all matched rows into
    // view even when the caret sits on a following row.
    let multi_text = "go\nhello world foo";
    let multi_rope = crop::Rope::from(multi_text);
    let mut multi_find = crate::find::Find::default();
    multi_find.open(&multi_rope, Selection::at(0), None);
    let crate::find::FindOutcome::Jump(span) = multi_find.paste(" world ", &multi_rope) else {
        panic!("expected ' world ' match");
    };
    let multi_page = crate::layout::layout(
        multi_text,
        Selection {
            anchor: span.start,
            cursor: span.end,
            drag_reveal: None,
        },
        multi_find.highlights(),
        10,
        2,
        false,
        &mut Default::default(),
    );
    assert_eq!(multi_page.follow_match(0, 2), 1);

    // Repeated table borders do not pull follow_match away from matched cell
    // text on a later wrapped row.
    let table_text = "|a|\n|---|\n|abcdefghijklneedle|";
    let table_rope = crop::Rope::from(table_text);
    let mut table_find = crate::find::Find::default();
    table_find.open(&table_rope, Selection::at(0), None);
    let crate::find::FindOutcome::Jump(needle) = table_find.paste("needle|", &table_rope) else {
        panic!("expected needle| match");
    };
    let table_page = crate::layout::layout(
        table_text,
        Selection {
            anchor: needle.start,
            cursor: needle.end,
            drag_reveal: None,
        },
        table_find.highlights(),
        9,
        2,
        false,
        &mut Default::default(),
    );
    let top = table_page.follow_match(0, 2);
    assert!(
        table_page
            .visible(top, 2)
            .any(|(_, _, row)| row.glyphs.iter().any(|g| g.text == "n" && g.selected)),
        "expected matched cell text to be visible from top={top}"
    );

    // Multi-column table match below the caret scrolls to show the matched
    // cell text rather than only a repeated pipe border on the caret's row.
    let multi_col = "|a|b|\n|---|---|\n|abcdefghijklneedle|x|";
    let multi_col_rope = crop::Rope::from(multi_col);
    let mut multi_col_find = crate::find::Find::default();
    multi_col_find.open(&multi_col_rope, Selection::at(0), None);
    let crate::find::FindOutcome::Jump(needle_col) =
        multi_col_find.paste("needle|", &multi_col_rope)
    else {
        panic!("expected needle| match in multi-column table");
    };
    let multi_col_page = crate::layout::layout(
        multi_col,
        Selection {
            anchor: needle_col.start,
            cursor: needle_col.end,
            drag_reveal: None,
        },
        multi_col_find.highlights(),
        12,
        2,
        false,
        &mut Default::default(),
    );
    let top = multi_col_page.follow_match(0, 2);
    assert!(
        multi_col_page
            .visible(top, 2)
            .any(|(_, _, row)| row.glyphs.iter().any(|g| g.text == "n" && g.selected)),
        "expected matched cell text to be visible from top={top}"
    );

    // Navigating inside the Find query in a 1-row body and then pressing Esc
    // restores caret visibility, while manual scrolling stays respected even
    // after opening an empty Find bar and pressing Esc.
    let mut short_editor = crate::Editor::new(
        vec![Tab::new("s.md".into(), Document::new("hello world".into()))],
        false,
    );
    short_editor.send(
        Event::Key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL)),
        10,
        2,
        now,
    );
    short_editor.send(Event::Paste(" ".into()), 10, 2, now);
    short_editor.send(
        Event::Key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE)),
        10,
        2,
        now,
    );
    assert!(!short_editor.follow);
    short_editor.send(
        Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
        10,
        2,
        now,
    );
    assert!(short_editor.follow);

    let scrolled_text = "line\n".repeat(12);
    let mut scrolled_editor = crate::Editor::new(
        vec![Tab::new("sc.md".into(), Document::new(scrolled_text))],
        false,
    );
    scrolled_editor.send(
        Event::Mouse(crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::ScrollDown,
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        }),
        20,
        6,
        now,
    );
    assert!(!scrolled_editor.follow);
    let scrolled_top = scrolled_editor.tabs[0].top;
    scrolled_editor.send(
        Event::Key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL)),
        20,
        6,
        now,
    );
    scrolled_editor.send(
        Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
        20,
        6,
        now,
    );
    assert!(!scrolled_editor.follow);
    assert_eq!(scrolled_editor.tabs[0].top, scrolled_top);
}

#[test]
fn clicking_after_scrolling_away_from_find_match_does_not_snap_view_back() {
    use crossterm::event::Event;
    use crossterm::event::KeyEvent;
    use crossterm::event::MouseButton;
    use crossterm::event::MouseEvent;
    use crossterm::event::MouseEventKind;

    let text = format!("alpha\n{}", "row\n".repeat(12));
    let mut editor = crate::Editor::new(
        vec![Tab::new("note.md".into(), Document::new(text.clone()))],
        false,
    );
    let now = Instant::now();
    // Match "alpha" on line 0, close Find (keeping last_match), scroll down 3
    // rows, then click the top visible row in a 5-row body (height 6 total).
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
fn word_wrap_handles_long_single_line_paragraphs() {
    let paragraph = "alpha beta gamma ".repeat(4000);
    let page = layout(&paragraph, paragraph.len(), 40, 20, false);
    assert!(page.rows.len() > 1000);
    for row in &page.rows {
        assert!(row.glyphs.iter().all(|g| g.x < 39));
        let line: String = row.glyphs.iter().map(|g| g.text).collect();
        for word in line.split_whitespace() {
            assert!(
                matches!(word, "alpha" | "beta" | "gamma"),
                "word was split unexpectedly: {word:?} in {line:?}"
            );
        }
    }
}

#[test]
fn shift_click_escape_sequences_and_link_editing() {
    use crossterm::Command;
    use crossterm::event::Event;
    use crossterm::event::MouseButton;
    use crossterm::event::MouseEvent;
    use crossterm::event::MouseEventKind;

    let mut enable = String::new();
    crate::EnableShiftClick.write_ansi(&mut enable).unwrap();
    assert_eq!(enable, "\x1b[>1s");

    let mut disable = String::new();
    crate::DisableShiftClick.write_ansi(&mut disable).unwrap();
    assert_eq!(disable, "\x1b[>0s");

    let text = "[target](#heading)\n\n# Heading\n";
    let mut editor = crate::Editor::new(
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
                modifiers: KeyModifiers::SHIFT,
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
    use crossterm::event::Event;
    use crossterm::event::KeyEvent;

    let mut editor = crate::Editor::new(
        vec![Tab::new(
            "note.md".into(),
            Document::new("**bold** text\r\nsecond".into()),
        )],
        false,
    );
    let now = Instant::now();

    // Ctrl-C with no selection does not quit and does not overwrite clipboard.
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
    let mut stdin_editor = crate::Editor::new(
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
fn ctrl_r_reloads_document_confirms_dirty_edits_and_refreshes_images() {
    use crossterm::event::Event;
    use crossterm::event::KeyEvent;

    let dir = tempfile::tempdir().unwrap();
    let note_path = dir.path().join("note.md");
    std::fs::write(&note_path, "first version\nsecond line").unwrap();

    let mut editor = crate::Editor::new(
        vec![Tab::new(
            note_path.clone(),
            Document::new("first version\nsecond line".into()),
        )],
        true,
    );
    editor.images = crate::images::ImageStore::synchronous();
    let now = Instant::now();

    // Create a 2x2 PNG referenced by the note and render/transmit it.
    let img_path = dir.path().join("dot.png");
    let red = image::RgbaImage::from_pixel(2, 2, image::Rgba([255, 0, 0, 255]));
    red.save(&img_path).unwrap();
    let first_display = editor.images.resolve(
        "dot.png",
        "dot",
        crate::markdown::ImageSizeHint::default(),
        crate::images::ImageMode::Block,
        Some(dir.path()),
        (40, 20),
        crate::images::CellSize::default(),
        true,
    );
    let crate::images::ImageDisplay::Ready(first_img) = first_display else {
        panic!("expected decoded image");
    };
    editor.images.mark_transmitted(first_img.id);

    // Move cursor to end, update file on disk to shorter CRLF content, and
    // reload cleanly with Ctrl-R.
    editor.send(
        Event::Key(KeyEvent::new(KeyCode::End, KeyModifiers::CONTROL)),
        40,
        10,
        now,
    );
    std::fs::write(&note_path, "short\r\nv2").unwrap();
    let green = image::RgbaImage::from_pixel(2, 2, image::Rgba([0, 255, 0, 255]));
    green.save(&img_path).unwrap();

    editor.send(
        Event::Key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL)),
        40,
        10,
        now,
    );
    assert_eq!(editor.tabs[0].document.source(), "short\r\nv2");
    assert_eq!(editor.tabs[0].newline, "\r\n");
    assert_eq!(editor.tabs[0].selection, Selection::at("short\r\nv2".len()));
    assert!(editor.status().contains("Reloaded"));
    assert_eq!(editor.images.take_pending_deletes(), vec![first_img.id]);

    // The refreshed image store decodes fresh pixels with a new Kitty ID.
    let second_display = editor.images.resolve(
        "dot.png",
        "dot",
        crate::markdown::ImageSizeHint::default(),
        crate::images::ImageMode::Block,
        Some(dir.path()),
        (40, 20),
        crate::images::CellSize::default(),
        true,
    );
    let crate::images::ImageDisplay::Ready(second_img) = second_display else {
        panic!("expected refreshed image");
    };
    assert_ne!(second_img.id, first_img.id);
    let (_, _, rgba, transmitted) = editor.images.image_data(second_img.id).unwrap();
    assert!(!transmitted);
    assert_eq!(&rgba[0..4], &[0, 255, 0, 255]);

    // Dirty edits require a second Ctrl-R to confirm discarding changes.
    editor.send(
        Event::Key(KeyEvent::new(KeyCode::Char('!'), KeyModifiers::NONE)),
        40,
        10,
        now,
    );
    assert!(editor.tabs[0].document.dirty());
    editor.send(
        Event::Key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL)),
        40,
        10,
        now,
    );
    assert!(editor.status().contains("Press Ctrl-R again"));
    assert_eq!(editor.tabs[0].document.source(), "short\r\nv2!");

    // Confirm reload with a second Ctrl-R.
    editor.send(
        Event::Key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL)),
        40,
        10,
        now,
    );
    assert!(!editor.tabs[0].document.dirty());
    assert_eq!(editor.tabs[0].document.source(), "short\r\nv2");

    // Reloading a missing file reports an error and keeps the buffer intact.
    std::fs::remove_file(&note_path).unwrap();
    editor.send(
        Event::Key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL)),
        40,
        10,
        now,
    );
    assert!(editor.status().contains("Reload failed"));
    assert_eq!(editor.tabs[0].document.source(), "short\r\nv2");

    // Reloading a [stdin] tab refreshes images without losing text.
    let mut stdin_editor = crate::Editor::new(
        vec![Tab::from_stdin(Document::from_stdin("piped".into()))],
        true,
    );
    stdin_editor.send(
        Event::Key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL)),
        40,
        10,
        now,
    );
    assert_eq!(stdin_editor.tabs[0].document.source(), "piped");
    assert!(stdin_editor.status().contains("Refreshed images"));
}

#[test]
fn details_blocks_collapse_expand_nest_and_support_click_keyboard_and_find() {
    use crossterm::event::Event;
    use crossterm::event::KeyEvent;
    use crossterm::event::MouseButton;
    use crossterm::event::MouseEvent;
    use crossterm::event::MouseEventKind;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    let text = concat!(
        "intro [jump](#secret)\n",
        "<details>\n\n",
        "<summary> Functionality </summary>\n\n",
        "## Secret\n\n",
        "Hidden **body** text\n\n",
        "<details>\n",
        "<summary>Nested</summary>\n",
        "Inner line\n",
        "</details>\n\n",
        "</details>\n",
        "<details open>\n",
        "Default open body\n",
        "</details>\n\n",
        "```html\n",
        "<details><summary>Code</summary></details>\n",
        "```\n",
        "<!-- <details><summary>Hidden</summary></details> -->\n",
        "after\n"
    );

    let mut editor = crate::Editor::new(
        vec![Tab::new("doc.md".into(), Document::new(text.into()))],
        false,
    );
    let now = Instant::now();

    let render_lines = |editor: &mut crate::Editor, width: u16, height: u16| -> Vec<String> {
        let tab = &editor.tabs[0];
        let index = tab.document.preview(&mut editor.syntax);
        let view = crate::layout::View {
            width,
            height,
            kitty: false,
        };
        let window = view.window_with_state(
            &tab.document.text,
            index,
            tab.selection.cursor,
            None,
            &tab.details_open,
        );
        let details_ctx = crate::layout::DetailsContext {
            open: &tab.details_open,
            revealed: tab.revealed_details,
        };
        let page = view.page_with_state(
            &window,
            index,
            tab.selection,
            crate::active_highlights(&editor.find, tab),
            None,
            Some(&details_ctx),
        );
        let top = page.follow(page.resolve(tab.top), height);
        let mut terminal = Terminal::new(TestBackend::new(width, height + 1)).unwrap();
        terminal
            .draw(|frame| {
                crate::render::body(
                    frame,
                    &page,
                    top,
                    height,
                    &crate::render::Footer::Status(""),
                    &Default::default(),
                )
            })
            .unwrap();
        let buf = terminal.backend().buffer();
        (0..height)
            .map(|y| {
                (0..width)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .collect()
    };

    // Initial render: first details block is collapsed with right-pointing
    // twisty; second (<details open>) is expanded with default "Details" label
    // and dim closing marker; fenced code <details> stays raw.
    let initial = render_lines(&mut editor, 60, 12);
    assert_eq!(initial[0], "intro jump");
    assert_eq!(initial[1], "\u{25B8} Functionality");
    assert_eq!(initial[2], "\u{25BE} Details");
    assert_eq!(initial[3], "Default open body");
    assert_eq!(initial[4], "└───");
    assert_eq!(initial[5], "");
    assert_eq!(initial[6], "```html");
    assert_eq!(initial[7], "<details><summary>Code</summary></details>");
    assert_eq!(initial[8], "```");
    assert_eq!(
        initial[9],
        "<!-- <details><summary>Hidden</summary></details> -->"
    );
    assert_eq!(initial[10], "after");
    assert!(!editor.tabs[0].document.dirty());

    // Clicking the collapsed twisty row expands it without modifying the file.
    for kind in [
        MouseEventKind::Down(MouseButton::Left),
        MouseEventKind::Up(MouseButton::Left),
    ] {
        editor.send(
            Event::Mouse(MouseEvent {
                kind,
                column: 0,
                row: 1,
                modifiers: KeyModifiers::NONE,
            }),
            50,
            13,
            now,
        );
    }
    assert!(!editor.tabs[0].document.dirty());
    let expanded = render_lines(&mut editor, 50, 14);
    assert_eq!(expanded[1], "\u{25BE} Functionality");
    assert!(expanded.iter().any(|l| l == "Hidden body text"));
    // Nested details starts collapsed inside the expanded outer block.
    assert!(expanded.iter().any(|l| l == "\u{25B8} Nested"));

    // Keyboard Enter on the expanded twisty header collapses it back.
    editor.send(
        Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        50,
        13,
        now,
    );
    let recollapsed = render_lines(&mut editor, 50, 12);
    assert_eq!(recollapsed[1], "\u{25B8} Functionality");
    assert_eq!(recollapsed[2], "\u{25BE} Details");

    // Keyboard Space expands it again, and Right reveals raw tags for editing.
    editor.send(
        Event::Key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE)),
        50,
        13,
        now,
    );
    let reopened = render_lines(&mut editor, 50, 14);
    assert_eq!(reopened[1], "\u{25BE} Functionality");

    editor.send(
        Event::Key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE)),
        50,
        13,
        now,
    );
    let revealed = render_lines(&mut editor, 50, 14);
    assert_eq!(revealed[1], "<details>");
    assert_eq!(revealed[3], "<summary> Functionality </summary>");

    // Collapse outer again, then search for "Inner line" with Ctrl-F: Find
    // automatically expands both outer and nested details blocks.
    editor.tabs[0].details_open.clear();
    editor.tabs[0].revealed_details = None;
    editor.tabs[0].selection = Selection::at(0);
    editor.send(
        Event::Key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL)),
        50,
        13,
        now,
    );
    editor.send(Event::Paste("Inner line".into()), 50, 13, now);
    editor.send(
        Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
        50,
        13,
        now,
    );
    let after_find = render_lines(&mut editor, 50, 16);
    assert!(after_find.iter().any(|l| l == "Inner line"));

    // Collapse outer again, then click the #secret link: anchor navigation
    // expands the enclosing details block automatically.
    editor.tabs[0].details_open.clear();
    editor.tabs[0].selection = Selection::at(0);
    editor.tabs[0].top = Default::default();
    for kind in [
        MouseEventKind::Down(MouseButton::Left),
        MouseEventKind::Up(MouseButton::Left),
    ] {
        editor.send(
            Event::Mouse(MouseEvent {
                kind,
                column: 8,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
            50,
            13,
            now,
        );
    }
    let after_link = render_lines(&mut editor, 50, 14);
    assert!(after_link.iter().any(|l| l.contains("Secret")));

    // Editing before an expanded details block shifts its tracked offset so
    // it stays open.
    editor.tabs[0].selection = Selection::at(0);
    editor.send(
        Event::Key(KeyEvent::new(KeyCode::Char('X'), KeyModifiers::NONE)),
        50,
        13,
        now,
    );
    let after_prefix_edit = render_lines(&mut editor, 50, 14);
    assert_eq!(after_prefix_edit[1], "\u{25BE} Functionality");

    // Shift-click on a collapsed details twisty expands and reveals raw tags
    // for editing, and clicking the dim closing bar reveals `</details>`.
    let simple = "<details>\n<summary>Info</summary>\nBody\n</details>\n";
    let mut simple_ed = crate::Editor::new(
        vec![Tab::new("s.md".into(), Document::new(simple.into()))],
        false,
    );
    for kind in [
        MouseEventKind::Down(MouseButton::Left),
        MouseEventKind::Up(MouseButton::Left),
    ] {
        simple_ed.send(
            Event::Mouse(MouseEvent {
                kind,
                column: 0,
                row: 0,
                modifiers: KeyModifiers::SHIFT,
            }),
            40,
            10,
            now,
        );
    }
    let shift_revealed = render_lines(&mut simple_ed, 40, 8);
    assert_eq!(shift_revealed[0], "<details>");
    assert_eq!(shift_revealed[1], "<summary>Info</summary>");
    assert_eq!(shift_revealed[2], "Body");
    assert_eq!(shift_revealed[3], "└───");

    for kind in [
        MouseEventKind::Down(MouseButton::Left),
        MouseEventKind::Up(MouseButton::Left),
    ] {
        simple_ed.send(
            Event::Mouse(MouseEvent {
                kind,
                column: 0,
                row: 3,
                modifiers: KeyModifiers::NONE,
            }),
            40,
            10,
            now,
        );
    }
    let footer_revealed = render_lines(&mut simple_ed, 40, 8);
    assert_eq!(footer_revealed[0], "\u{25BE} Info");
    assert_eq!(footer_revealed[1], "Body");
    assert_eq!(footer_revealed[2], "</details>");
}

#[test]
fn large_collapsed_details_block_fills_viewport_after_closing_tag() {
    let body = "hidden line\n".repeat(120);
    let text = format!(
        "top\n<details>\n<summary>Big</summary>\n{body}</details>\nvisible after\nfinal line\n"
    );
    let rope = crop::Rope::from(text.as_str());
    let index = crate::markdown::Preview::new(&text, &mut Default::default());
    let view = crate::layout::View {
        width: 40,
        height: 6,
        kitty: false,
    };
    let open = std::collections::HashMap::new();
    let window = view.window_with_state(&rope, &index, 0, None, &open);
    let ctx = crate::layout::DetailsContext {
        open: &open,
        revealed: None,
    };
    let page = view.page_with_state(
        &window,
        &index,
        Selection::at(0),
        Default::default(),
        None,
        Some(&ctx),
    );
    assert_eq!(page.rows.len(), 5);
    assert!(matches!(
        page.rows[1].details_row,
        Some(crate::layout::DetailsRow::Header { open: false, .. })
    ));
    let after_row: String = page.rows[2].glyphs.iter().map(|g| g.text).collect();
    assert_eq!(after_row, "visible after");
}

#[test]
fn reload_normalizes_multibyte_cursor_and_scroll_offsets() {
    use crossterm::event::Event;
    use crossterm::event::KeyEvent;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("utf8.md");
    let initial = "012345678901234567890123456789\nsecond\nthird\n";
    std::fs::write(&path, initial).unwrap();

    let mut editor = crate::Editor::new(
        vec![Tab::new(path.clone(), Document::new(initial.into()))],
        false,
    );
    let now = Instant::now();
    // Place both cursor and scroll offset on byte offsets that will land
    // inside 4-byte UTF-8 emoji characters after reloading.
    editor.tabs[0].selection = Selection::at(22);
    editor.tabs[0].top = crate::layout::Anchor::at_offset(22);
    editor.follow = false;
    editor.scrolled = true;

    let replaced = format!("abc\n{}", "😀".repeat(15));
    std::fs::write(&path, &replaced).unwrap();

    editor.send(
        Event::Key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL)),
        30,
        6,
        now,
    );
    assert_eq!(editor.tabs[0].document.source(), replaced);
    assert!(replaced.is_char_boundary(editor.tabs[0].selection.cursor));
    assert!(replaced.is_char_boundary(editor.tabs[0].top.offset));

    // A subsequent layout/dispatch step must not panic on the reloaded offsets.
    editor.send(
        Event::Key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE)),
        30,
        6,
        now,
    );

    // Reloading an unchanged wrapped paragraph preserves the scrolled row.
    let wrapped = "word ".repeat(80);
    std::fs::write(&path, &wrapped).unwrap();
    let mut wrap_ed = crate::Editor::new(vec![Tab::new(path, Document::new(wrapped))], false);
    for _ in 0..3 {
        wrap_ed.send(
            Event::Mouse(crossterm::event::MouseEvent {
                kind: crossterm::event::MouseEventKind::ScrollDown,
                column: 0,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
            20,
            6,
            now,
        );
    }
    let before_top = wrap_ed.tabs[0].top;
    assert_ne!(before_top, crate::layout::Anchor::at_offset(0));
    wrap_ed.send(
        Event::Key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL)),
        20,
        6,
        now,
    );
    assert_eq!(wrap_ed.tabs[0].top, before_top);
}

#[test]
fn right_and_left_arrows_cross_collapsed_details_blocks() {
    use crossterm::event::Event;
    use crossterm::event::KeyEvent;

    let text = "a\n<details>\n<summary>Fold</summary>\nhidden\n</details>\nafter";
    let mut editor = crate::Editor::new(
        vec![Tab::new("fold.md".into(), Document::new(text.into()))],
        false,
    );
    let now = Instant::now();
    let details_start = text.find("<details>").unwrap();
    let after_start = text.find("after").unwrap();

    editor.tabs[0].selection = Selection::at(details_start);
    // First Right jumps to the trailing boundary of the collapsed block;
    // second Right advances onto the next line ("after").
    editor.send(
        Event::Key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE)),
        40,
        10,
        now,
    );
    assert_eq!(editor.tabs[0].selection.cursor, after_start - 1);
    editor.send(
        Event::Key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE)),
        40,
        10,
        now,
    );
    assert_eq!(editor.tabs[0].selection.cursor, after_start);

    // Moving Left twice crosses back to the start of the collapsed block, and
    // a third Left crosses back onto the previous line ("a").
    editor.send(
        Event::Key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE)),
        40,
        10,
        now,
    );
    assert_eq!(editor.tabs[0].selection.cursor, after_start - 1);
    editor.send(
        Event::Key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE)),
        40,
        10,
        now,
    );
    assert_eq!(editor.tabs[0].selection.cursor, details_start);
    editor.send(
        Event::Key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE)),
        40,
        10,
        now,
    );
    assert_eq!(editor.tabs[0].selection.cursor, details_start - 1);
}

#[test]
fn undo_and_redo_rebase_details_open_state() {
    use crossterm::event::Event;
    use crossterm::event::KeyEvent;
    use crossterm::event::MouseButton;
    use crossterm::event::MouseEvent;
    use crossterm::event::MouseEventKind;

    let text = "top\n<details>\n<summary>First</summary>\nBody\n</details>\n";
    let mut editor = crate::Editor::new(
        vec![Tab::new("undo.md".into(), Document::new(text.into()))],
        false,
    );
    let now = Instant::now();
    let original_start = text.find("<details>").unwrap();

    // Click to open the details block.
    for kind in [
        MouseEventKind::Down(MouseButton::Left),
        MouseEventKind::Up(MouseButton::Left),
    ] {
        editor.send(
            Event::Mouse(MouseEvent {
                kind,
                column: 0,
                row: 1,
                modifiers: KeyModifiers::NONE,
            }),
            40,
            10,
            now,
        );
    }
    assert_eq!(
        editor.tabs[0].details_open.get(&original_start),
        Some(&true)
    );

    // Type coalesced text before the details block; override shifts forward.
    editor.tabs[0].selection = Selection::at(0);
    for ch in ['a', 'b', 'c'] {
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE)),
            40,
            10,
            now,
        );
    }
    assert_eq!(
        editor.tabs[0].details_open.get(&(original_start + 3)),
        Some(&true)
    );
    assert!(!editor.tabs[0].details_open.contains_key(&original_start));

    // Undo rebases the override back to original_start so the block stays open.
    editor.send(
        Event::Key(KeyEvent::new(KeyCode::Char('z'), KeyModifiers::CONTROL)),
        40,
        10,
        now,
    );
    assert_eq!(
        editor.tabs[0].details_open.get(&original_start),
        Some(&true)
    );
    assert!(
        !editor.tabs[0]
            .details_open
            .contains_key(&(original_start + 3))
    );

    // Redo rebases the override forward again.
    editor.send(
        Event::Key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL)),
        40,
        10,
        now,
    );
    assert_eq!(
        editor.tabs[0].details_open.get(&(original_start + 3)),
        Some(&true)
    );
    assert!(!editor.tabs[0].details_open.contains_key(&original_start));
}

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
    let mut editor = crate::Editor::new(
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

    let step = |editor: &mut crate::Editor| {
        let mut drawn_top = 0usize;
        let quit = crate::step_editor(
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

    // Drag onto status bar (row 5) -> immediately scrolls down 1 row and arms
    // auto-scroll timer.
    step(&mut editor);
    assert_eq!(editor.tabs[0].top.offset, line_len);
    assert_eq!(editor.tabs[0].selection.anchor, anchor);
    assert_eq!(editor.tabs[0].selection.cursor, 5 * line_len + 4);
    assert!(editor.drag_scroll_deadline().is_some());

    // Hold mouse still on the status bar: timer ticks scroll all the way to EOF
    // across sliding layout windows and then disarm.
    let mut ticks = 0usize;
    while editor.drag_scroll_deadline().is_some() {
        step(&mut editor);
        ticks += 1;
        assert!(ticks < 100, "drag scroll down did not reach EOF");
    }
    assert_eq!(editor.tabs[0].selection.anchor, anchor);
    assert_eq!(editor.tabs[0].selection.cursor, text.len());
    assert!(editor.tabs[0].top.offset > 50 * line_len);

    // Drag up to row 0 (top of screen without tab bar): first entry targets row
    // 0 without jumping immediately, then hold ticks scroll back to BOF.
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

    // Continue holding until reaching BOF; at BOF row 0 stays at column 3 and
    // timer disarms.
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
    let mut editor = crate::Editor::new(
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

    let step = |editor: &mut crate::Editor| {
        let quit = crate::step_editor(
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

    // Hold on the tab bar until BOF: dragging above the body selects all the
    // way to offset 0 and disarms the timer.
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
    let mut editor =
        crate::Editor::new(vec![Tab::new("note.md".into(), Document::new(text))], false);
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
    let mut editor =
        crate::Editor::new(vec![Tab::new("note.md".into(), Document::new(text))], false);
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

    // Moving horizontally along the status bar before DRAG_SCROLL_INTERVAL does
    // not scroll faster, but updates the selected column on the bottom row.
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

    // Once DRAG_SCROLL_INTERVAL elapses, another Drag on the status bar steps
    // down 1 more row.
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
    // queued release must be processed instead of firing another scroll tick.
    let clock = Cell::new(t_next + Duration::from_secs(1));
    let events = RefCell::new(VecDeque::from([Event::Mouse(MouseEvent {
        kind: MouseEventKind::Up(MouseButton::Left),
        column: 6,
        row: 5,
        modifiers: KeyModifiers::NONE,
    })]));
    let quit = crate::step_editor(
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
    let mut editor = crate::Editor::new(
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
    // Drag onto status bar across enough intervals to scroll past the scale-3
    // heading to EOF.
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
fn task_lists_render_checkboxes_and_toggle_on_click_and_space() {
    use crossterm::event::Event;
    use crossterm::event::KeyEvent;
    use crossterm::event::MouseButton;
    use crossterm::event::MouseEvent;
    use crossterm::event::MouseEventKind;

    let text = "- [ ] Todo\n- [x] Done\n";
    let mut editor = crate::Editor::new(
        vec![Tab::new("tasks.md".into(), Document::new(text.into()))],
        false,
    );
    let view = crate::layout::View {
        width: 40,
        height: 6,
        kitty: false,
    };
    let rendered_line = |editor: &mut crate::Editor, row_idx: usize| -> String {
        let tab = &mut editor.tabs[0];
        let index = tab.document.preview(&mut editor.syntax);
        let window = view.window(&tab.document.text, index, tab.selection.cursor);
        let page = view.page(&window, index, tab.selection, Default::default());
        page.rows[row_idx]
            .glyphs
            .iter()
            .map(|g| g.text)
            .collect::<String>()
    };
    assert_eq!(rendered_line(&mut editor, 0), "- \u{2610} Todo");
    assert_eq!(rendered_line(&mut editor, 1), "\u{2022} \u{2611} Done");

    // Click column 2 on row 0 (the checkbox) to toggle it on.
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
                modifiers: KeyModifiers::NONE,
            }),
            40,
            7,
            now,
        );
    }
    assert_eq!(editor.tabs[0].document.source(), "- [x] Todo\n- [x] Done\n");
    assert_eq!(rendered_line(&mut editor, 0), "\u{2022} \u{2611} Todo");

    // Pressing Space while cursor sits on the checkbox toggles it back off.
    editor.send(
        Event::Key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE)),
        40,
        7,
        now,
    );
    assert_eq!(editor.tabs[0].document.source(), "- [ ] Todo\n- [x] Done\n");
    assert_eq!(rendered_line(&mut editor, 0), "\u{2022} \u{2610} Todo");

    // Ctrl-Z undoes the toggle.
    editor.send(
        Event::Key(KeyEvent::new(KeyCode::Char('z'), KeyModifiers::CONTROL)),
        40,
        7,
        now,
    );
    assert_eq!(editor.tabs[0].document.source(), "- [x] Todo\n- [x] Done\n");

    // Shift-click on the checkbox reveals the raw syntax for editing.
    let later = now + Duration::from_secs(1);
    for kind in [
        MouseEventKind::Down(MouseButton::Left),
        MouseEventKind::Up(MouseButton::Left),
    ] {
        editor.send(
            Event::Mouse(MouseEvent {
                kind,
                column: 2,
                row: 0,
                modifiers: KeyModifiers::SHIFT,
            }),
            40,
            7,
            later,
        );
    }
    assert_eq!(rendered_line(&mut editor, 0), "\u{2022} [x] Todo");
}

#[test]
fn blockquotes_callouts_rules_and_nested_bullets_render_and_reveal() {
    use ratatui::style::Color;

    // Nested unordered bullets use distinct glyphs by depth and reveal when
    // editing.
    let bullets = "- top\n  * nested\n    + deep\n";
    let end = bullets.len();
    assert_eq!(
        preview(bullets, end),
        "\u{2022} top\n  \u{25E6} nested\n    \u{25AA} deep\n"
    );
    assert_eq!(
        preview(bullets, 0),
        "- top\n  \u{25E6} nested\n    \u{25AA} deep\n"
    );

    // Blockquotes and nested blockquotes replace leading > with vertical bars.
    let quotes = "> outer\n> > inner\n> > line 2\n";
    assert_eq!(
        preview(quotes, quotes.len()),
        "\u{2502} outer\n\u{2502} \u{2502} inner\n\u{2502} \u{2502} line 2\n"
    );
    assert_eq!(
        preview(quotes, 0),
        "> outer\n\u{2502} \u{2502} inner\n\u{2502} \u{2502} line 2\n"
    );

    // GFM callouts style the bar and bold tag, hiding [! and ] while cursor is
    // away.
    for (tag, expected_color) in [
        ("NOTE", Color::Blue),
        ("TIP", Color::Green),
        ("IMPORTANT", Color::Magenta),
        ("WARNING", Color::Yellow),
        ("CAUTION", Color::Red),
    ] {
        let doc = format!("> [!{tag}]\n> Body text\n");
        let page = layout(&doc, doc.len(), 40, 10, false);
        let row0: String = page.rows[0].glyphs.iter().map(|g| g.text).collect();
        let row1: String = page.rows[1].glyphs.iter().map(|g| g.text).collect();
        assert_eq!(row0, format!("\u{2502} {tag}"));
        assert_eq!(row1, "\u{2502} Body text");
        assert_eq!(page.rows[0].glyphs[0].foreground, expected_color);
        assert_eq!(page.rows[1].glyphs[0].foreground, expected_color);
        assert_eq!(page.rows[0].glyphs[2].foreground, expected_color);
        assert!(page.rows[0].glyphs[2].modifiers.contains(Modifier::BOLD));

        // Moving cursor inside the tag reveals raw [!TAG].
        let inside = doc.find("[!").unwrap() + 2;
        let revealed = layout(&doc, inside, 40, 10, false);
        let raw_row0: String = revealed.rows[0].glyphs.iter().map(|g| g.text).collect();
        assert_eq!(raw_row0, format!("\u{2502} [!{tag}]"));
    }

    // Horizontal rules fill the available row width and reveal raw dashes on
    // cursor entry.
    let rule_doc = "above\n\n---\n\nbelow";
    let page = layout(rule_doc, 0, 12, 10, false);
    let rule_row: String = page.rows[2].glyphs.iter().map(|g| g.text).collect();
    assert_eq!(rule_row, "\u{2500}".repeat(11));
    assert_eq!(page.rows[2].glyphs[0].foreground, Color::DarkGray);
    let on_rule = rule_doc.find("---").unwrap();
    let revealed_rule = layout(rule_doc, on_rule, 12, 10, false);
    let raw_rule: String = revealed_rule.rows[2]
        .glyphs
        .iter()
        .map(|g| g.text)
        .collect();
    assert_eq!(raw_rule, "---");
}

#[test]
fn links_hide_syntax_until_edited_and_preview_target_in_status_bar() {
    let text = "See [docs](https://example.org), [**bold**][r], <https://a.test>, [](keep), and \
                [a `]` b](x.md).\n\n[r]: ref.md\n";
    // Cursor at end hides link syntax except empty-label links.
    assert_eq!(
        preview(text, text.len()),
        "See docs, bold, https://a.test, [](keep), and a ] b.\n\n[r]: ref.md\n"
    );

    // Cursor inside the inline link reveals its raw syntax while staying
    // underlined.
    let inside = text.find("docs").unwrap();
    let page = layout(text, inside, 120, 10, false);
    let line0: String = page.rows[0].glyphs.iter().map(|g| g.text).collect();
    assert!(line0.starts_with("See [docs](https://example.org), bold,"));
    assert_eq!(
        page.link_at_cursor(inside),
        Some(&Target::Url("https://example.org".into()))
    );

    let editor = crate::Editor::new(
        vec![Tab::new("note.md".into(), Document::new(text.into()))],
        false,
    );
    let status = editor.status_for(page.link_at_cursor(inside));
    assert!(
        status.contains("-> https://example.org"),
        "status: {status}"
    );
    let default_status = editor.status_for(page.link_at_cursor(0));
    assert!(!default_status.contains("-> "), "status: {default_status}");
}

#[test]
fn yaml_frontmatter_collapses_expands_highlights_and_stays_at_document_start() {
    use crossterm::event::Event;
    use crossterm::event::KeyEvent;
    use ratatui::style::Color;

    let text = "---\ntitle: Hello\ntags: [rust]\n---\n\n# Heading\n\nBody\n";
    let mut editor = crate::Editor::new(
        vec![Tab::new("post.md".into(), Document::new(text.into()))],
        false,
    );
    let view = crate::layout::View {
        width: 40,
        height: 10,
        kitty: false,
    };
    let render = |editor: &mut crate::Editor| -> Vec<String> {
        let tab = &mut editor.tabs[0];
        let index = tab.document.preview(&mut editor.syntax);
        let window = view.window_with_state(
            &tab.document.text,
            index,
            tab.selection.cursor,
            tab.stable_image_preview.as_ref(),
            &tab.details_open,
        );
        let details_ctx = crate::layout::DetailsContext {
            open: &tab.details_open,
            revealed: tab.revealed_details,
        };
        let page = view.page_with_state(
            &window,
            index,
            tab.selection,
            Default::default(),
            None,
            Some(&details_ctx),
        );
        let backend = ratatui::backend::TestBackend::new(40, 10);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        let bar = crate::render::TabBar::default();
        let status = editor.status();
        terminal
            .draw(|f| {
                crate::render::body(
                    f,
                    &page,
                    0,
                    9,
                    &crate::render::Footer::Status(&status),
                    &bar,
                )
            })
            .unwrap();
        let buf = terminal.backend().buffer();
        (0..9)
            .map(|y| {
                (0..40)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .collect()
    };

    // Frontmatter starts collapsed with a twisty header.
    let collapsed = render(&mut editor);
    assert_eq!(collapsed[0], "\u{25B8} Frontmatter");
    assert_eq!(collapsed[1], "");
    assert_eq!(collapsed[2], "Heading");

    // Pressing Enter on the collapsed header expands it without editing the
    // file.
    let now = Instant::now();
    editor.send(
        Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        40,
        10,
        now,
    );
    assert!(!editor.tabs[0].document.dirty());
    let expanded = render(&mut editor);
    assert_eq!(expanded[0], "\u{25BE} Frontmatter");
    assert_eq!(expanded[1], "title: Hello");
    assert_eq!(expanded[2], "tags: [rust]");
    assert_eq!(expanded[3], "└───");
    assert_eq!(expanded[5], "Heading");

    // YAML keys/values inside frontmatter receive syntax highlighting.
    let md =
        crate::markdown::parse(text, &mut Default::default()).formats(text, 0..text.len(), 0, None);
    let title_pos = text.find("title").unwrap();
    assert_ne!(md.formats[title_pos].foreground, Color::Reset);

    // Mid-document horizontal rules are never misparsed as frontmatter even on
    // local edits.
    let mid = "intro\n\n---\n\nmiddle\n\n---\n\nend";
    let mut doc = Document::new(mid.into());
    let mut syntax = Default::default();
    let _ = doc.preview(&mut syntax);
    let edit_at = mid.find("middle").unwrap();
    doc.replace(Selection::at(edit_at), edit_at..edit_at, "x", None);
    let idx = doc.preview(&mut syntax);
    assert!(idx.details_blocks().is_empty());
}

#[test]
fn ctrl_x_cuts_selection_and_ctrl_h_replaces_single_and_all() {
    use crossterm::event::Event;
    use crossterm::event::KeyEvent;

    let mut editor = crate::Editor::new(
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

    // Open Find and Replace with Ctrl-H, search "alpha", Tab to Replace, enter
    // "aa".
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

    // Enter replaces the active match and advances past it (no infinite loop
    // even though "ALPHA!" contains "alpha" case-insensitively).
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
fn formatting_shortcuts_toggle_inline_styles_links_and_headings() {
    use crossterm::event::Event;
    use crossterm::event::KeyEvent;

    let mut editor = crate::Editor::new(
        vec![Tab::new(
            "fmt.md".into(),
            Document::new("hello world".into()),
        )],
        false,
    );
    let now = Instant::now();

    // Select "hello" and toggle bold with Ctrl-B, then italic inside bold with
    // Ctrl-I, then unwrap italic and bold.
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

    // Ctrl-E wraps selection in inline code, and with empty cursor inserts and
    // removes ``.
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
fn smart_enter_and_tab_continue_exit_and_indent_lists_and_quotes() {
    use crossterm::event::Event;
    use crossterm::event::KeyEvent;

    let now = Instant::now();
    let press = |editor: &mut crate::Editor, code: KeyCode, mods: KeyModifiers| {
        editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
    };

    // Unordered list continues on Enter and exits on a second Enter.
    let mut editor = crate::Editor::new(
        vec![Tab::new("list.md".into(), Document::new("- first".into()))],
        false,
    );
    editor.tabs[0].selection = Selection::at(7);
    press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(editor.tabs[0].document.source(), "- first\n- ");
    assert_eq!(editor.tabs[0].selection, Selection::at(10));
    press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(editor.tabs[0].document.source(), "- first\n");
    assert_eq!(editor.tabs[0].selection, Selection::at(8));

    // Task list continues with an unchecked marker even after a checked item.
    let mut editor = crate::Editor::new(
        vec![Tab::new(
            "tasks.md".into(),
            Document::new("- [x] done".into()),
        )],
        false,
    );
    editor.tabs[0].selection = Selection::at(10);
    press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(editor.tabs[0].document.source(), "- [x] done\n- [ ] ");

    // Ordered list increments the number automatically.
    let mut editor = crate::Editor::new(
        vec![Tab::new("num.md".into(), Document::new("1. one".into()))],
        false,
    );
    editor.tabs[0].selection = Selection::at(6);
    press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(editor.tabs[0].document.source(), "1. one\n2. ");

    // Blockquote continues and exits on empty quote line.
    let mut editor = crate::Editor::new(
        vec![Tab::new("q.md".into(), Document::new("> quote".into()))],
        false,
    );
    editor.tabs[0].selection = Selection::at(7);
    press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(editor.tabs[0].document.source(), "> quote\n> ");
    press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(editor.tabs[0].document.source(), "> quote\n");

    // Tab indents list items by two spaces and BackTab outdents them.
    let mut editor = crate::Editor::new(
        vec![Tab::new(
            "indent.md".into(),
            Document::new("- one\n- two".into()),
        )],
        false,
    );
    editor.tabs[0].selection = Selection {
        anchor: 2,
        cursor: 9,
        drag_reveal: None,
    };
    press(&mut editor, KeyCode::Tab, KeyModifiers::NONE);
    assert_eq!(editor.tabs[0].document.source(), "  - one\n  - two");
    press(&mut editor, KeyCode::BackTab, KeyModifiers::SHIFT);
    assert_eq!(editor.tabs[0].document.source(), "- one\n- two");

    // Inside a fenced code block, Enter does not add list prefixes.
    let code = "```\n- item";
    let mut editor = crate::Editor::new(
        vec![Tab::new("code.md".into(), Document::new(code.into()))],
        false,
    );
    editor.tabs[0].selection = Selection::at(code.len());
    press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(editor.tabs[0].document.source(), "```\n- item\n");
}

#[test]
fn in_editor_new_tab_open_file_tab_completion_and_save_as() {
    use crossterm::event::Event;
    use crossterm::event::KeyEvent;

    let dir = tempfile::tempdir().unwrap();
    let first = dir.path().join("alpha.md");
    let second = dir.path().join("alpine.md");
    let existing = dir.path().join("taken.md");
    std::fs::write(&first, "first body").unwrap();
    std::fs::write(&second, "second body").unwrap();
    std::fs::write(&existing, "existing body").unwrap();

    let mut editor = crate::Editor::new(
        vec![Tab::new(first.clone(), Document::new("first body".into()))],
        false,
    );
    let now = Instant::now();
    let press = |editor: &mut crate::Editor, code: KeyCode, mods: KeyModifiers| {
        editor.send(Event::Key(KeyEvent::new(code, mods)), 80, 10, now);
    };

    // Ctrl-T creates a clean untitled tab.
    press(&mut editor, KeyCode::Char('t'), KeyModifiers::CONTROL);
    assert_eq!(editor.tabs.len(), 2);
    assert_eq!(editor.active, 1);
    assert_eq!(editor.tabs[1].label(), "untitled.md");
    assert!(!editor.tabs[1].document.dirty());

    // Ctrl-O opens the Open prompt; typing a prefix and pressing Tab completes
    // the longest common prefix and then cycles candidates.
    press(&mut editor, KeyCode::Char('o'), KeyModifiers::CONTROL);
    assert!(editor.save_as.is_open());
    let prefix = format!("{}/al", dir.path().display());
    for c in prefix.chars() {
        press(&mut editor, KeyCode::Char(c), KeyModifiers::NONE);
    }
    press(&mut editor, KeyCode::Tab, KeyModifiers::NONE);
    assert_eq!(
        editor.save_as.view().path,
        format!("{}/alp", dir.path().display())
    );
    press(&mut editor, KeyCode::Tab, KeyModifiers::NONE);
    assert_eq!(editor.save_as.view().path, first.display().to_string());
    press(&mut editor, KeyCode::Tab, KeyModifiers::NONE);
    assert_eq!(editor.save_as.view().path, second.display().to_string());

    // Submitting replaces the empty untitled tab with second.md.
    press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(editor.tabs.len(), 2);
    assert_eq!(editor.tabs[1].path.as_deref(), Some(second.as_path()));
    assert_eq!(editor.tabs[1].document.source(), "second body");

    // Opening an already-open file switches to its existing tab.
    press(&mut editor, KeyCode::Char('o'), KeyModifiers::CONTROL);
    press(&mut editor, KeyCode::Char('u'), KeyModifiers::CONTROL);
    for c in first.display().to_string().chars() {
        press(&mut editor, KeyCode::Char(c), KeyModifiers::NONE);
    }
    press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(editor.tabs.len(), 2);
    assert_eq!(editor.active, 0);

    // Ctrl-Shift-S opens Save As for a named tab and warns if target exists on
    // disk.
    press(
        &mut editor,
        KeyCode::Char('S'),
        KeyModifiers::CONTROL | KeyModifiers::SHIFT,
    );
    assert!(editor.save_as.is_open());
    assert_eq!(editor.save_as.view().path, first.display().to_string());
    for c in existing.display().to_string().chars() {
        press(&mut editor, KeyCode::Char(c), KeyModifiers::NONE);
    }
    press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
    assert!(editor.status().contains("File already exists on disk"));

    // Confirm overwrite with Ctrl-O updates the file and retargets the tab.
    press(&mut editor, KeyCode::Char('o'), KeyModifiers::CONTROL);
    assert!(editor.status().contains("Saved"));
    assert_eq!(editor.tabs[0].path.as_deref(), Some(existing.as_path()));
    assert_eq!(std::fs::read_to_string(&existing).unwrap(), "first body");
}

#[test]
fn find_expands_collapsed_yaml_frontmatter_without_html_tags() {
    use crossterm::event::Event;
    use crossterm::event::KeyEvent;

    let text = "---\ntitle: Secret\n---\n\nBody\n";
    let mut editor = crate::Editor::new(
        vec![Tab::new("fm.md".into(), Document::new(text.into()))],
        false,
    );
    let now = Instant::now();
    editor.send(
        Event::Key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL)),
        40,
        10,
        now,
    );
    for c in "Secret".chars() {
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)),
            40,
            10,
            now,
        );
    }
    assert_eq!(editor.tabs[0].details_open.get(&0), Some(&true));
}

#[test]
fn review_regressions_for_shortcuts_find_replace_headings_lists_and_redo() {
    use crossterm::event::Event;
    use crossterm::event::KeyEvent;

    let now = Instant::now();
    let press = |editor: &mut crate::Editor, code: KeyCode, mods: KeyModifiers| {
        editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
    };

    // 1. Shift-Enter in Replace field navigates backward instead of replacing.
    let mut editor = crate::Editor::new(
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

    // 2. Inserting a heading at an empty line advances the caret past the
    //    prefix.
    let mut editor = crate::Editor::new(
        vec![Tab::new("h.md".into(), Document::new(String::new()))],
        false,
    );
    press(&mut editor, KeyCode::Char('2'), KeyModifiers::CONTROL);
    press(&mut editor, KeyCode::Char('H'), KeyModifiers::NONE);
    assert_eq!(editor.tabs[0].document.source(), "## H");

    // 3. Toggling italic on fully selected **bold** wraps it to ***bold***.
    let mut editor = crate::Editor::new(
        vec![Tab::new("b.md".into(), Document::new("**hello**".into()))],
        false,
    );
    editor.tabs[0].selection = Selection {
        anchor: 0,
        cursor: 9,
        drag_reveal: None,
    };
    press(&mut editor, KeyCode::Char('i'), KeyModifiers::ALT);
    assert_eq!(editor.tabs[0].document.source(), "***hello***");
    assert_eq!(editor.tabs[0].selection.range(), 1..10);

    // 4. List-contained fenced code blocks disable smart Enter and Tab.
    let fenced_in_list = "- ~~~\n  - code";
    let mut editor = crate::Editor::new(
        vec![Tab::new(
            "code.md".into(),
            Document::new(fenced_in_list.into()),
        )],
        false,
    );
    editor.tabs[0].selection = Selection::at(fenced_in_list.len());
    press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(editor.tabs[0].document.source(), "- ~~~\n  - code\n");

    // 5. Tab on ordered list item indents enough columns to nest under parent.
    let mut editor = crate::Editor::new(
        vec![Tab::new(
            "ord.md".into(),
            Document::new("1. one\n1. two".into()),
        )],
        false,
    );
    editor.tabs[0].selection = Selection::at(10);
    press(&mut editor, KeyCode::Tab, KeyModifiers::NONE);
    assert_eq!(editor.tabs[0].document.source(), "1. one\n   1. two");
    let nested_events: Vec<_> = pulldown_cmark::Parser::new(editor.tabs[0].document.source())
        .filter(|e| {
            matches!(
                e,
                pulldown_cmark::Event::Start(pulldown_cmark::Tag::List(_))
            )
        })
        .collect();
    assert_eq!(nested_events.len(), 2);
    press(&mut editor, KeyCode::BackTab, KeyModifiers::SHIFT);
    assert_eq!(editor.tabs[0].document.source(), "1. one\n1. two");

    let mut wide_ord = crate::Editor::new(
        vec![Tab::new(
            "wide.md".into(),
            Document::new("10. ten\n1. sub".into()),
        )],
        false,
    );
    wide_ord.tabs[0].selection = Selection::at(11);
    press(&mut wide_ord, KeyCode::Tab, KeyModifiers::NONE);
    assert_eq!(wide_ord.tabs[0].document.source(), "10. ten\n    1. sub");
    let wide_nested: Vec<_> = pulldown_cmark::Parser::new(wide_ord.tabs[0].document.source())
        .filter(|e| {
            matches!(
                e,
                pulldown_cmark::Event::Start(pulldown_cmark::Tag::List(_))
            )
        })
        .collect();
    assert_eq!(wide_nested.len(), 2);

    // 6. Redo preserves custom post-edit selection (caret inside **** and link
    //    placeholder).
    let mut editor = crate::Editor::new(
        vec![Tab::new("redo.md".into(), Document::new(String::new()))],
        false,
    );
    press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
    assert_eq!(editor.tabs[0].document.source(), "****");
    assert_eq!(editor.tabs[0].selection, Selection::at(2));
    press(&mut editor, KeyCode::Char('z'), KeyModifiers::CONTROL);
    assert_eq!(editor.tabs[0].document.source(), "");
    press(&mut editor, KeyCode::Char('y'), KeyModifiers::CONTROL);
    assert_eq!(editor.tabs[0].document.source(), "****");
    assert_eq!(editor.tabs[0].selection, Selection::at(2));

    // 7. Fallback Save As (F12 and Alt-S) and Alt-1..6 headings work.
    let mut editor = crate::Editor::new(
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

    // 8. On a 3-row terminal, FindBar respects the 1-row footer budget reserved
    //    by layout.
    let mut editor = crate::Editor::new(
        vec![Tab::new(
            "small.md".into(),
            Document::new("line 1\nline 2".into()),
        )],
        false,
    );
    editor.send(
        Event::Key(KeyEvent::new(KeyCode::Char('h'), KeyModifiers::CONTROL)),
        40,
        3,
        now,
    );
    let reserved = editor.footer_height(3, 0);
    assert_eq!(reserved, 1);
    let bar = crate::render::FindBar::new(&editor.find.view(), 40, reserved);
    assert_eq!(bar.height(), 1);
    // 9. Outdent across a continuation line aligns with the enclosing parent.
    let cont = "- root\n  - parent\n    continued\n    1. child";
    let mut editor = crate::Editor::new(
        vec![Tab::new("cont.md".into(), Document::new(cont.into()))],
        false,
    );
    editor.tabs[0].selection = Selection::at(cont.len());
    press(&mut editor, KeyCode::BackTab, KeyModifiers::SHIFT);
    assert_eq!(
        editor.tabs[0].document.source(),
        "- root\n  - parent\n    continued\n  1. child"
    );

    // 10. Enter on the opening fence line of a quoted code block continues ">
    //     ", while list-opened fences do not repeat the list marker.
    let mut editor = crate::Editor::new(
        vec![Tab::new("qf.md".into(), Document::new("> ~~~".into()))],
        false,
    );
    editor.tabs[0].selection = Selection::at(5);
    press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(editor.tabs[0].document.source(), "> ~~~\n> ");

    let mut editor = crate::Editor::new(
        vec![Tab::new("lf.md".into(), Document::new("- ~~~".into()))],
        false,
    );
    editor.tabs[0].selection = Selection::at(5);
    press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(editor.tabs[0].document.source(), "- ~~~\n");

    // 11. Save As fallback keys (Alt-S and F12) pass through Find, Replace, and
    //     Open.
    for open_key in ['f', 'h', 'o'] {
        for (code, mods) in [
            (KeyCode::Char('s'), KeyModifiers::ALT),
            (KeyCode::F(12), KeyModifiers::NONE),
        ] {
            let mut editor = crate::Editor::new(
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
    // 12. Parsed fence context distinguishes task text ("- [x] ~~~") from real
    //     nested fences ("- > ~~~"), and unrelated indented paragraphs stop the
    //     list-indent parent scan.
    let mut editor = crate::Editor::new(
        vec![Tab::new("tf.md".into(), Document::new("- [x] ~~~".into()))],
        false,
    );
    editor.tabs[0].selection = Selection::at(9);
    press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(editor.tabs[0].document.source(), "- [x] ~~~\n- [ ] ");

    let mut editor = crate::Editor::new(
        vec![Tab::new("nqf.md".into(), Document::new("- > ~~~".into()))],
        false,
    );
    editor.tabs[0].selection = Selection::at(7);
    press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(editor.tabs[0].document.source(), "- > ~~~\n  > ");

    let sep = "10. old\n\n paragraph\n\n- new";
    let mut editor = crate::Editor::new(
        vec![Tab::new("sep.md".into(), Document::new(sep.into()))],
        false,
    );
    editor.tabs[0].selection = Selection::at(sep.len());
    press(&mut editor, KeyCode::Tab, KeyModifiers::NONE);
    assert_eq!(
        editor.tabs[0].document.source(),
        "10. old\n\n paragraph\n\n  - new"
    );
}

#[test]
fn full_review_regressions_for_emphasis_code_lists_graphemes_and_list_quotes() {
    use crossterm::event::Event;
    use crossterm::event::KeyEvent;
    use ratatui::style::Color;

    let now = Instant::now();
    let press = |editor: &mut crate::Editor, code: KeyCode, mods: KeyModifiers| {
        editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
    };

    // 1. Boundary whitespace stays outside emphasis delimiters (Ctrl-A +
    //    Ctrl-B).
    let mut editor = crate::Editor::new(
        vec![Tab::new("ws.md".into(), Document::new("hello\n".into()))],
        false,
    );
    press(&mut editor, KeyCode::Char('a'), KeyModifiers::CONTROL);
    press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
    assert_eq!(editor.tabs[0].document.source(), "**hello**\n");
    assert_eq!(editor.tabs[0].selection.range(), 2..7);

    // 2. Indented code and thematic breaks do not trigger smart list
    //    continuation.
    for sample in ["    - code", "- - -"] {
        let mut editor = crate::Editor::new(
            vec![Tab::new("blk.md".into(), Document::new(sample.into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(sample.len());
        press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(editor.tabs[0].document.source(), format!("{sample}\n"));
    }

    // 3. Padded list markers ("-   parent") compute actual content column
    //    width.
    let padded = "-   parent\n- child";
    let mut editor = crate::Editor::new(
        vec![Tab::new("pad.md".into(), Document::new(padded.into()))],
        false,
    );
    editor.tabs[0].selection = Selection::at(padded.len());
    press(&mut editor, KeyCode::Tab, KeyModifiers::NONE);
    assert_eq!(editor.tabs[0].document.source(), "-   parent\n    - child");
    let list_count = pulldown_cmark::Parser::new(editor.tabs[0].document.source())
        .filter(|e| {
            matches!(
                e,
                pulldown_cmark::Event::Start(pulldown_cmark::Tag::List(_))
            )
        })
        .count();
    assert_eq!(list_count, 2);

    // 4. Ordered task lists continue with an unchecked marker and exit when
    //    empty.
    let mut editor = crate::Editor::new(
        vec![Tab::new(
            "otask.md".into(),
            Document::new("1. [x] done".into()),
        )],
        false,
    );
    editor.tabs[0].selection = Selection::at(11);
    press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(editor.tabs[0].document.source(), "1. [x] done\n2. [ ] ");
    press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(editor.tabs[0].document.source(), "1. [x] done\n");

    // 5. Ctrl-E chooses a longer backtick delimiter when selection contains
    //    backticks.
    let raw = "code with `ticks` inside";
    let mut editor = crate::Editor::new(
        vec![Tab::new("ticks.md".into(), Document::new(raw.into()))],
        false,
    );
    editor.tabs[0].selection = Selection {
        anchor: 0,
        cursor: raw.len(),
        drag_reveal: None,
    };
    press(&mut editor, KeyCode::Char('e'), KeyModifiers::CONTROL);
    assert_eq!(
        editor.tabs[0].document.source(),
        "``code with `ticks` inside``"
    );
    press(&mut editor, KeyCode::Char('e'), KeyModifiers::CONTROL);
    assert_eq!(
        editor.tabs[0].document.source(),
        "code with \\`ticks\\` inside"
    );

    // 6. Post-edit selection snaps to grapheme boundaries when unwrapping joins
    //    a combining mark.
    let comb = "**a**\u{0301}";
    let mut editor = crate::Editor::new(
        vec![Tab::new("comb.md".into(), Document::new(comb.into()))],
        false,
    );
    editor.tabs[0].selection = Selection {
        anchor: 2,
        cursor: 3,
        drag_reveal: None,
    };
    press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
    assert_eq!(editor.tabs[0].document.source(), "a\u{0301}");
    assert_eq!(editor.tabs[0].selection.range(), 0..3);
    press(&mut editor, KeyCode::Char('z'), KeyModifiers::CONTROL);
    press(&mut editor, KeyCode::Char('y'), KeyModifiers::CONTROL);
    assert_eq!(editor.tabs[0].selection.range(), 0..3);

    // 7. Blockquotes and callouts inside lists render vertical bars and callout
    //    styling on line 1.
    let lq = "- > [!NOTE]\n  > body\n";
    let page = layout(lq, lq.len(), 40, 10, false);
    let row0: String = page.rows[0].glyphs.iter().map(|g| g.text).collect();
    let row1: String = page.rows[1].glyphs.iter().map(|g| g.text).collect();
    assert_eq!(row0, "\u{2022} \u{2502} NOTE");
    assert_eq!(row1, "  \u{2502} body");
    assert_eq!(page.rows[0].glyphs[2].foreground, Color::Blue);
    assert_eq!(page.rows[1].glyphs[2].foreground, Color::Blue);
}

#[test]
fn round_four_review_regressions_for_paragraphs_rope_headings_html_and_lazy_quotes() {
    use crossterm::event::Event;
    use crossterm::event::KeyEvent;

    let now = Instant::now();
    let press = |editor: &mut crate::Editor, code: KeyCode, mods: KeyModifiers| {
        editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
    };

    // 1. Cross-paragraph emphasis formats each paragraph separately and unwraps
    //    back.
    let mut editor = crate::Editor::new(
        vec![Tab::new(
            "para.md".into(),
            Document::new("first\n\nsecond\n".into()),
        )],
        false,
    );
    press(&mut editor, KeyCode::Char('a'), KeyModifiers::CONTROL);
    press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
    assert_eq!(
        editor.tabs[0].document.source(),
        "**first**\n\n**second**\n"
    );
    press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
    assert_eq!(editor.tabs[0].document.source(), "first\n\nsecond\n");

    // 2. Ordinary Enter and Tab in a large note do not materialize
    //    Document::source.
    let side = "A **paragraph** with some text.\n\n".repeat(2000);
    let large = format!("{side}plain line\n\n{side}");
    let mut editor =
        crate::Editor::new(vec![Tab::new("big.md".into(), Document::new(large))], false);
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

    // 3. Indented headings (up to 3 spaces) change level cleanly without
    //    duplicating '#'.
    let mut editor = crate::Editor::new(
        vec![Tab::new("ih.md".into(), Document::new("  # Title".into()))],
        false,
    );
    editor.tabs[0].selection = Selection::at(5);
    press(&mut editor, KeyCode::Char('2'), KeyModifiers::CONTROL);
    assert_eq!(editor.tabs[0].document.source(), "  ## Title");
    press(&mut editor, KeyCode::Char('2'), KeyModifiers::CONTROL);
    assert_eq!(editor.tabs[0].document.source(), "  Title");

    // 4. Indented code block suppresses Tab list-indentation even at column 0.
    let mut editor = crate::Editor::new(
        vec![Tab::new("ic.md".into(), Document::new("    - code".into()))],
        false,
    );
    editor.tabs[0].selection = Selection::at(0);
    press(&mut editor, KeyCode::Tab, KeyModifiers::NONE);
    assert_eq!(editor.tabs[0].document.source(), "\t    - code");

    // 5. Raw HTML blocks and YAML frontmatter suppress smart list continuation.
    let html = "<pre>\n- code\n</pre>";
    let mut editor = crate::Editor::new(
        vec![Tab::new("h.md".into(), Document::new(html.into()))],
        false,
    );
    editor.tabs[0].selection = Selection::at(html.find("\n</pre>").unwrap());
    press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(editor.tabs[0].document.source(), "<pre>\n- code\n\n</pre>");

    let fm = "---\ntext: |\n  - code\n---\nbody";
    let mut editor = crate::Editor::new(
        vec![Tab::new("fm.md".into(), Document::new(fm.into()))],
        false,
    );
    editor.tabs[0].details_open.insert(0, true);
    editor.tabs[0].selection = Selection::at(fm.find("\n---").unwrap());
    press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(
        editor.tabs[0].document.source(),
        "---\ntext: |\n  - code\n\n---\nbody"
    );

    // 6. Lazy quote continuation with 4+ spaces preserves literal '>'.
    let lazy = "> paragraph\n    > literal\n";
    let page = layout(lazy, lazy.len(), 40, 10, false);
    let row0: String = page.rows[0].glyphs.iter().map(|g| g.text).collect();
    let row1: String = page.rows[1].glyphs.iter().map(|g| g.text).collect();
    assert_eq!(row0, "\u{2502} paragraph");
    assert_eq!(row1, "    > literal");
}

#[test]
fn round_five_review_regressions_for_utf8_tab_mid_rules_and_split_emphasis() {
    use crossterm::event::Event;
    use crossterm::event::KeyEvent;

    let now = Instant::now();
    let press = |editor: &mut crate::Editor, code: KeyCode, mods: KeyModifiers| {
        editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
    };

    // 1. Tab/Shift-Tab on a list selection ending in a multibyte UTF-8
    //    character does not panic.
    let utf8_list = "- 界";
    let mut editor = crate::Editor::new(
        vec![Tab::new("u.md".into(), Document::new(utf8_list.into()))],
        false,
    );
    editor.tabs[0].selection = Selection {
        anchor: 0,
        cursor: utf8_list.len(),
        drag_reveal: None,
    };
    press(&mut editor, KeyCode::Tab, KeyModifiers::NONE);
    assert_eq!(editor.tabs[0].document.source(), "  - 界");
    press(&mut editor, KeyCode::BackTab, KeyModifiers::SHIFT);
    assert_eq!(editor.tabs[0].document.source(), "- 界");

    // 2. Mid-document horizontal rules never swallow Markdown content as YAML
    //    metadata.
    let mid_rules = "intro\n\n---\ntitle: [docs](url)\n\n---\n";
    let md = crate::markdown::parse(mid_rules, &mut Default::default()).formats(
        mid_rules,
        0..mid_rules.len(),
        0,
        None,
    );
    assert_eq!(md.links.len(), 1);
    assert_eq!(md.links[0].target, Target::Url("url".into()));
    assert!(md.details.is_empty());

    // 3. Selecting across two separate bold spans does not unwrap their outer
    //    markers.
    let split = "**one** and **two**";
    let mut editor = crate::Editor::new(
        vec![Tab::new("s.md".into(), Document::new(split.into()))],
        false,
    );
    editor.tabs[0].selection = Selection {
        anchor: 2,
        cursor: 17,
        drag_reveal: None,
    };
    press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
    assert_ne!(editor.tabs[0].document.source(), "one** and **two");
}

#[test]
fn round_six_review_regressions_for_list_emphasis_code_spans_and_tab_outdent() {
    use crossterm::event::Event;
    use crossterm::event::KeyEvent;

    let now = Instant::now();
    let press = |editor: &mut crate::Editor, code: KeyCode, mods: KeyModifiers| {
        editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
    };

    // 1. Ctrl-B across adjacent list items preserves list markers and bolds
    //    each item.
    let mut editor = crate::Editor::new(
        vec![Tab::new(
            "lb.md".into(),
            Document::new("- one\n- two".into()),
        )],
        false,
    );
    press(&mut editor, KeyCode::Char('a'), KeyModifiers::CONTROL);
    press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
    assert_eq!(editor.tabs[0].document.source(), "- **one**\n- **two**");
    press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
    assert_eq!(editor.tabs[0].document.source(), "- one\n- two");

    // 2. Ctrl-E on separator between two separate code spans does not fuse
    //    them.
    let sep_code = "`one` and `two`";
    let mut editor = crate::Editor::new(
        vec![Tab::new("sc.md".into(), Document::new(sep_code.into()))],
        false,
    );
    editor.tabs[0].selection = Selection {
        anchor: 5,
        cursor: 10,
        drag_reveal: None,
    };
    press(&mut editor, KeyCode::Char('e'), KeyModifiers::CONTROL);
    assert_eq!(editor.tabs[0].document.source(), "`one` `and` `two`");

    // 3. Ctrl-E across paragraphs formats each paragraph as its own code span
    //    and unwraps back.
    let mut editor = crate::Editor::new(
        vec![Tab::new(
            "pc.md".into(),
            Document::new("first\n\nsecond".into()),
        )],
        false,
    );
    press(&mut editor, KeyCode::Char('a'), KeyModifiers::CONTROL);
    press(&mut editor, KeyCode::Char('e'), KeyModifiers::CONTROL);
    assert_eq!(editor.tabs[0].document.source(), "`first`\n\n`second`");
    press(&mut editor, KeyCode::Char('e'), KeyModifiers::CONTROL);
    assert_eq!(editor.tabs[0].document.source(), "first\n\nsecond");

    // 4. Outdenting a tab-indented child under a 2-space parent removes only 2
    //    columns.
    let tab_list = "- outer\n  - parent\n\t- child";
    let mut editor = crate::Editor::new(
        vec![Tab::new("tl.md".into(), Document::new(tab_list.into()))],
        false,
    );
    editor.tabs[0].selection = Selection::at(tab_list.len());
    press(&mut editor, KeyCode::BackTab, KeyModifiers::SHIFT);
    assert_eq!(
        editor.tabs[0].document.source(),
        "- outer\n  - parent\n  - child"
    );
    // 5. Escaped leading punctuation stays inside the formatted span instead of
    //    being dropped.
    let mut editor = crate::Editor::new(
        vec![Tab::new("esc1.md".into(), Document::new("\\**".into()))],
        false,
    );
    press(&mut editor, KeyCode::Char('a'), KeyModifiers::CONTROL);
    press(&mut editor, KeyCode::Char('i'), KeyModifiers::CONTROL);
    assert_eq!(editor.tabs[0].document.source(), "_\\**_");
    press(&mut editor, KeyCode::Char('i'), KeyModifiers::CONTROL);
    assert_eq!(editor.tabs[0].document.source(), "\\**");

    let mut editor = crate::Editor::new(
        vec![Tab::new(
            "esc2.md".into(),
            Document::new("\\# title".into()),
        )],
        false,
    );
    press(&mut editor, KeyCode::Char('a'), KeyModifiers::CONTROL);
    press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
    assert_eq!(editor.tabs[0].document.source(), "**\\# title**");

    // 6. Multiline blockquote emphasis toggles on and off cleanly in block
    //    context.
    let mut editor = crate::Editor::new(
        vec![Tab::new(
            "bq.md".into(),
            Document::new("> one\n> two".into()),
        )],
        false,
    );
    press(&mut editor, KeyCode::Char('a'), KeyModifiers::CONTROL);
    press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
    assert_eq!(editor.tabs[0].document.source(), "> **one\n> two**");
    press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
    assert_eq!(editor.tabs[0].document.source(), "> one\n> two");
    press(&mut editor, KeyCode::Char('i'), KeyModifiers::CONTROL);
    assert_eq!(editor.tabs[0].document.source(), "> *one\n> two*");
    press(&mut editor, KeyCode::Char('i'), KeyModifiers::CONTROL);
    assert_eq!(editor.tabs[0].document.source(), "> one\n> two");
}

#[test]
fn round_eight_review_regressions_for_frontmatter_footnotes_underscores_escapes_tasks_and_collapsed_links()
 {
    use crossterm::event::Event;
    use crossterm::event::KeyEvent;

    let now = Instant::now();
    let press = |editor: &mut crate::Editor, code: KeyCode, mods: KeyModifiers| {
        editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
    };

    // 1. Ctrl-A + Ctrl-B leaves YAML frontmatter untouched and formats only
    //    body.
    let fm_doc = "---\ntitle: foo\n---\nbody";
    let mut editor = crate::Editor::new(
        vec![Tab::new("fm.md".into(), Document::new(fm_doc.into()))],
        false,
    );
    press(&mut editor, KeyCode::Char('a'), KeyModifiers::CONTROL);
    press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
    assert_eq!(
        editor.tabs[0].document.source(),
        "---\ntitle: foo\n---\n**body**"
    );

    // 2. Footnote definition marker stays outside bold and code delimiters.
    let fn_doc = "[^note]: footnote";
    let mut editor = crate::Editor::new(
        vec![Tab::new("fn.md".into(), Document::new(fn_doc.into()))],
        false,
    );
    press(&mut editor, KeyCode::Char('a'), KeyModifiers::CONTROL);
    press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
    assert_eq!(editor.tabs[0].document.source(), "[^note]: **footnote**");

    // 3. Trailing backslash in selection is escaped so it does not break
    //    closing marker.
    let mut editor = crate::Editor::new(
        vec![Tab::new("bs.md".into(), Document::new("hello\\".into()))],
        false,
    );
    press(&mut editor, KeyCode::Char('a'), KeyModifiers::CONTROL);
    press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
    assert_eq!(editor.tabs[0].document.source(), "**hello\\\\**");

    // 4. Underscore bold/italic delimiters toggle off cleanly.
    let mut editor = crate::Editor::new(
        vec![Tab::new("u1.md".into(), Document::new("__hello__".into()))],
        false,
    );
    press(&mut editor, KeyCode::Char('a'), KeyModifiers::CONTROL);
    press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
    assert_eq!(editor.tabs[0].document.source(), "hello");

    let mut editor = crate::Editor::new(
        vec![Tab::new("u2.md".into(), Document::new("_hello_".into()))],
        false,
    );
    press(&mut editor, KeyCode::Char('a'), KeyModifiers::CONTROL);
    press(&mut editor, KeyCode::Char('i'), KeyModifiers::CONTROL);
    assert_eq!(editor.tabs[0].document.source(), "hello");

    // 5. Empty task marker without trailing space clears cleanly on Enter.
    let mut editor = crate::Editor::new(
        vec![Tab::new("et.md".into(), Document::new("- [ ]\n".into()))],
        false,
    );
    editor.tabs[0].selection = Selection::at(5);
    press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(editor.tabs[0].document.source(), "\n");

    // 6. Collapsed reference links hide their trailing `[]`.
    let collapsed = "See [docs][].\n\n[docs]: https://example.org\n";
    assert_eq!(
        preview(collapsed, collapsed.len()),
        "See docs.\n\n[docs]: https://example.org\n"
    );
}

#[test]
fn round_nine_review_regressions_for_fences_links_literal_stars_collapsed_refs_and_incremental_fm()
{
    use crossterm::event::Event;
    use crossterm::event::KeyEvent;

    let now = Instant::now();
    let press = |editor: &mut crate::Editor, code: KeyCode, mods: KeyModifiers| {
        editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
    };

    // 1. Ctrl-A + Ctrl-B / Ctrl-E on a fenced-code-only document leaves fences
    //    untouched.
    let fenced = "```rust\nlet x = 1;\n```";
    let mut editor = crate::Editor::new(
        vec![Tab::new("f.md".into(), Document::new(fenced.into()))],
        false,
    );
    press(&mut editor, KeyCode::Char('a'), KeyModifiers::CONTROL);
    press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
    assert_eq!(editor.tabs[0].document.source(), fenced);
    press(&mut editor, KeyCode::Char('e'), KeyModifiers::CONTROL);
    assert_eq!(editor.tabs[0].document.source(), fenced);

    // 2. Ctrl-K escapes special characters in selected URLs and labels.
    let url = "https://example.com/a)b";
    let mut editor = crate::Editor::new(
        vec![Tab::new("u.md".into(), Document::new(url.into()))],
        false,
    );
    press(&mut editor, KeyCode::Char('a'), KeyModifiers::CONTROL);
    press(&mut editor, KeyCode::Char('k'), KeyModifiers::CONTROL);
    let with_label = editor.tabs[0].document.source().replace("[]", "[go]");
    let md = crate::markdown::parse(&with_label, &mut Default::default()).formats(
        &with_label,
        0..with_label.len(),
        0,
        None,
    );
    assert_eq!(md.links.len(), 1);
    assert_eq!(md.links[0].target, Target::Url(url.into()));

    let mut editor = crate::Editor::new(
        vec![Tab::new("lbl.md".into(), Document::new("price]".into()))],
        false,
    );
    press(&mut editor, KeyCode::Char('a'), KeyModifiers::CONTROL);
    press(&mut editor, KeyCode::Char('k'), KeyModifiers::CONTROL);
    let src = editor.tabs[0].document.source().to_owned();
    let md =
        crate::markdown::parse(&src, &mut Default::default()).formats(&src, 0..src.len(), 0, None);
    assert_eq!(md.links.len(), 1);
    assert_eq!(md.links[0].target, Target::Url("url".into()));

    // 3. Ctrl-B preserves literal asterisks inside the selection and toggles
    //    cleanly back off.
    let mut editor = crate::Editor::new(
        vec![Tab::new(
            "lit.md".into(),
            Document::new("foo *literal".into()),
        )],
        false,
    );
    press(&mut editor, KeyCode::Char('a'), KeyModifiers::CONTROL);
    press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
    let bolded = editor.tabs[0].document.source().to_owned();
    let mut text_out = String::new();
    let mut saw_strong = false;
    for ev in pulldown_cmark::Parser::new(&bolded) {
        match ev {
            pulldown_cmark::Event::Start(pulldown_cmark::Tag::Strong) => saw_strong = true,
            pulldown_cmark::Event::Text(t) => text_out.push_str(&t),
            _ => {}
        }
    }
    assert!(saw_strong, "expected strong span in {bolded}");
    assert_eq!(text_out, "foo *literal");
    press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
    assert_eq!(editor.tabs[0].document.source(), "foo *literal");

    // 4. Collapsed reference link suffix `[]` stays inside the formatted bold
    //    span.
    let cref = "See [docs][]\n\n[docs]: https://example.org";
    let mut editor = crate::Editor::new(
        vec![Tab::new("cr.md".into(), Document::new(cref.into()))],
        false,
    );
    editor.tabs[0].selection = Selection {
        anchor: 0,
        cursor: 12,
        drag_reveal: None,
    };
    press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
    assert_eq!(
        editor.tabs[0].document.source(),
        "**See [docs][]**\n\n[docs]: https://example.org"
    );

    // 5. Completing unclosed leading YAML frontmatter after blank lines
    //    triggers a full reparse.
    let unclosed = "---\na: 1\n\nb: 2\n\n";
    let mut doc = Document::new(unclosed.into());
    let mut syntax = Default::default();
    assert!(doc.preview(&mut syntax).details_blocks().is_empty());
    let end = doc.text.byte_len();
    doc.replace(Selection::at(end), end..end, "---\n", None);
    let blocks = doc.preview(&mut syntax).details_blocks();
    assert_eq!(blocks.len(), 1);
    assert_eq!(blocks[0].summary, "Frontmatter");
}

#[test]
fn round_ten_review_regressions_for_partial_emphasis_frontmatter_closing_and_code_link_labels() {
    use crossterm::event::Event;
    use crossterm::event::KeyEvent;

    let now = Instant::now();
    let press = |editor: &mut crate::Editor, code: KeyCode, mods: KeyModifiers| {
        editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
    };

    // 1. Partial selection inside an existing emphasis/strong span splits
    //    cleanly and round-trips back on a second toggle without literal
    //    delimiters.
    for (initial, start, end, key, after_first, after_second) in [
        ("**hello**", 5, 7, 'b', "**hel**lo", "**hello**"),
        ("**hello**", 2, 4, 'b', "he**llo**", "**hello**"),
        ("**hello**", 3, 6, 'b', "**h**ell**o**", "**hello**"),
        (
            "**hello world**",
            8,
            13,
            'b',
            "**hello** world",
            "**hello** **world**",
        ),
        (
            "**hello world**",
            2,
            7,
            'b',
            "hello **world**",
            "**hello** **world**",
        ),
        ("__hello__", 5, 7, 'b', "**hel**lo", "**hello**"),
        ("*hello*", 4, 6, 'i', "*hel*lo", "*hello*"),
        ("***hello***", 6, 8, 'b', "***hel**lo*", "***hello***"),
        ("***hello***", 6, 8, 'i', "***hel*lo**", "***hello***"),
    ] {
        let mut editor = crate::Editor::new(
            vec![Tab::new("part.md".into(), Document::new(initial.into()))],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: start,
            cursor: end,
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Char(key), KeyModifiers::CONTROL);
        assert_eq!(
            editor.tabs[0].document.source(),
            after_first,
            "first toggle for {initial:?} [{start}..{end}] Ctrl-{key}"
        );
        press(&mut editor, KeyCode::Char(key), KeyModifiers::CONTROL);
        assert_eq!(
            editor.tabs[0].document.source(),
            after_second,
            "second toggle for {initial:?} [{start}..{end}] Ctrl-{key}"
        );
    }

    // Partial overlap extending outside an existing strong span merges cleanly.
    let mut editor = crate::Editor::new(
        vec![Tab::new(
            "ov.md".into(),
            Document::new("**hello** world".into()),
        )],
        false,
    );
    editor.tabs[0].selection = Selection {
        anchor: 2,
        cursor: 15,
        drag_reveal: None,
    };
    press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
    assert_eq!(editor.tabs[0].document.source(), "**hello world**");

    // Unsplittable punctuation-flanking or code-span interior selections do
    // not corrupt visible text.
    for (initial, start, end) in [
        ("**foo(bar)**", 6, 9),
        ("**`hello`**", 6, 8),
        ("`hello`", 4, 6),
        ("**[hello][ref]**\n\n[ref]: https://example.com", 6, 8),
    ] {
        let mut editor = crate::Editor::new(
            vec![Tab::new("noop.md".into(), Document::new(initial.into()))],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: start,
            cursor: end,
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), initial);
    }

    // Partial code-span toggle splits and round-trips cleanly.
    let mut editor = crate::Editor::new(
        vec![Tab::new("code.md".into(), Document::new("`hello`".into()))],
        false,
    );
    editor.tabs[0].selection = Selection {
        anchor: 4,
        cursor: 6,
        drag_reveal: None,
    };
    press(&mut editor, KeyCode::Char('e'), KeyModifiers::CONTROL);
    assert_eq!(editor.tabs[0].document.source(), "`hel`lo");
    press(&mut editor, KeyCode::Char('e'), KeyModifiers::CONTROL);
    assert_eq!(editor.tabs[0].document.source(), "`hello`");

    // Multi-block selection starting inside an existing bold span keeps that
    // block bold instead of nesting literal asterisks.
    let multi = "**hello world**\n\nsecond";
    let mut editor = crate::Editor::new(
        vec![Tab::new("mb.md".into(), Document::new(multi.into()))],
        false,
    );
    editor.tabs[0].selection = Selection {
        anchor: 8,
        cursor: multi.len(),
        drag_reveal: None,
    };
    press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
    assert_eq!(
        editor.tabs[0].document.source(),
        "**hello world**\n\n**second**"
    );

    // 2. Editing a frontmatter closing fence when a later `---` exists forces a
    //    full reparse so the cached preview matches a fresh parse.
    let fm_with_rule = "---\ntitle: hi\n---\n\npara1\n\npara2\n\n---\n\nafter\n";
    let mut doc = Document::new(fm_with_rule.into());
    let mut syntax = Default::default();
    let before_blocks = doc.preview(&mut syntax).details_blocks();
    assert_eq!(before_blocks.len(), 1);
    assert_eq!(before_blocks[0].range, 0..17);

    // Break the first closing fence (`---` -> `-x--`), extending frontmatter to
    // the later `---`.
    doc.replace(Selection::at(15), 15..15, "x", None);
    let after_blocks = doc.preview(&mut syntax).details_blocks();
    let fresh = crate::markdown::parse(doc.source(), &mut Default::default());
    assert_eq!(after_blocks.len(), 1);
    assert_eq!(after_blocks[0].range, fresh.details[0].range);
    assert!(after_blocks[0].range.end > 30);

    // 3. Ctrl-K preserves brackets inside parsed code spans while escaping
    //    brackets in plain text around them.
    for (selected, expected_src, expected_code, expected_text) in [
        ("`arr[i]`", "[`arr[i]`](url)", vec!["arr[i]"], ""),
        ("`a[`", "[`a[`](url)", vec!["a["], ""),
        (
            "`arr[i]` and a[0]",
            "[`arr[i]` and a\\[0\\]](url)",
            vec!["arr[i]"],
            " and a[0]",
        ),
        (
            "a\n    `arr[i]`",
            "[a\n    `arr[i]`](url)",
            vec!["arr[i]"],
            "a",
        ),
    ] {
        let mut editor = crate::Editor::new(
            vec![Tab::new("lk.md".into(), Document::new(selected.into()))],
            false,
        );
        press(&mut editor, KeyCode::Char('a'), KeyModifiers::CONTROL);
        press(&mut editor, KeyCode::Char('k'), KeyModifiers::CONTROL);
        let src = editor.tabs[0].document.source().to_owned();
        assert_eq!(src, expected_src);
        let mut codes = Vec::new();
        let mut texts = String::new();
        let mut saw_link = false;
        for ev in pulldown_cmark::Parser::new(&src) {
            match ev {
                pulldown_cmark::Event::Start(pulldown_cmark::Tag::Link { dest_url, .. }) => {
                    assert_eq!(&*dest_url, "url");
                    saw_link = true;
                }
                pulldown_cmark::Event::Code(c) => codes.push(c.into_string()),
                pulldown_cmark::Event::Text(t) => texts.push_str(&t),
                _ => {}
            }
        }
        assert!(saw_link, "expected parsed link in {src}");
        assert_eq!(codes, expected_code);
        assert_eq!(texts, expected_text);
    }
}

#[test]
fn round_eleven_review_regressions_for_multiblock_code_html_links_and_emphasis_context() {
    use crossterm::event::Event;
    use crossterm::event::KeyEvent;

    let now = Instant::now();
    let press = |editor: &mut crate::Editor, code: KeyCode, mods: KeyModifiers| {
        editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
    };

    // 1. Multi-block Ctrl-E preserves existing code-span boundaries.
    let multi_code = "`hello world`\n\nsecond";
    let mut editor = crate::Editor::new(
        vec![Tab::new("mc.md".into(), Document::new(multi_code.into()))],
        false,
    );
    editor.tabs[0].selection = Selection {
        anchor: 7,
        cursor: multi_code.len(),
        drag_reveal: None,
    };
    press(&mut editor, KeyCode::Char('e'), KeyModifiers::CONTROL);
    assert_eq!(
        editor.tabs[0].document.source(),
        "`hello world`\n\n`second`"
    );

    let straddle_code = "`hello` world\n\nsecond";
    let mut editor = crate::Editor::new(
        vec![Tab::new(
            "sc.md".into(),
            Document::new(straddle_code.into()),
        )],
        false,
    );
    editor.tabs[0].selection = Selection {
        anchor: 4,
        cursor: straddle_code.len(),
        drag_reveal: None,
    };
    press(&mut editor, KeyCode::Char('e'), KeyModifiers::CONTROL);
    assert_eq!(
        editor.tabs[0].document.source(),
        "`hello world`\n\n`second`"
    );

    let both_code = "`hello world`\n\n`foo bar`";
    let mut editor = crate::Editor::new(
        vec![Tab::new("bc.md".into(), Document::new(both_code.into()))],
        false,
    );
    editor.tabs[0].selection = Selection {
        anchor: 7,
        cursor: 19,
        drag_reveal: None,
    };
    press(&mut editor, KeyCode::Char('e'), KeyModifiers::CONTROL);
    assert_eq!(
        editor.tabs[0].document.source(),
        "`hello` world\n\nfoo `bar`"
    );

    // 2. Link labels containing inline HTML brackets keep the full label
    //    visible.
    let html_link = "[<span title=\"]\">hello</span>](url)\n";
    assert_eq!(
        preview(html_link, html_link.len()),
        "<span title=\"]\">hello</span>\n"
    );
    let comment_link = "[<!-- ] -->hi](url)\n";
    assert_eq!(preview(comment_link, comment_link.len()), "<!-- ] -->hi\n");

    // 3. Emphasis wrapping validates in the surrounding paragraph context.
    for key in ['b', 'i'] {
        let mut editor = crate::Editor::new(
            vec![Tab::new(
                "ctx.md".into(),
                Document::new("foo(bar)baz".into()),
            )],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: 3,
            cursor: 8,
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Char(key), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), "foo(bar)baz");
    }

    // With surrounding spaces, `(bar)` wraps cleanly.
    let mut editor = crate::Editor::new(
        vec![Tab::new(
            "ctx2.md".into(),
            Document::new("foo (bar) baz".into()),
        )],
        false,
    );
    editor.tabs[0].selection = Selection {
        anchor: 4,
        cursor: 9,
        drag_reveal: None,
    };
    press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
    assert_eq!(editor.tabs[0].document.source(), "foo **(bar)** baz");

    // Adjacent literal asterisk falls back to `_` and round-trips cleanly.
    let mut editor = crate::Editor::new(
        vec![Tab::new("adj.md".into(), Document::new("a*b".into()))],
        false,
    );
    editor.tabs[0].selection = Selection {
        anchor: 2,
        cursor: 3,
        drag_reveal: None,
    };
    press(&mut editor, KeyCode::Char('i'), KeyModifiers::CONTROL);
    assert_eq!(editor.tabs[0].document.source(), "a*_b_");
    press(&mut editor, KeyCode::Char('i'), KeyModifiers::CONTROL);
    assert_eq!(editor.tabs[0].document.source(), "a*b");
}

#[test]
fn round_twelve_review_regressions_for_code_markers_ref_links_list_scaling_and_atx_closing() {
    use crossterm::event::Event;
    use crossterm::event::KeyEvent;

    let now = Instant::now();
    let press = |editor: &mut crate::Editor, code: KeyCode, mods: KeyModifiers| {
        editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
    };

    // 1. Literal marker runs inside code spans or plain text are never deleted
    //    as empty emphasis spans.
    let mut editor = crate::Editor::new(
        vec![Tab::new("c1.md".into(), Document::new("`****`".into()))],
        false,
    );
    editor.tabs[0].selection = Selection {
        anchor: 1,
        cursor: 5,
        drag_reveal: None,
    };
    press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
    assert_eq!(editor.tabs[0].document.source(), "**`****`**");

    let mut editor = crate::Editor::new(
        vec![Tab::new("c2.md".into(), Document::new("`a **** b`".into()))],
        false,
    );
    editor.tabs[0].selection = Selection {
        anchor: 3,
        cursor: 7,
        drag_reveal: None,
    };
    press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
    assert_eq!(editor.tabs[0].document.source(), "`a **** b`");

    let mut editor = crate::Editor::new(
        vec![Tab::new("c3.md".into(), Document::new("`****`".into()))],
        false,
    );
    editor.tabs[0].selection = Selection::at(3);
    press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
    assert_eq!(editor.tabs[0].document.source(), "`****`");

    // 2. Literal backticks inside a multi-backtick code span are not unwrapped
    //    as a separate code span.
    let nested = "``a `hi` b``";
    let mut editor = crate::Editor::new(
        vec![Tab::new("nc.md".into(), Document::new(nested.into()))],
        false,
    );
    editor.tabs[0].selection = Selection {
        anchor: 4,
        cursor: 8,
        drag_reveal: None,
    };
    press(&mut editor, KeyCode::Char('e'), KeyModifiers::CONTROL);
    let after_code = editor.tabs[0].document.source().to_owned();
    assert_eq!(after_code, "`a` \\`hi\\` `b`");
    let mut visible = String::new();
    let mut codes = Vec::new();
    for ev in pulldown_cmark::Parser::new(&after_code) {
        match ev {
            pulldown_cmark::Event::Code(c) => {
                visible.push_str(&c);
                codes.push(c.into_string());
            }
            pulldown_cmark::Event::Text(t) => visible.push_str(&t),
            _ => {}
        }
    }
    assert_eq!(visible, "a `hi` b");
    assert_eq!(codes, vec!["a", "b"]);

    // 3. Formatting the label of a shortcut or collapsed reference link
    //    converts it to a full reference link so resolution stays intact.
    for (initial, key, expected) in [
        (
            "[docs]\n\n[docs]: https://example.com",
            'b',
            "[**docs**][docs]\n\n[docs]: https://example.com",
        ),
        (
            "[docs][]\n\n[docs]: https://example.com",
            'b',
            "[**docs**][docs]\n\n[docs]: https://example.com",
        ),
        (
            "[docs]\n\n[docs]: https://example.com",
            'e',
            "[`docs`][docs]\n\n[docs]: https://example.com",
        ),
    ] {
        let mut editor = crate::Editor::new(
            vec![Tab::new("rl.md".into(), Document::new(initial.into()))],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: 1,
            cursor: 5,
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Char(key), KeyModifiers::CONTROL);
        let src = editor.tabs[0].document.source().to_owned();
        assert_eq!(src, expected);
        let md = crate::markdown::parse(&src, &mut Default::default()).formats(
            &src,
            0..src.len(),
            0,
            None,
        );
        assert_eq!(md.links.len(), 1);
        assert_eq!(
            md.links[0].target,
            Target::Url("https://example.com".into())
        );
    }

    // 4. Formatting an 800-item list scales linearly without reparsing the full
    //    list for each item.
    let mut big_list = String::new();
    for i in 0..800 {
        big_list.push_str(&format!("- item {i}\n"));
    }
    let op = crate::editing::toggle_inline(
        &big_list,
        Selection {
            anchor: 0,
            cursor: big_list.len(),
            drag_reveal: None,
        },
        "**",
    );
    assert!(op.replacement.starts_with("**item 0**"));
    assert!(op.replacement.ends_with("**item 799**"));

    // 5. Toggling an ATX heading off removes valid closing hashes while
    //    preserving literal `#` characters that are not closing delimiters.
    for (initial, cursor, expected, expected_cursor) in [
        ("## Title ##", 5, "Title", 2),
        ("## Title ##  ", 11, "Title", 5),
        ("## ###", 4, "", 0),
        ("## C#", 5, "C#", 2),
        ("## Title \\#", 11, "Title \\#", 8),
    ] {
        let mut editor = crate::Editor::new(
            vec![Tab::new("atx.md".into(), Document::new(initial.into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(cursor);
        press(&mut editor, KeyCode::Char('2'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), expected, "{initial:?}");
        assert_eq!(
            editor.tabs[0].selection,
            Selection::at(expected_cursor),
            "{initial:?}"
        );
    }
}

#[test]
fn round_thirteen_review_regressions_for_cursor_ref_links_boundary_crossings_adjacent_em_and_empty_atx()
 {
    use crossterm::event::Event;
    use crossterm::event::KeyEvent;

    let now = Instant::now();
    let press = |editor: &mut crate::Editor, code: KeyCode, mods: KeyModifiers| {
        editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
    };

    // 1. Collapsed cursor formatting inside a shortcut/collapsed reference link
    //    preserves its reference target.
    for (initial, key, expected) in [
        (
            "[docs]\n\n[docs]: target.md",
            'b',
            "[do****cs][docs]\n\n[docs]: target.md",
        ),
        (
            "[docs][]\n\n[docs]: target.md",
            'b',
            "[do****cs][docs]\n\n[docs]: target.md",
        ),
        (
            "[docs]\n\n[docs]: target.md",
            'e',
            "[do``cs][docs]\n\n[docs]: target.md",
        ),
    ] {
        let mut editor = crate::Editor::new(
            vec![Tab::new("cr.md".into(), Document::new(initial.into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(3);
        press(&mut editor, KeyCode::Char(key), KeyModifiers::CONTROL);
        let src = editor.tabs[0].document.source().to_owned();
        assert_eq!(src, expected);
        let md = crate::markdown::parse(&src, &mut Default::default()).formats(
            &src,
            0..src.len(),
            0,
            None,
        );
        assert_eq!(md.links.len(), 1);
        assert_eq!(md.links[0].target, Target::Url("target.md".into()));
    }

    // 2. Partial selections sharing an opening or closing inline boundary do
    //    not break the inline construct.
    let ref_doc = "[docs]\n\n[docs]: target.md";
    for (start, end) in [(0, 3), (3, 6)] {
        let mut editor = crate::Editor::new(
            vec![Tab::new("bd.md".into(), Document::new(ref_doc.into()))],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: start,
            cursor: end,
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), ref_doc);
    }

    // 3. Unwrapping bold adjacent to underscore emphasis preserves neighboring
    //    formatting and visible text instead of leaving literal underscores.
    for (initial, start, end, expected) in [
        ("**foo**_bar_", 2, 5, "foo*bar*"),
        ("**foo**_bar_", 0, 7, "foo*bar*"),
        ("_bar_**foo**", 7, 10, "*bar*foo"),
        ("_a_**foo**_b_", 5, 8, "*a*foo*b*"),
        ("**foo**__bar__", 2, 5, "foo**bar**"),
        ("**foo**___bar___", 2, 5, "foo***bar***"),
        ("x**foo**_bar_", 3, 6, "xfoo*bar*"),
    ] {
        let mut editor = crate::Editor::new(
            vec![Tab::new("ae.md".into(), Document::new(initial.into()))],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: start,
            cursor: end,
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), expected, "{initial:?}");
    }

    // 4. Empty ATX headings without trailing whitespace toggle off cleanly
    //    while `##text` is still treated as ordinary text.
    let mut editor = crate::Editor::new(
        vec![Tab::new("eh.md".into(), Document::new("##".into()))],
        false,
    );
    editor.tabs[0].selection = Selection::at(2);
    press(&mut editor, KeyCode::Char('2'), KeyModifiers::CONTROL);
    assert_eq!(editor.tabs[0].document.source(), "");

    let mut editor = crate::Editor::new(
        vec![Tab::new("eh2.md".into(), Document::new("##".into()))],
        false,
    );
    editor.tabs[0].selection = Selection::at(2);
    press(&mut editor, KeyCode::Char('3'), KeyModifiers::CONTROL);
    assert_eq!(editor.tabs[0].document.source(), "### ");

    let mut editor = crate::Editor::new(
        vec![Tab::new("eh3.md".into(), Document::new("##text".into()))],
        false,
    );
    editor.tabs[0].selection = Selection::at(0);
    press(&mut editor, KeyCode::Char('2'), KeyModifiers::CONTROL);
    assert_eq!(editor.tabs[0].document.source(), "## ##text");
}

#[test]
fn round_fourteen_review_regressions_for_empty_delims_container_headings_multiblock_links_and_code_crossings()
 {
    use crossterm::event::Event;
    use crossterm::event::KeyEvent;

    let now = Instant::now();
    let press = |editor: &mut crate::Editor, code: KeyCode, mods: KeyModifiers| {
        editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
    };

    // 1. Caret inside existing bold or multi-backtick delimiters does not
    //    remove half of the delimiter pair.
    for (initial, cursor, key) in [
        ("**hello**", 1, 'i'),
        ("**hello**", 8, 'i'),
        ("**hello**", 1, 'b'),
        ("``code``", 1, 'e'),
    ] {
        let mut editor = crate::Editor::new(
            vec![Tab::new("ed.md".into(), Document::new(initial.into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(cursor);
        press(&mut editor, KeyCode::Char(key), KeyModifiers::CONTROL);
        assert_eq!(
            editor.tabs[0].document.source(),
            initial,
            "{initial:?} at {cursor} Ctrl-{key}"
        );
    }

    // Freshly inserted empty pairs still toggle off cleanly.
    let mut editor = crate::Editor::new(
        vec![Tab::new("ep.md".into(), Document::new(String::new()))],
        false,
    );
    press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
    assert_eq!(editor.tabs[0].document.source(), "****");
    press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
    assert_eq!(editor.tabs[0].document.source(), "");

    // 2. Container prefixes (blockquotes and list items) are preserved when
    //    changing or toggling heading levels.
    for (initial, cursor, digit, expected) in [
        ("> ## Title", 6, '3', "> ### Title"),
        ("> ## Title ##", 6, '2', "> Title"),
        ("> > ## Title", 8, '3', "> > ### Title"),
        ("> Title", 4, '2', "> ## Title"),
        ("- ## Title", 6, '3', "- ### Title"),
        ("- ## Title", 6, '2', "- Title"),
        ("1. ## Title", 7, '3', "1. ### Title"),
    ] {
        let mut editor = crate::Editor::new(
            vec![Tab::new("ch.md".into(), Document::new(initial.into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(cursor);
        press(&mut editor, KeyCode::Char(digit), KeyModifiers::CONTROL);
        assert_eq!(
            editor.tabs[0].document.source(),
            expected,
            "{initial:?} Ctrl-{digit}"
        );
    }

    // 3. Ctrl-K rejects multi-block and code-block selections instead of
    //    creating broken link syntax.
    for initial in [
        "first\n\nsecond",
        "- one\n- two",
        "```rust\nlet x = 1;\n```",
        "    `arr[i]`",
    ] {
        let mut editor = crate::Editor::new(
            vec![Tab::new("ml.md".into(), Document::new(initial.into()))],
            false,
        );
        press(&mut editor, KeyCode::Char('a'), KeyModifiers::CONTROL);
        press(&mut editor, KeyCode::Char('k'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), initial, "{initial:?}");
    }

    // 4. Ctrl-E does not break inline link boundaries on partial selections.
    let link = "[docs](url)";
    let mut editor = crate::Editor::new(
        vec![Tab::new("cl.md".into(), Document::new(link.into()))],
        false,
    );
    editor.tabs[0].selection = Selection {
        anchor: 0,
        cursor: 3,
        drag_reveal: None,
    };
    press(&mut editor, KeyCode::Char('e'), KeyModifiers::CONTROL);
    assert_eq!(editor.tabs[0].document.source(), link);
}

#[test]
fn round_fifteen_review_regressions_for_nested_links_ref_keys_footnotes_clamped_unwrap_and_block_markers()
 {
    use crossterm::event::Event;
    use crossterm::event::KeyEvent;

    let now = Instant::now();
    let press = |editor: &mut crate::Editor, code: KeyCode, mods: KeyModifiers| {
        editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
    };

    // 1. Ctrl-K does not nest links inside or around an existing link.
    let linked = "[docs](target.md)";
    for (start, end) in [(1, 5), (0, linked.len()), (3, 3)] {
        let mut editor = crate::Editor::new(
            vec![Tab::new("nl.md".into(), Document::new(linked.into()))],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: start,
            cursor: end,
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Char('k'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), linked);
    }

    // 2. Formatting a whole shortcut reference link whose inner emphasis is
    //    merged preserves its original reference key.
    let ref_em = "[a *b*]\n\n[a *b*]: target.md";
    let mut editor = crate::Editor::new(
        vec![Tab::new("rk.md".into(), Document::new(ref_em.into()))],
        false,
    );
    editor.tabs[0].selection = Selection {
        anchor: 0,
        cursor: 7,
        drag_reveal: None,
    };
    press(&mut editor, KeyCode::Char('i'), KeyModifiers::CONTROL);
    let after_rk = editor.tabs[0].document.source().to_owned();
    let md = crate::markdown::parse(&after_rk, &mut Default::default()).formats(
        &after_rk,
        0..after_rk.len(),
        0,
        None,
    );
    assert_eq!(md.links.len(), 1, "link broke in {after_rk:?}");
    assert_eq!(md.links[0].target, Target::Url("target.md".into()));

    // 3. Footnote references are treated as atomic ranges; partial selections
    //    inside `[^foo]` do not insert formatting into the identifier.
    let fn_doc = "a[^foo]\n\n[^foo]: note";
    let mut editor = crate::Editor::new(
        vec![Tab::new("fn.md".into(), Document::new(fn_doc.into()))],
        false,
    );
    editor.tabs[0].selection = Selection {
        anchor: 2,
        cursor: 6,
        drag_reveal: None,
    };
    press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
    assert_eq!(editor.tabs[0].document.source(), fn_doc);

    // 4. Selecting `**foo` (clamped full-content branch) next to `_bar_`
    //    preserves neighboring underscore emphasis just like full unwrap.
    let mut editor = crate::Editor::new(
        vec![Tab::new(
            "cu.md".into(),
            Document::new("**foo**_bar_".into()),
        )],
        false,
    );
    editor.tabs[0].selection = Selection {
        anchor: 0,
        cursor: 5,
        drag_reveal: None,
    };
    press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
    assert_eq!(editor.tabs[0].document.source(), "foo*bar*");

    // 5. Removing emphasis from leading block-triggering punctuation escapes
    //    the marker so the line stays a paragraph with the same visible text.
    for (initial, start, end, expected) in [
        ("**# title**", 2, 9, "\\# title"),
        ("**# title**", 0, 11, "\\# title"),
        ("**- item**", 2, 8, "\\- item"),
        ("**> quote**", 2, 9, "\\> quote"),
        ("**1. item**", 2, 9, "1\\. item"),
        ("**---**", 2, 5, "\\---"),
        ("- **# title**", 4, 11, "- \\# title"),
        ("> **# title**", 4, 11, "> \\# title"),
    ] {
        let mut editor = crate::Editor::new(
            vec![Tab::new("bm.md".into(), Document::new(initial.into()))],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: start,
            cursor: end,
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), expected, "{initial:?}");
    }
}

#[test]
fn round_sixteen_review_regressions_for_merged_code_links_and_full_ref_link_tails() {
    use crossterm::event::Event;
    use crossterm::event::KeyEvent;

    let now = Instant::now();
    let press = |editor: &mut crate::Editor, code: KeyCode, mods: KeyModifiers| {
        editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
    };

    // 1. Merging an existing code span does not cross into an adjacent link.
    let code_link = "`abc` [docs](target.md)";
    let mut editor = crate::Editor::new(
        vec![Tab::new("clm.md".into(), Document::new(code_link.into()))],
        false,
    );
    editor.tabs[0].selection = Selection {
        anchor: 2,
        cursor: 9,
        drag_reveal: None,
    };
    press(&mut editor, KeyCode::Char('e'), KeyModifiers::CONTROL);
    assert_eq!(editor.tabs[0].document.source(), code_link);

    // Multi-block selection ending inside a link after an existing code span
    // keeps the link intact while formatting the first block.
    let multi_cl = "first\n\n`abc` [docs](target.md)";
    let mut editor = crate::Editor::new(
        vec![Tab::new("mcl.md".into(), Document::new(multi_cl.into()))],
        false,
    );
    editor.tabs[0].selection = Selection {
        anchor: 0,
        cursor: 16,
        drag_reveal: None,
    };
    press(&mut editor, KeyCode::Char('e'), KeyModifiers::CONTROL);
    let src = editor.tabs[0].document.source().to_owned();
    assert_eq!(src, "`first`\n\n`abc` [docs](target.md)");
    let md =
        crate::markdown::parse(&src, &mut Default::default()).formats(&src, 0..src.len(), 0, None);
    assert_eq!(md.links.len(), 1);
    assert_eq!(md.links[0].target, Target::Url("target.md".into()));

    // 2. Full reference link keys and inline link destinations are protected
    //    from formatting while labels remain formattable.
    let full_ref = "[docs][id]\n\n[id]: target.md";
    for key in ['b', 'i', 'e'] {
        let mut editor = crate::Editor::new(
            vec![Tab::new("fr.md".into(), Document::new(full_ref.into()))],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: 7,
            cursor: 9,
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Char(key), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), full_ref, "Ctrl-{key}");
    }

    // Formatting the label of a full reference link still works and preserves
    // link resolution.
    let mut editor = crate::Editor::new(
        vec![Tab::new("frl.md".into(), Document::new(full_ref.into()))],
        false,
    );
    editor.tabs[0].selection = Selection {
        anchor: 1,
        cursor: 5,
        drag_reveal: None,
    };
    press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
    assert_eq!(
        editor.tabs[0].document.source(),
        "[**docs**][id]\n\n[id]: target.md"
    );

    // Inline link destination `(target.md)` is also protected from formatting.
    let inline_link = "[docs](target.md)";
    let mut editor = crate::Editor::new(
        vec![Tab::new("il.md".into(), Document::new(inline_link.into()))],
        false,
    );
    editor.tabs[0].selection = Selection {
        anchor: 7,
        cursor: 13,
        drag_reveal: None,
    };
    press(&mut editor, KeyCode::Char('e'), KeyModifiers::CONTROL);
    assert_eq!(editor.tabs[0].document.source(), inline_link);
}

#[test]
fn round_seventeen_review_regressions_for_nested_list_headings_linked_images_scaling_and_nested_em()
{
    use crossterm::event::Event;
    use crossterm::event::KeyEvent;

    let now = Instant::now();
    let press = |editor: &mut crate::Editor, code: KeyCode, mods: KeyModifiers| {
        editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
    };

    // 1. Nested list headings indented by 4+ spaces preserve container
    //    prefixes.
    for (initial, cursor, digit, expected) in [
        (
            "10. Parent\n    - ## Child",
            22,
            '3',
            "10. Parent\n    - ### Child",
        ),
        (
            "10. Parent\n    - ## Child",
            22,
            '2',
            "10. Parent\n    - Child",
        ),
        (
            "10. Parent\n    - Child",
            19,
            '2',
            "10. Parent\n    - ## Child",
        ),
        (
            "10. Parent\n    - > ## Deep",
            24,
            '3',
            "10. Parent\n    - > ### Deep",
        ),
    ] {
        let mut editor = crate::Editor::new(
            vec![Tab::new("nlh.md".into(), Document::new(initial.into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(cursor);
        press(&mut editor, KeyCode::Char(digit), KeyModifiers::CONTROL);
        assert_eq!(
            editor.tabs[0].document.source(),
            expected,
            "{initial:?} Ctrl-{digit}"
        );
    }

    // 2. Ctrl-K preserves inline and reference image markup inside link labels.
    for (initial, end, expected_src) in [
        ("![alt](photo.png)", 17, "[![alt](photo.png)](url)"),
        (
            "see ![alt](photo.png) and a[0]",
            30,
            "[see ![alt](photo.png) and a\\[0\\]](url)",
        ),
        (
            "![alt][pic]\n\n[pic]: photo.png",
            11,
            "[![alt][pic]](url)\n\n[pic]: photo.png",
        ),
    ] {
        let mut editor = crate::Editor::new(
            vec![Tab::new("imgk.md".into(), Document::new(initial.into()))],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: 0,
            cursor: end,
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Char('k'), KeyModifiers::CONTROL);
        let src = editor.tabs[0].document.source().to_owned();
        assert_eq!(src, expected_src, "{initial:?}");
        let mut saw_link = false;
        let mut saw_img = false;
        for ev in pulldown_cmark::Parser::new(&src) {
            match ev {
                pulldown_cmark::Event::Start(pulldown_cmark::Tag::Link { .. }) => saw_link = true,
                pulldown_cmark::Event::Start(pulldown_cmark::Tag::Image { dest_url, .. }) => {
                    assert_eq!(&*dest_url, "photo.png");
                    saw_img = true;
                }
                _ => {}
            }
        }
        assert!(saw_link && saw_img, "expected linked image in {src:?}");
    }

    // 3. Multi-block formatting over thousands of items containing existing
    //    emphasis uses indexed span lookups instead of quadratic scans.
    let big = "- **already bold** then plain\n".repeat(4000);
    let op = crate::editing::toggle_inline(
        &big,
        Selection {
            anchor: 0,
            cursor: big.len(),
            drag_reveal: None,
        },
        "**",
    );
    assert!(op.replacement.starts_with("**already bold then plain**"));
    assert!(op.replacement.ends_with("**already bold then plain**"));

    // 4. Unwrapping italic adjacent to nested underscore-star emphasis keeps
    //    the neighbor italic instead of turning it bold.
    let mut editor = crate::Editor::new(
        vec![Tab::new(
            "ne.md".into(),
            Document::new("*first*_*second*_".into()),
        )],
        false,
    );
    editor.tabs[0].selection = Selection {
        anchor: 1,
        cursor: 6,
        drag_reveal: None,
    };
    press(&mut editor, KeyCode::Char('i'), KeyModifiers::CONTROL);
    let after_ne = editor.tabs[0].document.source().to_owned();
    assert_eq!(after_ne, "first*second*");
    let mut saw_strong = false;
    let mut saw_em = false;
    for ev in pulldown_cmark::Parser::new(&after_ne) {
        match ev {
            pulldown_cmark::Event::Start(pulldown_cmark::Tag::Strong) => saw_strong = true,
            pulldown_cmark::Event::Start(pulldown_cmark::Tag::Emphasis) => saw_em = true,
            _ => {}
        }
    }
    assert!(saw_em && !saw_strong, "unexpected styles in {after_ne:?}");
}

#[test]
fn round_eighteen_review_regressions_for_code_fence_backslashes_code_links_prefixes_and_symlinks() {
    use crossterm::event::Event;
    use crossterm::event::KeyEvent;

    let now = Instant::now();
    let press = |editor: &mut crate::Editor, code: KeyCode, mods: KeyModifiers| {
        editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
    };

    // 1. Multi-line inline code wrapping that would form a triple-backtick
    //    fenced code block leaves the paragraph unchanged instead of swallowing
    //    following content.
    let fence_risk = "first\nsecond with ``ticks``\n\nafter";
    let mut editor = crate::Editor::new(
        vec![Tab::new("fr.md".into(), Document::new(fence_risk.into()))],
        false,
    );
    editor.tabs[0].selection = Selection {
        anchor: 0,
        cursor: 27,
        drag_reveal: None,
    };
    press(&mut editor, KeyCode::Char('e'), KeyModifiers::CONTROL);
    assert_eq!(editor.tabs[0].document.source(), fence_risk);

    // 2. Literal backslashes immediately before a selection are doubled so the
    //    inserted code or emphasis delimiter is not escaped.
    let bs_doc = "foo\\bar";
    for (key, expected) in [
        ('e', "foo\\\\`bar`"),
        ('b', "foo\\\\**bar**"),
        ('i', "foo\\\\*bar*"),
    ] {
        let mut editor = crate::Editor::new(
            vec![Tab::new("bs.md".into(), Document::new(bs_doc.into()))],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: 4,
            cursor: 7,
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Char(key), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), expected, "Ctrl-{key}");
    }

    // 3. Ctrl-K inside inline code expands full-content selection outside the
    //    backticks and ignores partial or collapsed cursor positions inside
    //    code spans.
    let mut editor = crate::Editor::new(
        vec![Tab::new("ck1.md".into(), Document::new("`abc`".into()))],
        false,
    );
    editor.tabs[0].selection = Selection {
        anchor: 1,
        cursor: 4,
        drag_reveal: None,
    };
    press(&mut editor, KeyCode::Char('k'), KeyModifiers::CONTROL);
    assert_eq!(editor.tabs[0].document.source(), "[`abc`](url)");

    for (start, end) in [(1, 3), (2, 2)] {
        let mut editor = crate::Editor::new(
            vec![Tab::new("ck2.md".into(), Document::new("`abc`".into()))],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: start,
            cursor: end,
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Char('k'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), "`abc`");
    }

    // 4. Ctrl-K preserves preceding `!` (without turning the link into an
    //    image) and preceding literal `\`.
    let mut editor = crate::Editor::new(
        vec![Tab::new("bang.md".into(), Document::new("!hello".into()))],
        false,
    );
    editor.tabs[0].selection = Selection {
        anchor: 1,
        cursor: 6,
        drag_reveal: None,
    };
    press(&mut editor, KeyCode::Char('k'), KeyModifiers::CONTROL);
    assert_eq!(editor.tabs[0].document.source(), "\\![hello](url)");
    let src = editor.tabs[0].document.source().to_owned();
    let mut saw_link = false;
    let mut saw_img = false;
    for ev in pulldown_cmark::Parser::new(&src) {
        match ev {
            pulldown_cmark::Event::Start(pulldown_cmark::Tag::Link { .. }) => saw_link = true,
            pulldown_cmark::Event::Start(pulldown_cmark::Tag::Image { .. }) => saw_img = true,
            _ => {}
        }
    }
    assert!(saw_link && !saw_img, "unexpected parse of {src:?}");

    let mut editor = crate::Editor::new(
        vec![Tab::new("sl.md".into(), Document::new("\\hello".into()))],
        false,
    );
    editor.tabs[0].selection = Selection {
        anchor: 1,
        cursor: 6,
        drag_reveal: None,
    };
    press(&mut editor, KeyCode::Char('k'), KeyModifiers::CONTROL);
    assert_eq!(editor.tabs[0].document.source(), "\\\\[hello](url)");

    // 5. Path completion follows directory symlinks and appends `/`.
    #[cfg(unix)]
    {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("real_dir");
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("note.md"), "hi").unwrap();
        let link = dir.path().join("link_dir");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let mut prompt = crate::save_as::SavePrompt::default();
        prompt.open_file(Some(dir.path()));
        prompt.handle_key(KeyEvent::new(KeyCode::Char('l'), KeyModifiers::NONE));
        prompt.handle_key(KeyEvent::new(KeyCode::Char('i'), KeyModifiers::NONE));
        prompt.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        let expected_dir = format!("{}/", link.display());
        assert_eq!(prompt.view().path, expected_dir);
        prompt.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(prompt.view().path, format!("{expected_dir}note.md"));
    }
}

#[test]
fn round_nineteen_review_regressions_for_utf8_escape_sel_merge_prefix_nested_enter_and_lazy_heading()
 {
    use crossterm::event::Event;
    use crossterm::event::KeyEvent;

    let now = Instant::now();
    let press = |editor: &mut crate::Editor, code: KeyCode, mods: KeyModifiers| {
        editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
    };

    // 1. Escaping literal asterisks during merged emphasis remaps selection
    //    endpoints onto valid UTF-8 boundaries without panicking.
    let cjk = "a*b**\u{754c}*\u{754c}**";
    let second_cjk_start = cjk.rfind('\u{754c}').unwrap();
    let second_cjk_end = second_cjk_start + '\u{754c}'.len_utf8();
    let mut editor = crate::Editor::new(
        vec![Tab::new("utf8.md".into(), Document::new(cjk.into()))],
        false,
    );
    editor.tabs[0].selection = Selection {
        anchor: second_cjk_start,
        cursor: second_cjk_end,
        drag_reveal: None,
    };
    press(&mut editor, KeyCode::Char('i'), KeyModifiers::CONTROL);
    let src = editor.tabs[0].document.source().to_owned();
    let sel = editor.tabs[0].selection.range();
    assert!(src.is_char_boundary(sel.start));
    assert!(src.is_char_boundary(sel.end));

    // 2. Merging a leading plain-text prefix with an existing bold or code span
    //    keeps the full merged text selected and toggles cleanly back off.
    let mut editor = crate::Editor::new(
        vec![Tab::new(
            "mp1.md".into(),
            Document::new("hello **world**".into()),
        )],
        false,
    );
    press(&mut editor, KeyCode::Char('a'), KeyModifiers::CONTROL);
    press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
    assert_eq!(editor.tabs[0].document.source(), "**hello world**");
    assert_eq!(editor.tabs[0].selection.range(), 2..13);
    press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
    assert_eq!(editor.tabs[0].document.source(), "hello world");

    let mut editor = crate::Editor::new(
        vec![Tab::new(
            "mp2.md".into(),
            Document::new("hello `world`".into()),
        )],
        false,
    );
    editor.tabs[0].selection = Selection {
        anchor: 0,
        cursor: 10,
        drag_reveal: None,
    };
    press(&mut editor, KeyCode::Char('e'), KeyModifiers::CONTROL);
    assert_eq!(editor.tabs[0].document.source(), "`hello world`");
    assert_eq!(editor.tabs[0].selection.range(), 1..10);

    // 3. Smart Enter continues the innermost container when multiple containers
    //    start on the same line, indenting enclosing list markers cleanly.
    for (initial, expected) in [
        ("- - first", "- - first\n  - "),
        ("- > quote", "- > quote\n  > "),
        ("1. - first", "1. - first\n   - "),
        ("10. - [x] done", "10. - [x] done\n    - [ ] "),
        ("> - - first", "> - - first\n>   - "),
    ] {
        let mut editor = crate::Editor::new(
            vec![Tab::new("ne.md".into(), Document::new(initial.into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(initial.len());
        press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(editor.tabs[0].document.source(), expected, "{initial:?}");
    }

    // 4. Adding a heading on a 4-space indented paragraph continuation line
    //    creates a real ATX heading instead of leaving it as paragraph text.
    let lazy = "paragraph\n    line";
    let mut editor = crate::Editor::new(
        vec![Tab::new("lh.md".into(), Document::new(lazy.into()))],
        false,
    );
    editor.tabs[0].selection = Selection::at(lazy.len());
    press(&mut editor, KeyCode::Char('1'), KeyModifiers::CONTROL);
    let after_lh = editor.tabs[0].document.source().to_owned();
    let mut saw_heading = false;
    for ev in pulldown_cmark::Parser::new(&after_lh) {
        if matches!(
            ev,
            pulldown_cmark::Event::Start(pulldown_cmark::Tag::Heading {
                level: pulldown_cmark::HeadingLevel::H1,
                ..
            })
        ) {
            saw_heading = true;
        }
    }
    assert!(saw_heading, "expected H1 heading in {after_lh:?}");
}

#[test]
fn round_twenty_review_regressions_for_unrelated_neighbor_styles_and_multiline_inline_code_enter() {
    use crossterm::event::Event;
    use crossterm::event::KeyEvent;

    let now = Instant::now();
    let press = |editor: &mut crate::Editor, code: KeyCode, mods: KeyModifiers| {
        editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
    };

    // 1. Toggling italic does not accept an edit that silently removes bold
    //    from unselected neighboring text (`and` in `**_one_**and**two**`).
    let tricky = "**_one_**and**two**";
    let mut editor = crate::Editor::new(
        vec![Tab::new("ns.md".into(), Document::new(tricky.into()))],
        false,
    );
    editor.tabs[0].selection = Selection {
        anchor: 3,
        cursor: 6,
        drag_reveal: None,
    };
    press(&mut editor, KeyCode::Char('i'), KeyModifiers::CONTROL);
    assert_eq!(editor.tabs[0].document.source(), tricky);

    // 2. Smart Enter and list indentation are suppressed inside multiline
    //    inline code spans (`first\n2. second`).
    let code_doc = "`first\n2. second`";
    let mut editor = crate::Editor::new(
        vec![Tab::new("mic.md".into(), Document::new(code_doc.into()))],
        false,
    );
    editor.tabs[0].selection = Selection::at(code_doc.len() - 1);
    press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(editor.tabs[0].document.source(), "`first\n2. second\n`");

    let mut editor = crate::Editor::new(
        vec![Tab::new("mic2.md".into(), Document::new(code_doc.into()))],
        false,
    );
    editor.tabs[0].selection = Selection::at(code_doc.len() - 1);
    press(&mut editor, KeyCode::Tab, KeyModifiers::NONE);
    assert_eq!(editor.tabs[0].document.source(), "`first\n2. second\t`");
}

#[test]
fn round_twenty_one_review_regressions_for_numbered_paragraph_setext_headings_and_cursor_backslashes()
 {
    use crossterm::event::Event;
    use crossterm::event::KeyEvent;

    let now = Instant::now();
    let press = |editor: &mut crate::Editor, code: KeyCode, mods: KeyModifiers| {
        editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
    };

    // 1. Non-list numbered or empty marker lines following a paragraph do not
    //    delete literal text or insert list continuations on Enter.
    for (initial, expected) in [
        ("paragraph\n2. ", "paragraph\n2. \n"),
        ("paragraph\n2. text", "paragraph\n2. text\n"),
        ("paragraph\n- ", "paragraph\n- \n"),
        ("> paragraph\n> 2. ", "> paragraph\n> 2. \n> "),
        ("1. first\n2. ", "1. first\n"),
    ] {
        let mut editor = crate::Editor::new(
            vec![Tab::new("np.md".into(), Document::new(initial.into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(initial.len());
        press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(editor.tabs[0].document.source(), expected, "{initial:?}");
    }

    // 2. Changing or toggling a setext heading removes its underline cleanly.
    for (initial, cursor, digit, expected) in [
        ("Title\n-----", 2, '1', "# Title"),
        ("Title\n-----", 2, '2', "Title"),
        ("Title\n=====", 2, '2', "## Title"),
        ("Title\n=====", 2, '1', "Title"),
        ("Title\n-----\nnext", 2, '1', "# Title\nnext"),
        ("> Title\n> -----", 4, '1', "> # Title"),
        ("> Title\n> -----", 4, '2', "> Title"),
    ] {
        let mut editor = crate::Editor::new(
            vec![Tab::new("sx.md".into(), Document::new(initial.into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(cursor);
        press(&mut editor, KeyCode::Char(digit), KeyModifiers::CONTROL);
        assert_eq!(
            editor.tabs[0].document.source(),
            expected,
            "{initial:?} Ctrl-{digit}"
        );
    }

    // 3. Inserting empty inline markers immediately after a literal backslash
    //    doubles the backslash so typed text gets the requested formatting.
    for (key, expected) in [
        ('b', "foo\\\\**bar**"),
        ('i', "foo\\\\*bar*"),
        ('e', "foo\\\\`bar`"),
    ] {
        let mut editor = crate::Editor::new(
            vec![Tab::new("cbs.md".into(), Document::new("foo\\".into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(4);
        press(&mut editor, KeyCode::Char(key), KeyModifiers::CONTROL);
        for ch in "bar".chars() {
            press(&mut editor, KeyCode::Char(ch), KeyModifiers::NONE);
        }
        assert_eq!(editor.tabs[0].document.source(), expected, "Ctrl-{key}");
    }
}

#[test]
fn round_twenty_two_review_regressions_for_footnote_headings_multiline_setext_list_quotes_and_unparsed_prefixes()
 {
    use crossterm::event::Event;
    use crossterm::event::KeyEvent;
    use pulldown_cmark::Event as MdEvent;
    use pulldown_cmark::HeadingLevel;
    use pulldown_cmark::Options;
    use pulldown_cmark::Parser;
    use pulldown_cmark::Tag;

    let now = Instant::now();
    let press = |editor: &mut crate::Editor, code: KeyCode, mods: KeyModifiers| {
        editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
    };
    let opts = Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TABLES
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_FOOTNOTES
        | Options::ENABLE_GFM;

    // 1. Footnote definition prefixes and 4-space continuations are preserved
    //    when adding, changing, or toggling headings.
    for (initial, cursor, digit, expected, expect_heading) in [
        (
            "[^n]: Note",
            8,
            '2',
            "[^n]: ## Note",
            Some(HeadingLevel::H2),
        ),
        ("[^n]:Note", 7, '2', "[^n]: ## Note", Some(HeadingLevel::H2)),
        (
            "[^n]: ## Note",
            10,
            '3',
            "[^n]: ### Note",
            Some(HeadingLevel::H3),
        ),
        ("[^n]: ## Note", 10, '2', "[^n]: Note", None),
        (
            "[^n]: First\n\n    Second",
            20,
            '2',
            "[^n]: First\n\n    ## Second",
            Some(HeadingLevel::H2),
        ),
    ] {
        let mut editor = crate::Editor::new(
            vec![Tab::new("fn_h.md".into(), Document::new(initial.into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(cursor);
        press(&mut editor, KeyCode::Char(digit), KeyModifiers::CONTROL);
        let src = editor.tabs[0].document.source().to_owned();
        assert_eq!(src, expected, "{initial:?} Ctrl-{digit}");
        let mut saw_fn = false;
        let mut saw_heading = None;
        for ev in Parser::new_ext(&src, opts) {
            match ev {
                MdEvent::Start(Tag::FootnoteDefinition(name)) if &*name == "n" => saw_fn = true,
                MdEvent::Start(Tag::Heading { level, .. }) => saw_heading = Some(level),
                _ => {}
            }
        }
        assert!(saw_fn, "footnote definition broke in {src:?}");
        assert_eq!(saw_heading, expect_heading, "heading mismatch in {src:?}");
    }

    // 2. Multiline Setext headings preserve their full body across level
    //    changes (keeping Setext syntax for H1/H2 and joining into single-line
    //    ATX for H3-H6).
    for (initial, cursor, digit, expected, expect_level, expect_text) in [
        (
            "Long heading\ncontinued here\n---",
            5,
            '1',
            "Long heading\ncontinued here\n===",
            Some(HeadingLevel::H1),
            "Long headingcontinued here",
        ),
        (
            "Long heading\ncontinued here\n===",
            5,
            '2',
            "Long heading\ncontinued here\n---",
            Some(HeadingLevel::H2),
            "Long headingcontinued here",
        ),
        (
            "Long heading\ncontinued here\n---",
            15,
            '3',
            "### Long heading continued here",
            Some(HeadingLevel::H3),
            "Long heading continued here",
        ),
        (
            "> Long heading\n> continued here\n> ---",
            4,
            '1',
            "> Long heading\n> continued here\n> ===",
            Some(HeadingLevel::H1),
            "Long headingcontinued here",
        ),
        (
            "> Long heading\n> continued here\n> ---",
            18,
            '3',
            "> ### Long heading continued here",
            Some(HeadingLevel::H3),
            "Long heading continued here",
        ),
        (
            "10. parent\n    > Long heading\n    > continued here\n    > ---",
            38,
            '3',
            "10. parent\n    > ### Long heading continued here",
            Some(HeadingLevel::H3),
            "Long heading continued here",
        ),
        (
            "Long heading\ncontinued here\n---",
            5,
            '2',
            "Long heading\ncontinued here",
            None,
            "",
        ),
    ] {
        let mut editor = crate::Editor::new(
            vec![Tab::new("msx.md".into(), Document::new(initial.into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(cursor);
        press(&mut editor, KeyCode::Char(digit), KeyModifiers::CONTROL);
        let src = editor.tabs[0].document.source().to_owned();
        assert_eq!(src, expected, "{initial:?} Ctrl-{digit}");
        let mut in_heading = false;
        let mut found_level = None;
        let mut heading_text = String::new();
        for ev in Parser::new_ext(&src, opts) {
            match ev {
                MdEvent::Start(Tag::Heading { level, .. }) => {
                    in_heading = true;
                    found_level = Some(level);
                }
                MdEvent::End(pulldown_cmark::TagEnd::Heading(_)) => in_heading = false,
                MdEvent::Text(t) if in_heading => heading_text.push_str(&t),
                _ => {}
            }
        }
        assert_eq!(found_level, expect_level, "level mismatch in {src:?}");
        if expect_level.is_some() {
            assert_eq!(heading_text, expect_text, "body mismatch in {src:?}");
        }
    }

    // 3. List-indented blockquotes (`10. parent\n    > - item`) continue on
    //    Enter and indent/outdent on Tab/Shift-Tab, while lazy non-quote lines
    //    after a paragraph are left untouched.
    let list_quote = "10. parent\n    > - item";
    let mut editor = crate::Editor::new(
        vec![Tab::new("lq1.md".into(), Document::new(list_quote.into()))],
        false,
    );
    editor.tabs[0].selection = Selection::at(list_quote.len());
    press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(
        editor.tabs[0].document.source(),
        "10. parent\n    > - item\n    > - "
    );

    let mut editor = crate::Editor::new(
        vec![Tab::new("lq2.md".into(), Document::new(list_quote.into()))],
        false,
    );
    editor.tabs[0].selection = Selection::at(list_quote.len());
    press(&mut editor, KeyCode::Tab, KeyModifiers::NONE);
    assert_eq!(
        editor.tabs[0].document.source(),
        "10. parent\n    >   - item"
    );
    press(&mut editor, KeyCode::BackTab, KeyModifiers::NONE);
    assert_eq!(editor.tabs[0].document.source(), list_quote);

    let nested_lq = "> 10. parent\n>     > - item";
    let mut editor = crate::Editor::new(
        vec![Tab::new("lq3.md".into(), Document::new(nested_lq.into()))],
        false,
    );
    editor.tabs[0].selection = Selection::at(nested_lq.len());
    press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(
        editor.tabs[0].document.source(),
        "> 10. parent\n>     > - item\n>     > - "
    );

    let lazy_quote = "paragraph\n    > lazy";
    let mut editor = crate::Editor::new(
        vec![Tab::new("lq4.md".into(), Document::new(lazy_quote.into()))],
        false,
    );
    editor.tabs[0].selection = Selection::at(lazy_quote.len());
    press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(editor.tabs[0].document.source(), "paragraph\n    > lazy\n");

    // 4. Adding a heading strips only parser-confirmed container prefixes, so
    //    non-list `2. text` after a paragraph becomes a real ATX heading.
    for (initial, cursor, expected, expected_text) in [
        ("paragraph\n2. text", 14, "paragraph\n# 2. text", "2. text"),
        ("> para\n> 2. text", 14, "> para\n> # 2. text", "2. text"),
        (
            "10. Parent\n    > para\n    > 2. text",
            32,
            "10. Parent\n    > para\n    > # 2. text",
            "2. text",
        ),
        (
            "- - item\n    continuation",
            20,
            "- - item\n    # continuation",
            "continuation",
        ),
    ] {
        let mut editor = crate::Editor::new(
            vec![Tab::new("up.md".into(), Document::new(initial.into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(cursor);
        press(&mut editor, KeyCode::Char('1'), KeyModifiers::CONTROL);
        let src = editor.tabs[0].document.source().to_owned();
        assert_eq!(src, expected, "{initial:?}");
        let mut in_h1 = false;
        let mut text = String::new();
        for ev in Parser::new_ext(&src, opts) {
            match ev {
                MdEvent::Start(Tag::Heading {
                    level: HeadingLevel::H1,
                    ..
                }) => in_h1 = true,
                MdEvent::End(pulldown_cmark::TagEnd::Heading(_)) => in_h1 = false,
                MdEvent::Text(t) if in_h1 => text.push_str(&t),
                _ => {}
            }
        }
        assert_eq!(text, expected_text, "expected H1 in {src:?}");
    }
}

#[test]
fn round_twenty_three_review_regressions_for_frontmatter_headings_code_block_cursors_and_nested_quotes()
 {
    use crossterm::event::Event;
    use crossterm::event::KeyEvent;

    let now = Instant::now();
    let press = |editor: &mut crate::Editor, code: KeyCode, mods: KeyModifiers| {
        editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
    };

    // 1. Heading shortcuts are no-ops on YAML frontmatter lines, including both
    //    opening and closing fences, while working on body lines after
    //    frontmatter.
    let fm = "---\ntitle: Hello\n---\n\nBody";
    for cursor in [0, 8, 17, 20] {
        let mut editor = crate::Editor::new(
            vec![Tab::new("fmh.md".into(), Document::new(fm.into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(cursor);
        press(&mut editor, KeyCode::Char('2'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), fm, "cursor={cursor}");
    }
    let mut editor = crate::Editor::new(
        vec![Tab::new("fmh_body.md".into(), Document::new(fm.into()))],
        false,
    );
    editor.tabs[0].selection = Selection::at(fm.len());
    press(&mut editor, KeyCode::Char('2'), KeyModifiers::CONTROL);
    assert_eq!(
        editor.tabs[0].document.source(),
        "---\ntitle: Hello\n---\n\n## Body"
    );

    // Heading shortcuts are also no-ops inside fenced code blocks.
    let fenced = "```rust\nlet value = 1;\n```";
    for cursor in [0, 15, fenced.len()] {
        let mut editor = crate::Editor::new(
            vec![Tab::new("fh.md".into(), Document::new(fenced.into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(cursor);
        press(&mut editor, KeyCode::Char('2'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), fenced, "cursor={cursor}");
    }

    // 2. Cursor-only inline formatting and link insertion are no-ops inside
    //    fenced code blocks, indented code blocks, HTML blocks, and task
    //    checkboxes.
    for (initial, cursor) in [
        ("```rust\nlet value = 1;\n```", 15),
        ("```rust\nlet value = 1;\n```", 0),
        ("    let value = 1;", 10),
        ("<div>\nhello\n</div>", 8),
        ("- [ ] task", 3),
    ] {
        for key in ['b', 'i', 'e', 'k'] {
            let mut editor = crate::Editor::new(
                vec![Tab::new("cb.md".into(), Document::new(initial.into()))],
                false,
            );
            editor.tabs[0].selection = Selection::at(cursor);
            press(&mut editor, KeyCode::Char(key), KeyModifiers::CONTROL);
            assert_eq!(
                editor.tabs[0].document.source(),
                initial,
                "{initial:?} at {cursor} Ctrl-{key}"
            );
        }
    }

    // Formatting right after a task checkbox (`- [ ] |task`) still works.
    let mut editor = crate::Editor::new(
        vec![Tab::new(
            "t_ok.md".into(),
            Document::new("- [ ] task".into()),
        )],
        false,
    );
    editor.tabs[0].selection = Selection::at(6);
    press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
    assert_eq!(editor.tabs[0].document.source(), "- [ ] ****task");

    // 3. Nested blockquote continuation lines inside a list inside an outer
    //    blockquote render both quote bars cleanly without turning lazy
    //    over-indented lines into quote bars.
    let nested = "> 10. > body\n>     > next\n\nend\n";
    assert_eq!(
        preview(nested, nested.len()),
        "\u{2502} 10. \u{2502} body\n\u{2502}     \u{2502} next\n\nend\n"
    );
    let lazy_nested = "> > body\n>     > lazy\n\nend\n";
    assert_eq!(
        preview(lazy_nested, lazy_nested.len()),
        "\u{2502} \u{2502} body\n\u{2502}     > lazy\n\nend\n"
    );
}

#[test]
fn round_twenty_four_review_regression_for_trailing_literal_hashes_when_adding_headings() {
    use crossterm::event::Event;
    use crossterm::event::KeyEvent;
    use pulldown_cmark::Event as MdEvent;
    use pulldown_cmark::HeadingLevel;
    use pulldown_cmark::Parser;
    use pulldown_cmark::Tag;
    use pulldown_cmark::TagEnd;

    let now = Instant::now();
    let press = |editor: &mut crate::Editor, code: KeyCode, mods: KeyModifiers| {
        editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
    };

    for (
        initial,
        cursor,
        expected_heading,
        expected_text,
        expected_after_toggle,
        expected_cursor,
    ) in [
        ("Issue #", 7, "## Issue \\#", "Issue #", "Issue \\#", 11),
        ("Issue #", 6, "## Issue \\#", "Issue #", "Issue \\#", 9),
        (
            "Issue ##  ",
            10,
            "## Issue \\##  ",
            "Issue ##",
            "Issue \\##  ",
            14,
        ),
        ("#######", 7, "## \\#######", "#######", "\\#######", 11),
        (
            "> Issue #",
            9,
            "> ## Issue \\#",
            "Issue #",
            "> Issue \\#",
            13,
        ),
    ] {
        let mut editor = crate::Editor::new(
            vec![Tab::new("th.md".into(), Document::new(initial.into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(cursor);
        press(&mut editor, KeyCode::Char('2'), KeyModifiers::CONTROL);
        let after_add = editor.tabs[0].document.source().to_owned();
        assert_eq!(after_add, expected_heading, "{initial:?} cursor={cursor}");
        assert_eq!(
            editor.tabs[0].selection,
            Selection::at(expected_cursor),
            "{initial:?} cursor={cursor}"
        );
        let mut in_h2 = false;
        let mut text = String::new();
        for ev in Parser::new(&after_add) {
            match ev {
                MdEvent::Start(Tag::Heading {
                    level: HeadingLevel::H2,
                    ..
                }) => in_h2 = true,
                MdEvent::End(TagEnd::Heading(_)) => in_h2 = false,
                MdEvent::Text(t) if in_h2 => text.push_str(&t),
                _ => {}
            }
        }
        assert_eq!(
            text, expected_text,
            "rendered heading text in {after_add:?}"
        );

        // Toggling off preserves the literal trailing hashes instead of
        // deleting them, and toggling back on does not double-escape.
        press(&mut editor, KeyCode::Char('2'), KeyModifiers::CONTROL);
        assert_eq!(
            editor.tabs[0].document.source(),
            expected_after_toggle,
            "toggle off {initial:?}"
        );
        press(&mut editor, KeyCode::Char('2'), KeyModifiers::CONTROL);
        assert_eq!(
            editor.tabs[0].document.source(),
            expected_heading,
            "re-toggle {initial:?}"
        );
    }
}

#[test]
fn round_twenty_five_review_regressions_for_code_unwrap_literal_text_and_heading_toggle_off_blocks()
{
    use crossterm::event::Event;
    use crossterm::event::KeyEvent;
    use pulldown_cmark::Event as MdEvent;
    use pulldown_cmark::Options;
    use pulldown_cmark::Parser;
    use pulldown_cmark::Tag;

    let now = Instant::now();
    let press = |editor: &mut crate::Editor, code: KeyCode, mods: KeyModifiers| {
        editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
    };
    let opts = Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TABLES
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_FOOTNOTES
        | Options::ENABLE_GFM;

    // 1. Removing inline code escapes syntax-triggering content so the visible
    //    literal text and block structure stay intact, while keeping ordinary
    //    plain text clean.
    for (initial, start, end, expected_src, expected_text) in [
        ("`a &amp; b`", 0, 11, "a \\&amp; b", "a &amp; b"),
        ("`a &amp; b`", 1, 10, "a \\&amp; b", "a &amp; b"),
        ("`*bold*`", 0, 8, "\\*bold\\*", "*bold*"),
        ("`[docs](url)`", 0, 13, "\\[docs\\](url)", "[docs](url)"),
        ("`# title`", 0, 9, "\\# title", "# title"),
        ("`- item`", 0, 8, "\\- item", "- item"),
        ("`1. item`", 0, 9, "1\\. item", "1. item"),
        ("`---`", 0, 5, "\\---", "---"),
        ("`<b>hi</b>`", 0, 11, "\\<b>hi\\</b>", "<b>hi</b>"),
        ("`hello`", 0, 7, "hello", "hello"),
        ("`foo_bar`", 0, 9, "foo_bar", "foo_bar"),
    ] {
        let mut editor = crate::Editor::new(
            vec![Tab::new("cu.md".into(), Document::new(initial.into()))],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: start,
            cursor: end,
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Char('e'), KeyModifiers::CONTROL);
        let src = editor.tabs[0].document.source().to_owned();
        assert_eq!(src, expected_src, "{initial:?}");
        let mut rendered = String::new();
        let mut saw_non_para = false;
        for ev in Parser::new_ext(&src, opts) {
            match ev {
                MdEvent::Text(t) => rendered.push_str(&t),
                MdEvent::Start(Tag::Paragraph)
                | MdEvent::End(pulldown_cmark::TagEnd::Paragraph) => {}
                _ => saw_non_para = true,
            }
        }
        assert!(!saw_non_para, "unexpected syntax in {src:?}");
        assert_eq!(rendered, expected_text, "literal mismatch in {src:?}");
    }

    // Splitting a code span around an HTML entity also preserves literal text.
    let mut editor = crate::Editor::new(
        vec![Tab::new(
            "cs.md".into(),
            Document::new("`a &amp; c`".into()),
        )],
        false,
    );
    editor.tabs[0].selection = Selection {
        anchor: 3,
        cursor: 8,
        drag_reveal: None,
    };
    press(&mut editor, KeyCode::Char('e'), KeyModifiers::CONTROL);
    let split_src = editor.tabs[0].document.source().to_owned();
    assert_eq!(split_src, "`a` \\&amp; `c`");

    // 2. Toggling an ATX heading off escapes newly exposed block markers so the
    //    line becomes plain paragraph text with the same visible content, while
    //    keeping inline emphasis intact.
    for (initial, digit, expected_src, expected_text) in [
        ("# # Title", '1', "\\# Title", "# Title"),
        ("# # Title ##", '1', "\\# Title", "# Title"),
        ("## - item", '2', "\\- item", "- item"),
        ("## 1. item", '2', "1\\. item", "1. item"),
        ("## > quote", '2', "\\> quote", "> quote"),
        ("## ---", '2', "\\---", "---"),
        ("## ___", '2', "\\___", "___"),
        ("## ```rust", '2', "\\```rust", "```rust"),
        (
            "## [id]: https://example.com",
            '2',
            "\\[id]: https://example.com",
            "[id]: https://example.com",
        ),
        ("## *italic*", '2', "*italic*", "italic"),
    ] {
        let mut editor = crate::Editor::new(
            vec![Tab::new("ht.md".into(), Document::new(initial.into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(initial.len());
        press(&mut editor, KeyCode::Char(digit), KeyModifiers::CONTROL);
        let src = editor.tabs[0].document.source().to_owned();
        assert_eq!(src, expected_src, "{initial:?} Ctrl-{digit}");
        let mut first_block = None;
        let mut rendered = String::new();
        for ev in Parser::new_ext(&src, opts) {
            if first_block.is_none()
                && let MdEvent::Start(tag) = &ev
            {
                first_block = Some(matches!(tag, Tag::Paragraph));
            }
            if let MdEvent::Text(t) = ev {
                rendered.push_str(&t);
            }
        }
        assert_eq!(first_block, Some(true), "expected paragraph in {src:?}");
        assert_eq!(rendered, expected_text, "text mismatch in {src:?}");
    }
}

#[test]
fn round_twenty_six_review_regressions_for_surrounding_heading_removal_and_grapheme_replace_advance()
 {
    use crossterm::event::Event;
    use crossterm::event::KeyEvent;
    use pulldown_cmark::Event as MdEvent;
    use pulldown_cmark::Options;
    use pulldown_cmark::Parser;
    use pulldown_cmark::Tag;

    let now = Instant::now();
    let press = |editor: &mut crate::Editor, code: KeyCode, mods: KeyModifiers| {
        editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
    };
    let opts = Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TABLES
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_FOOTNOTES
        | Options::ENABLE_GFM;

    // 1. Toggling a heading off validates against surrounding blocks so
    //    `paragraph\n## ===` does not become a Setext H1 and `## Title\n---` or
    //    `Title\n===\n---` preserves the following rule/paragraph cleanly.
    for (initial, cursor, digit, expected, expect_rules, expect_text) in [
        (
            "paragraph\n## ===",
            15,
            '2',
            "paragraph\n\\===",
            0,
            "paragraph===",
        ),
        (
            "paragraph\n## -",
            13,
            '2',
            "paragraph\n\\-",
            0,
            "paragraph-",
        ),
        ("## Title\n---", 5, '2', "Title\n\n---", 1, "Title"),
        ("## Title\n===", 5, '2', "Title\n\n===", 0, "Title==="),
        ("> ## Title\n> ---", 6, '2', "> Title\n>\n> ---", 1, "Title"),
        ("Title\n===\n---", 2, '1', "Title\n\n---", 1, "Title"),
        (
            "a | b\n## --- | ---",
            12,
            '2',
            "a | b\n\\--- | ---",
            0,
            "a | b--- | ---",
        ),
        (
            "## a | b\n--- | ---",
            4,
            '2',
            "a | b\n\n--- | ---",
            0,
            "a | b--- | ---",
        ),
    ] {
        let mut editor = crate::Editor::new(
            vec![Tab::new("shr.md".into(), Document::new(initial.into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(cursor);
        press(&mut editor, KeyCode::Char(digit), KeyModifiers::CONTROL);
        let src = editor.tabs[0].document.source().to_owned();
        assert_eq!(src, expected, "{initial:?} Ctrl-{digit}");
        let mut headings = 0usize;
        let mut rules = 0usize;
        let mut tables = 0usize;
        let mut text = String::new();
        for ev in Parser::new_ext(&src, opts) {
            match ev {
                MdEvent::Start(Tag::Heading { .. }) => headings += 1,
                MdEvent::Start(Tag::Table(_)) => tables += 1,
                MdEvent::Rule => rules += 1,
                MdEvent::Text(t) => text.push_str(&t),
                _ => {}
            }
        }
        assert_eq!(headings, 0, "heading still present in {src:?}");
        assert_eq!(tables, 0, "unexpected table in {src:?}");
        assert_eq!(rules, expect_rules, "rule count mismatch in {src:?}");
        assert_eq!(text, expect_text, "rendered text mismatch in {src:?}");
    }

    // 2. Single-match replace advances from the exact replacement end so
    //    multiple matches inside a single grapheme cluster visit each match.
    let grapheme = "a\u{0301}\u{0301}";
    let mut editor = crate::Editor::new(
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
fn round_twenty_seven_review_regressions_for_loose_list_heading_removal_ref_images_and_replace_all_undo()
 {
    use crossterm::event::Event;
    use crossterm::event::KeyEvent;
    use pulldown_cmark::Event as MdEvent;
    use pulldown_cmark::Options;
    use pulldown_cmark::Parser;
    use pulldown_cmark::Tag;

    let now = Instant::now();
    let press = |editor: &mut crate::Editor, code: KeyCode, mods: KeyModifiers| {
        editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
    };
    let opts = Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TABLES
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_FOOTNOTES
        | Options::ENABLE_GFM;

    // 1. Heading removal inside loose lists and footnotes preserves the
    //    enclosing container context and escapes exposed block markers.
    for (initial, cursor, digit, expected, expect_lists, expect_text) in [
        (
            "10. Parent\n\n    ## - item",
            22,
            '2',
            "10. Parent\n\n    \\- item",
            1,
            "Parent- item",
        ),
        (
            "[^n]: First\n\n    ## - item",
            23,
            '2',
            "[^n]: First\n\n    \\- item",
            0,
            "First- item",
        ),
        (
            "[docs]\n\n## [docs]: https://example.com",
            18,
            '2',
            "[docs]\n\n\\[docs]: https://example.com",
            0,
            "[docs][docs]: https://example.com",
        ),
    ] {
        let mut editor = crate::Editor::new(
            vec![Tab::new("llh.md".into(), Document::new(initial.into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(cursor);
        press(&mut editor, KeyCode::Char(digit), KeyModifiers::CONTROL);
        let src = editor.tabs[0].document.source().to_owned();
        assert_eq!(src, expected, "{initial:?}");
        let mut headings = 0usize;
        let mut lists = 0usize;
        let mut text = String::new();
        for ev in Parser::new_ext(&src, opts) {
            match ev {
                MdEvent::Start(Tag::Heading { .. }) => headings += 1,
                MdEvent::Start(Tag::List(_)) => lists += 1,
                MdEvent::Text(t) => text.push_str(&t),
                _ => {}
            }
        }
        assert_eq!(headings, 0, "heading remained in {src:?}");
        assert_eq!(lists, expect_lists, "list count mismatch in {src:?}");
        assert_eq!(text, expect_text, "text mismatch in {src:?}");
    }

    // 2. Ctrl-K inside a reference-image label expands full alt selections to
    //    wrap the whole image (preserving its reference target) and ignores
    //    partial or collapsed-cursor selections inside the image.
    for (initial, start, end, expected) in [
        (
            "![alt]\n\n[alt]: photo.png",
            2,
            5,
            "[![alt]](url)\n\n[alt]: photo.png",
        ),
        (
            "![alt][]\n\n[alt]: photo.png",
            2,
            5,
            "[![alt][]](url)\n\n[alt]: photo.png",
        ),
        (
            "![alt][pic]\n\n[pic]: photo.png",
            2,
            5,
            "[![alt][pic]](url)\n\n[pic]: photo.png",
        ),
        ("![alt](photo.png)", 2, 5, "[![alt](photo.png)](url)"),
    ] {
        let mut editor = crate::Editor::new(
            vec![Tab::new("ri.md".into(), Document::new(initial.into()))],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: start,
            cursor: end,
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Char('k'), KeyModifiers::CONTROL);
        let src = editor.tabs[0].document.source().to_owned();
        assert_eq!(src, expected, "{initial:?}");
        let mut saw_link = false;
        let mut saw_image = false;
        for ev in Parser::new_ext(&src, opts) {
            match ev {
                MdEvent::Start(Tag::Link { dest_url, .. }) if &*dest_url == "url" => {
                    saw_link = true;
                }
                MdEvent::Start(Tag::Image { dest_url, .. }) if &*dest_url == "photo.png" => {
                    saw_image = true;
                }
                _ => {}
            }
        }
        assert!(saw_link && saw_image, "expected linked image in {src:?}");
    }

    let ref_img = "![alt]\n\n[alt]: photo.png";
    for (start, end) in [(2, 4), (3, 3)] {
        let mut editor = crate::Editor::new(
            vec![Tab::new("ri_noop.md".into(), Document::new(ref_img.into()))],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: start,
            cursor: end,
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Char('k'), KeyModifiers::CONTROL);
        assert_eq!(
            editor.tabs[0].document.source(),
            ref_img,
            "range={start}..{end}"
        );
    }

    // 3. Undoing and redoing replace-all preserves expansion state of an
    //    untouched `<details>` block between matches.
    let doc = "foo before\n\n<details>\n<summary>Info</summary>\n\nhidden body\n</details>\n\nfoo \
               after\n";
    let mut editor = crate::Editor::new(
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
fn round_twenty_eight_review_regressions_for_multiline_headings_link_delims_escapes_and_multiblock_details()
 {
    use crossterm::event::Event;
    use crossterm::event::KeyEvent;
    use pulldown_cmark::Event as MdEvent;
    use pulldown_cmark::Options;
    use pulldown_cmark::Parser;
    use pulldown_cmark::Tag;

    let now = Instant::now();
    let press = |editor: &mut crate::Editor, code: KeyCode, mods: KeyModifiers| {
        editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
    };
    let opts = Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TABLES
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_FOOTNOTES
        | Options::ENABLE_GFM;

    // 1. Adding a heading does not split multiline links, emphasis, or code
    //    spans across a new block boundary.
    for (initial, cursor) in [
        ("hello [link\nlabel](url)", 12),
        ("hello [link\nlabel](url)", 2),
        ("hello **bold\nmore**", 14),
        ("hello **bold\nmore**", 2),
        ("hello `code\nspan`", 13),
        ("hello `code\nspan`", 2),
    ] {
        let mut editor = crate::Editor::new(
            vec![Tab::new("mlh.md".into(), Document::new(initial.into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(cursor);
        press(&mut editor, KeyCode::Char('2'), KeyModifiers::CONTROL);
        assert_eq!(
            editor.tabs[0].document.source(),
            initial,
            "{initial:?} cursor={cursor}"
        );
    }

    // 2. Ctrl-K guards both collapsed carets and partial selections against
    //    splitting emphasis or strikethrough delimiters, while still allowing
    //    inner content or full-span selections.
    for (initial, start, end) in [
        ("**word**", 1, 1),
        ("**word**", 7, 7),
        ("**word**", 1, 3),
        ("**word**", 5, 7),
        ("~~word~~", 1, 1),
        ("~~word~~", 1, 3),
    ] {
        let mut editor = crate::Editor::new(
            vec![Tab::new("ld.md".into(), Document::new(initial.into()))],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: start,
            cursor: end,
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Char('k'), KeyModifiers::CONTROL);
        assert_eq!(
            editor.tabs[0].document.source(),
            initial,
            "{initial:?} {start}..{end}"
        );
    }
    let mut editor = crate::Editor::new(
        vec![Tab::new(
            "ld_ok.md".into(),
            Document::new("**word**".into()),
        )],
        false,
    );
    editor.tabs[0].selection = Selection {
        anchor: 2,
        cursor: 6,
        drag_reveal: None,
    };
    press(&mut editor, KeyCode::Char('k'), KeyModifiers::CONTROL);
    assert_eq!(editor.tabs[0].document.source(), "**[word](url)**");

    // 3. Selecting escaped punctuation (`*literal` in `x \*literal`) keeps the
    //    escape pair intact while leaving inserted link/formatting delimiters
    //    unescaped.
    let esc_src = "x \\*literal";
    let mut editor = crate::Editor::new(
        vec![Tab::new("le.md".into(), Document::new(esc_src.into()))],
        false,
    );
    editor.tabs[0].selection = Selection {
        anchor: 3,
        cursor: 11,
        drag_reveal: None,
    };
    press(&mut editor, KeyCode::Char('k'), KeyModifiers::CONTROL);
    let after_k = editor.tabs[0].document.source().to_owned();
    assert_eq!(after_k, "x [\\*literal](url)");
    let mut in_link = false;
    let mut link_text = String::new();
    for ev in Parser::new_ext(&after_k, opts) {
        match ev {
            MdEvent::Start(Tag::Link { dest_url, .. }) if &*dest_url == "url" => in_link = true,
            MdEvent::End(pulldown_cmark::TagEnd::Link) => in_link = false,
            MdEvent::Text(t) if in_link => link_text.push_str(&t),
            _ => {}
        }
    }
    assert_eq!(link_text, "*literal", "expected parsed link in {after_k:?}");

    let mut editor = crate::Editor::new(
        vec![Tab::new("le_b.md".into(), Document::new(esc_src.into()))],
        false,
    );
    editor.tabs[0].selection = Selection {
        anchor: 3,
        cursor: 11,
        drag_reveal: None,
    };
    press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
    assert_eq!(editor.tabs[0].document.source(), "x **\\*literal**");

    let mut editor = crate::Editor::new(
        vec![Tab::new("le_e.md".into(), Document::new(esc_src.into()))],
        false,
    );
    editor.tabs[0].selection = Selection {
        anchor: 3,
        cursor: 11,
        drag_reveal: None,
    };
    press(&mut editor, KeyCode::Char('e'), KeyModifiers::CONTROL);
    assert_eq!(editor.tabs[0].document.source(), "x `*literal`");

    // 4. Multi-block formatting (Ctrl-B / Ctrl-E) across an expanded
    //    `<details>` block preserves its expansion state across apply, undo,
    //    and redo.
    let doc = "before\n\n<details>\n<summary>Info</summary>\n\nhidden body\n</details>\n\nafter\n";
    let mut editor = crate::Editor::new(
        vec![Tab::new("mb_det.md".into(), Document::new(doc.into()))],
        false,
    );
    let open_pos = doc.find("<details>").unwrap();
    editor.tabs[0].details_open.insert(open_pos, true);

    press(&mut editor, KeyCode::Char('a'), KeyModifiers::CONTROL);
    press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
    assert_eq!(
        editor.tabs[0].details_open.get(&(open_pos + 4)),
        Some(&true),
        "details should stay expanded after multi-block Ctrl-B"
    );

    press(&mut editor, KeyCode::Char('z'), KeyModifiers::CONTROL);
    assert_eq!(editor.tabs[0].document.source(), doc);
    assert_eq!(
        editor.tabs[0].details_open.get(&open_pos),
        Some(&true),
        "details should stay expanded after undo"
    );

    press(&mut editor, KeyCode::Char('y'), KeyModifiers::CONTROL);
    assert_eq!(
        editor.tabs[0].details_open.get(&(open_pos + 4)),
        Some(&true),
        "details should stay expanded after redo"
    );
}

#[test]
fn round_twenty_nine_review_regressions_for_setext_code_backslash_and_replace_grapheme_origin() {
    use crossterm::event::Event;
    use crossterm::event::KeyEvent;
    use pulldown_cmark::Event as MdEvent;
    use pulldown_cmark::HeadingLevel;
    use pulldown_cmark::Parser;
    use pulldown_cmark::Tag;

    let now = Instant::now();
    let press = |editor: &mut crate::Editor, code: KeyCode, mods: KeyModifiers| {
        editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
    };

    // 1. Converting a multiline Setext heading containing a backslash before a
    //    newline inside a code span preserves the literal backslash, while
    //    still collapsing real hard breaks outside code spans.
    let code_setext = "`a\\\nb`\n===\n";
    let mut editor = crate::Editor::new(
        vec![Tab::new("scb.md".into(), Document::new(code_setext.into()))],
        false,
    );
    editor.tabs[0].selection = Selection::at(2);
    press(&mut editor, KeyCode::Char('3'), KeyModifiers::CONTROL);
    let after = editor.tabs[0].document.source().to_owned();
    assert_eq!(after, "### `a\\ b`\n");
    let mut codes = Vec::new();
    let mut saw_h3 = false;
    for ev in Parser::new(&after) {
        match ev {
            MdEvent::Start(Tag::Heading {
                level: HeadingLevel::H3,
                ..
            }) => saw_h3 = true,
            MdEvent::Code(c) => codes.push(c.into_string()),
            _ => {}
        }
    }
    assert!(saw_h3);
    assert_eq!(codes, vec!["a\\ b"]);

    let hb_setext = "Long\\\ncontinued\n===\n";
    let mut editor = crate::Editor::new(
        vec![Tab::new("shb.md".into(), Document::new(hb_setext.into()))],
        false,
    );
    editor.tabs[0].selection = Selection::at(2);
    press(&mut editor, KeyCode::Char('3'), KeyModifiers::CONTROL);
    assert_eq!(editor.tabs[0].document.source(), "### Long continued\n");

    // 2. Replacing a character before a combining mark stores the grapheme-
    //    snapped caret as the Find origin so unmatched search + Esc leaves a
    //    collapsed caret instead of selecting the accented grapheme.
    let accented = "a\u{0301}";
    let mut editor = crate::Editor::new(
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

#[test]
fn round_thirty_review_regressions_for_all_ref_defs_and_hard_break_headings() {
    use crossterm::event::Event;
    use crossterm::event::KeyEvent;
    use pulldown_cmark::Event as MdEvent;
    use pulldown_cmark::Options;
    use pulldown_cmark::Parser;
    use pulldown_cmark::Tag;

    let now = Instant::now();
    let press = |editor: &mut crate::Editor, code: KeyCode, mods: KeyModifiers| {
        editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
    };
    let opts = Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TABLES
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_FOOTNOTES
        | Options::ENABLE_GFM;

    // 1. Removing emphasis or code inside literal brackets `[**foo**]` /
    //    `[`foo`]` when `[foo]: target.md` exists escapes `[` so literal
    //    brackets stay visible and do not turn into a link.
    for (initial, start, end, key, expected) in [
        (
            "[**foo**]\n\n[foo]: target.md",
            3,
            6,
            'b',
            "\\[foo]\n\n[foo]: target.md",
        ),
        (
            "[`foo`]\n\n[foo]: target.md",
            2,
            5,
            'e',
            "\\[foo]\n\n[foo]: target.md",
        ),
        (
            "[a **foo** b]\n\n[a foo b]: target.md",
            5,
            8,
            'b',
            "\\[a foo b]\n\n[a foo b]: target.md",
        ),
    ] {
        let mut editor = crate::Editor::new(
            vec![Tab::new("ard.md".into(), Document::new(initial.into()))],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: start,
            cursor: end,
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Char(key), KeyModifiers::CONTROL);
        let src = editor.tabs[0].document.source().to_owned();
        assert_eq!(src, expected, "{initial:?} Ctrl-{key}");
        let mut saw_link = false;
        let mut text = String::new();
        for ev in Parser::new_ext(&src, opts) {
            match ev {
                MdEvent::Start(Tag::Link { .. }) => saw_link = true,
                MdEvent::Text(t) => text.push_str(&t),
                _ => {}
            }
        }
        assert!(!saw_link, "unexpected link created in {src:?}");
        assert!(
            text.starts_with('[') && text.ends_with(']'),
            "lost brackets in {text:?}"
        );
    }

    // 2. Adding a heading on either line of a backslash hard-break paragraph
    //    strips the orphaned hard-break backslash instead of turning it into a
    //    literal backslash, while preserving escaped double backslashes.
    for (initial, cursor, expected, expect_text) in [
        ("first\\\nsecond", 2, "# first\nsecond", "firstsecond"),
        ("first\\\nsecond", 9, "first\n# second", "firstsecond"),
        (
            "first\\\nsecond\\\nthird",
            10,
            "first\n# second\nthird",
            "firstsecondthird",
        ),
        (
            "> first\\\n> second",
            12,
            "> first\n> # second",
            "firstsecond",
        ),
        (
            "first\\\\\nsecond",
            10,
            "first\\\\\n# second",
            "first\\second",
        ),
    ] {
        let mut editor = crate::Editor::new(
            vec![Tab::new("hb.md".into(), Document::new(initial.into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(cursor);
        press(&mut editor, KeyCode::Char('1'), KeyModifiers::CONTROL);
        let src = editor.tabs[0].document.source().to_owned();
        assert_eq!(src, expected, "{initial:?} cursor={cursor}");
        let mut text = String::new();
        for ev in Parser::new_ext(&src, opts) {
            if let MdEvent::Text(t) = ev {
                text.push_str(&t);
            }
        }
        assert_eq!(text, expect_text, "rendered text mismatch in {src:?}");
    }
}

mod images;
