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
        let page = view.page(&window, index, selection);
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
    let page = view.page(&window, &index, selection);
    assert!(page.rows.len() < 30);
    let (row, x) = page.caret;
    assert_eq!(page.rows[row].hit(x), cursor);
    let last = &page.rows[row - 1];
    assert!(last.glyphs.iter().all(|g| g.selected));
    assert_eq!(
        last.glyphs.iter().map(|g| g.text).collect::<String>(),
        "10000. item"
    );
    assert_eq!(
        page.link(0, (row, cursor)),
        Some(&Target::Url("target.md".into()))
    );
    let window = view.window(&rope, &index, 0);
    let scrolled = view.page(&window, &index, selection);
    assert!(!scrolled.contains_cursor);
    assert_eq!(scrolled.hit(0, 2, 0, 8), Some((2, 18)));
    let window = view.window(&rope, &index, text.len());
    let end = view.page(&window, &index, Selection::at(text.len()));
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
        let page = view.page(&window, &index, Selection::default());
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
        let page = view.page(&window, index, Selection::default());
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
        assert_eq!(clicks.released(mouse, 1), None);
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
            clicks.released(mouse, 1),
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
    let tabs = crate::initial_tabs(vec![
        first.clone(),
        new.clone(),
        first.clone(),
        last.clone(),
        dir.path().join("sub/../new file.md"),
    ])
    .unwrap();
    assert_eq!(tabs.len(), 3);
    assert_eq!(tabs[0].path, first);
    assert_eq!(tabs[0].document.source(), "first\r\n");
    assert_eq!(tabs[0].newline, "\r\n");
    assert_eq!(tabs[1].path, new);
    assert!(tabs[1].document.saved.is_none());
    assert!(!new.exists());
    assert_eq!(tabs[2].path, last);
    assert_eq!(tabs[2].document.source(), "last");
}

#[test]
fn startup_identifies_the_unreadable_file() {
    let dir = tempfile::tempdir().unwrap();
    let invalid = dir.path().join("invalid.md");
    std::fs::write(&invalid, [0xff]).unwrap();
    let result = crate::initial_tabs(vec![dir.path().join("new.md"), invalid]);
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
    assert_eq!(tabs[active].path, second);
    assert_eq!(tabs[active].newline, "\r\n");
    assert_eq!(tabs[active].selection.cursor, 7);
    follow(
        &mut tabs,
        &mut active,
        Target::Url(format!("file://{}", first.display())),
        true,
    )
    .unwrap();
    assert_eq!(active, 1);
    assert_eq!(tabs[active].path, first);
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
        assert_eq!(tabs[active].path, path);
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
        .draw(|frame| crate::render::body(frame, &page, 0, 3, "status", &bar))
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
            .draw(|frame| crate::render::body(frame, &page, 0, 3, "", &bar))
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
        .draw(|frame| crate::render::body(frame, &page, 0, 5, "", &Default::default()))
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
        let markdown = crate::markdown::parse(text, &mut cache).formats(text, 0..text.len(), 0);
        let start = text.find("42").unwrap();
        assert_eq!(markdown.formats[start].foreground, expected, "{text}");
        for (i, _) in text.match_indices(['>', '\t']) {
            assert_eq!(markdown.formats[i].foreground, Color::Reset);
        }
    }
}

#[test]
fn quoted_code_preserves_source_offsets_and_multiline_state() {
    use ratatui::style::Color;

    let text = "> ~~~rs\r\n> /*\r\n> 界 */ let x = 1;\r\n> ~~~";
    let cursor = text.find("let").unwrap();
    let page = layout(text, cursor, 9, 12, false);
    assert_eq!(page.rows[2].glyphs[0].foreground, Color::Reset);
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
        .draw(|frame| crate::render::body(frame, &page, 0, 5, "", &Default::default()))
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
        width,
        height,
        kitty,
        &mut Default::default(),
    )
}

#[test]
fn end_and_click_target_the_same_wrap_boundary() {
    for (text, end) in [("hello world", 9), ("# abcdef ghij", 3)] {
        let page = layout(text, 0, 10, 20, true);
        assert_eq!(page.rows[0].hit(9), end);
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
        assert_eq!(cursor, end);
        let mut page = layout(text, cursor, 10, 20, true);
        assert_eq!(page.caret, (1, 0));
        page.prefer_position((0, u16::MAX), cursor);
        assert_eq!(page.caret, (0, 9));
    }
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
    for text in [
        "> |a|b|\n> |-| -|\n> |1|2|",
        "- |a|b|\n  |-|-|\n  |1|2|",
        "[^1]: |a|b|\n    |-|-|\n    |1|2|",
        "|aaaa|b|\n|-|-|\n|c|dddddd|",
    ] {
        let page = layout(text, 0, 11, 24, false);
        let rendered: String = page
            .rows
            .iter()
            .flat_map(|row| &row.glyphs)
            .map(|g| g.text)
            .collect();
        assert_eq!(rendered, text.replace('\n', ""));
    }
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
        "1. one\n2. two\n\n   3) child\n   4) child\n   - bullet\n3. three"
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
    assert_eq!(preview("> 1. a\n> 1. b", 0), "> 1. a\n> 2. b");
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
    }
    assert_eq!(preview(text, 10), "both one two");
    assert_eq!(preview(text, 12), "both *one* two");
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
