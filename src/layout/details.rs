use std::collections::HashMap;
use std::ops::Range;

use super::Glyph;
use super::GlyphText;
use super::Row;
use super::has_match;
use super::image::truncate_to_width;
use super::overlaps_active;
use crate::markdown::DetailsBlock;
use crate::markdown::is_details_open;
use crate::style::Effects;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DetailsRow {
    Header {
        open_tag_start: usize,
        default_open: bool,
        open: bool,
        text: String,
        selected: bool,
        matched: bool,
    },
    Footer {
        open_tag_start: usize,
        selected: bool,
        matched: bool,
    },
}

pub struct DetailsContext<'a> {
    pub open: &'a HashMap<usize, bool>,
    pub revealed: Option<usize>,
}

pub(super) struct PlannedDetailsSpan<'a> {
    pub(super) range: Range<usize>,
    pub(super) preview_only: bool,
    pub(super) row: Row<'a>,
}

pub(super) struct PlannedDetails<'a> {
    pub(super) spans: Vec<PlannedDetailsSpan<'a>>,
    pub(super) hidden_ranges: Vec<Range<usize>>,
    pub(super) revealed_headers: Vec<(usize, Range<usize>)>,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn plan_details<'a>(
    blocks: &[DetailsBlock],
    window: &Range<usize>,
    ctx: Option<&DetailsContext<'_>>,
    reveal_cursor: usize,
    selected: &Range<usize>,
    matches: &[Range<usize>],
    active_match: Option<&Range<usize>>,
    limit: u16,
) -> PlannedDetails<'a> {
    let empty = HashMap::new();
    let overrides = ctx.map_or(&empty, |c| c.open);
    let revealed_tag = ctx.and_then(|c| c.revealed);
    let mut spans = Vec::new();
    let mut hidden_ranges = Vec::new();
    let mut revealed_headers = Vec::new();
    let mut collapsed_until = 0usize;

    for block in blocks {
        if block.range.start < collapsed_until {
            continue;
        }
        let open = is_details_open(overrides, block);
        if !open {
            if block.range.start >= window.start && block.range.end <= window.end {
                collapsed_until = collapsed_until.max(block.range.end);
                hidden_ranges.push(block.range.clone());
                let is_selected = !selected.is_empty()
                    && selected.start < block.range.end
                    && block.range.start < selected.end;
                let is_matched = has_match(matches, block.range.clone());
                let row = build_header_row(
                    block.open_tag.start,
                    block.default_open,
                    false,
                    &block.summary,
                    block.range.start,
                    block.range.end,
                    limit,
                    is_selected,
                    is_matched,
                    false,
                );
                spans.push(PlannedDetailsSpan {
                    range: block.range.clone(),
                    preview_only: false,
                    row,
                });
            }
            continue;
        }

        if let Some(header) = &block.header {
            if header.start >= window.start && header.end <= window.end {
                let explicitly_revealed = revealed_tag == Some(block.open_tag.start)
                    && (header.start..=header.end).contains(&reveal_cursor);
                let cursor_inside = header.start < reveal_cursor && reveal_cursor <= header.end;
                let match_in_header = overlaps_active(active_match, header.start, header.end);
                let revealed = explicitly_revealed || cursor_inside || match_in_header;
                if revealed {
                    revealed_headers.push((block.open_tag.start, header.clone()));
                } else {
                    let is_selected = !selected.is_empty()
                        && selected.start < header.end
                        && header.start < selected.end;
                    let is_matched = has_match(matches, header.clone());
                    let row = build_header_row(
                        block.open_tag.start,
                        block.default_open,
                        true,
                        &block.summary,
                        header.start,
                        header.end,
                        limit,
                        is_selected,
                        is_matched,
                        false,
                    );
                    spans.push(PlannedDetailsSpan {
                        range: header.clone(),
                        preview_only: false,
                        row,
                    });
                }
            }
        } else if block.range.start >= window.start && block.range.end <= window.end {
            // Single-line `<details>` blocks keep their raw text editable while
            // expanded and show a clickable twisty row right above so the user
            // can collapse them again.
            let is_selected = !selected.is_empty()
                && selected.start < block.range.end
                && block.range.start < selected.end;
            let is_matched = has_match(matches, block.range.clone());
            let row = build_header_row(
                block.open_tag.start,
                block.default_open,
                true,
                &block.summary,
                block.range.start,
                block.range.end,
                limit,
                is_selected,
                is_matched,
                true,
            );
            spans.push(PlannedDetailsSpan {
                range: block.range.start..block.range.start,
                preview_only: true,
                row,
            });
        }

        if let Some(footer) = &block.footer
            && footer.start >= window.start
            && footer.end <= window.end
        {
            let revealed = (footer.start..=footer.end).contains(&reveal_cursor)
                || overlaps_active(active_match, footer.start, footer.end);
            if !revealed {
                let is_selected = !selected.is_empty()
                    && selected.start < footer.end
                    && footer.start < selected.end;
                let is_matched = has_match(matches, footer.clone());
                let row = build_footer_row(
                    block.open_tag.start,
                    footer.start,
                    footer.end,
                    limit,
                    is_selected,
                    is_matched,
                );
                spans.push(PlannedDetailsSpan {
                    range: footer.clone(),
                    preview_only: false,
                    row,
                });
            }
        }
    }

    spans.sort_by_key(|span| (span.range.start, usize::from(!span.preview_only)));
    PlannedDetails {
        spans,
        hidden_ranges,
        revealed_headers,
    }
}

