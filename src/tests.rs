use crossterm::event::KeyCode;
use ratatui::style::Modifier;

use crate::Action;
use crate::key_action;
use crate::layout::layout;
use crate::render::scaled;
use crate::replace;

#[test]
fn end_and_click_target_the_same_wrap_boundary() {
    for (text, end) in [("hello world", 9), ("# abcdef ghij", 3)] {
        let page = layout(text, 0, 10, 20, true);
        assert_eq!(page.rows[0].hit(9), end);
        let Action::Move(cursor) = key_action(KeyCode::End, &page, text, 0, "\n") else {
            panic!("End should move the cursor");
        };
        assert_eq!(cursor, end);
        let mut page = layout(text, cursor, 10, 20, true);
        assert_eq!(page.caret, (1, 0));
        page.prefer_row(0, cursor);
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
    let mut text = String::new();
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
        let page = layout(&text, cursor, 80, 24, true);
        cursor = match key_action(key, &page, &text, cursor, "\n") {
            Action::Move(i) => i,
            Action::Replace(range, value) => replace(&mut text, range, &value),
        };
        assert_eq!(text, expected);
        assert_eq!(layout(&text, cursor, 80, 24, true).rows[0].scale, scale);
    }
}

#[test]
fn saving_keeps_source_markers_and_line_endings() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.md");
    crate::save(&path, "before").unwrap();
    let source = "# Hello\r\n_**world**_\r\n";
    crate::save(&path, source).unwrap();
    assert_eq!(std::fs::read_to_string(path).unwrap(), source);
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