#[allow(clippy::too_many_arguments)]
fn build_header_row<'a>(
    open_tag_start: usize,
    default_open: bool,
    open: bool,
    summary: &str,
    start: usize,
    end: usize,
    limit: u16,
    selected: bool,
    matched: bool,
    preview_only: bool,
) -> Row<'a> {
    let text_budget = limit.saturating_sub(2);
    let (text, text_width) = if text_budget > 0 {
        truncate_to_width(summary, text_budget)
    } else {
        (String::new(), 0)
    };
    let width = (2 + text_width).min(limit).max(1);
    let mut row = Row::new(None, false, 0, 0);
    row.width = width;
    row.end = end;
    row.preview_only = preview_only;
    row.glyphs.push(Glyph {
        text: GlyphText::Borrowed(""),
        x: 0,
        width: 0,
        explicit_width: None,
        offset: start,
        source_end: end,
        modifiers: Effects::new(),
        script: None,
        foreground: Default::default(),
        background: Default::default(),
        underline_color: Default::default(),
        selected,
        matched,
        misspelled: false,
    });
    row.details_row = Some(DetailsRow::Header {
        open_tag_start,
        default_open,
        open,
        text,
        selected,
        matched,
    });
    row
}

fn build_footer_row<'a>(
    open_tag_start: usize,
    start: usize,
    end: usize,
    limit: u16,
    selected: bool,
    matched: bool,
) -> Row<'a> {
    let width = 4u16.min(limit).max(1);
    let mut row = Row::new(None, false, 0, 0);
    row.width = width;
    row.end = end;
    row.glyphs.push(Glyph {
        text: GlyphText::Borrowed(""),
        x: 0,
        width: 0,
        explicit_width: None,
        offset: start,
        source_end: end,
        modifiers: Effects::new(),
        script: None,
        foreground: Default::default(),
        background: Default::default(),
        underline_color: Default::default(),
        selected,
        matched,
        misspelled: false,
    });
    row.details_row = Some(DetailsRow::Footer {
        open_tag_start,
        selected,
        matched,
    });
    row
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use crate::document::Document;
    use crate::selection::Selection;
    use crate::tabs::Tab;
    use crate::terminal::event::KeyCode;
    use crate::terminal::event::KeyModifiers;

    #[test]
    fn details_blocks_collapse_expand_nest_and_support_click_keyboard_and_find() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;
        use crate::terminal::event::MouseButton;
        use crate::terminal::event::MouseEvent;
        use crate::terminal::event::MouseEventKind;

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

        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("doc.md".into(), Document::new(text.into()))],
            false,
        );
        let now = Instant::now();

        let render_lines =
            |editor: &mut crate::editor::Editor, width: u16, height: u16| -> Vec<String> {
                let tab = &editor.tabs[0];
                let index = tab.document.preview(&mut editor.syntax);
                let view = crate::layout::View {
                    width,
                    height,
                    kitty: false,
                    explicit_width: false,
                    prose: crate::layout::ProseMode::FullWidth,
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
                    crate::editor::active_highlights(&editor.find, tab),
                    None,
                    Some(&details_ctx),
                    None,
                );
                let top = page.follow(page.resolve(tab.top), height);
                let mut buf = crate::render::Screen::new(width, height + 1);
                crate::render::body(
                    &mut buf,
                    &page,
                    top,
                    height,
                    &crate::render::Footer::Status(""),
                    &Default::default(),
                );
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
        // twisty; second (<details open>) is expanded with default "Details"
        // label and dim closing marker; fenced code <details> stays raw.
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

        // Clicking the collapsed twisty row expands it without modifying the
        // file.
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

        // Keyboard Space expands it again, and Right reveals raw tags for
        // editing.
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

        // Alt-click on a collapsed details twisty expands and reveals raw
        // tags for editing, and clicking the dim closing bar reveals
        // `</details>`.
        let simple = "<details>\n<summary>Info</summary>\nBody\n</details>\n";
        let mut simple_ed = crate::editor::Editor::new(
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
                    modifiers: KeyModifiers::ALT,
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
            explicit_width: false,
            prose: crate::layout::ProseMode::FullWidth,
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
            None,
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
    fn right_and_left_arrows_cross_collapsed_details_blocks() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let text = "a\n<details>\n<summary>Fold</summary>\nhidden\n</details>\nafter";
        let mut editor = crate::editor::Editor::new(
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

        // Moving Left twice crosses back to the start of the collapsed block,
        // and a third Left crosses back onto the previous line ("a").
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
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;
        use crate::terminal::event::MouseButton;
        use crate::terminal::event::MouseEvent;
        use crate::terminal::event::MouseEventKind;

        let text = "top\n<details>\n<summary>First</summary>\nBody\n</details>\n";
        let mut editor = crate::editor::Editor::new(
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

        // Type coalesced text before the details block; override shifts
        // forward.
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

        // Undo rebases the override back to original_start so the block stays
        // open.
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
    fn find_expands_collapsed_yaml_frontmatter_without_html_tags() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let text = "---\ntitle: Secret\n---\n\nBody\n";
        let mut editor = crate::editor::Editor::new(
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
}
