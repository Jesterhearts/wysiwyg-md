mod backend;
mod scan;

use std::ops::Range;
use std::path::PathBuf;

pub use backend::SpellChecker;
pub use backend::SpellConfig;
use md_syntax::DocumentTree;
use md_syntax::InlineNodeKind;
use md_syntax::LinkKind;
use md_syntax::SyntaxKind;
use md_syntax::TextRange;
pub use scan::scan_window;

use crate::editing::EditOp;
use crate::markdown;
use crate::selection::Selection;

/// Maximum number of replacement suggestions shown in the context menu.
pub const MAX_SUGGESTIONS: usize = 8;

/// Finds misspelled word byte ranges inside a document window.
pub fn misspellings_in_window(
    text: &str,
    base: usize,
    no_spell: &[Range<usize>],
    checker: &mut SpellChecker,
) -> Vec<Range<usize>> {
    if !checker.is_enabled() {
        return Vec::new();
    }
    scan_window(text, base, no_spell, |word| checker.check(word))
}

/// Builds an [`EditOp`] that replaces a misspelled word while preserving the
/// reference key of any enclosing resolved shortcut or collapsed reference
/// link or image (for example `[Helo]` -> `[Hello][Helo]`).
pub fn replace_edit(
    source: &str,
    range: Range<usize>,
    replacement: String,
) -> EditOp {
    let cursor = range.start + replacement.len();
    if let Some((full, label)) = enclosing_shortcut_or_collapsed_ref(source, &range) {
        let prefix = &source[full.start..label.start];
        let orig_key = &source[label.clone()];
        let mut expanded =
            String::with_capacity(full.len() + replacement.len() + orig_key.len() + 2);
        expanded.push_str(prefix);
        expanded.push_str(&source[label.start..range.start]);
        expanded.push_str(&replacement);
        expanded.push_str(&source[range.end..label.end]);
        expanded.push_str("][");
        expanded.push_str(orig_key);
        expanded.push(']');
        return EditOp {
            range: full,
            replacement: expanded,
            selection: Selection::at(cursor),
            deltas: None,
        };
    }
    EditOp {
        range,
        replacement,
        selection: Selection::at(cursor),
        deltas: None,
    }
}

fn enclosing_shortcut_or_collapsed_ref(
    source: &str,
    range: &Range<usize>,
) -> Option<(Range<usize>, Range<usize>)> {
    let body_start = markdown::frontmatter_end(source);
    if range.start < body_start || range.end > source.len() {
        return None;
    }
    let tree = DocumentTree::from_str(source, markdown::md_syntax_options());
    let target = TextRange::new(range.start, range.end);
    let node = tree.covering_node(target);
    let inlines = match node.kind() {
        SyntaxKind::Paragraph | SyntaxKind::Heading => node.inlines()?,
        SyntaxKind::TableRow => {
            let cells = node.table_cells()?;
            let cell_idx = cells
                .iter()
                .position(|c| c.content.start() <= range.start && range.end <= c.content.end())?;
            node.table_cell_inlines(cell_idx)?
        }
        _ => return None,
    };
    let mut best: Option<(Range<usize>, Range<usize>)> = None;
    for inl in inlines.walk() {
        let kind = match inl.kind() {
            InlineNodeKind::Link { kind, .. } | InlineNodeKind::Image { kind, .. } => *kind,
            _ => continue,
        };
        if !matches!(
            kind,
            LinkKind::ShortcutReference | LinkKind::CollapsedReference
        ) {
            continue;
        }
        let Some(lr) = inl.link_label_range() else {
            continue;
        };
        let full = inl.range().start()..inl.range().end();
        let label = lr.start()..lr.end();
        if label.start <= range.start
            && range.end <= label.end
            && best.as_ref().is_none_or(|(b, _)| full.len() < b.len())
        {
            best = Some((full, label));
        }
    }
    best
}

/// Resolves the default personal dictionary file path.
pub fn default_personal_dict_path() -> Option<PathBuf> {
    backend::default_personal_dict_path()
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::Instant;

    use super::SpellChecker;
    use crate::document::Document;
    use crate::editor::Editor;
    use crate::layout::View;
    use crate::markdown;
    use crate::selection::Selection;
    use crate::tabs::Tab;
    use crate::terminal::TerminalCapabilities;
    use crate::terminal::TerminalTheme;
    use crate::terminal::event::Event;
    use crate::terminal::event::KeyCode;
    use crate::terminal::event::KeyEvent;
    use crate::terminal::event::KeyModifiers;
    use crate::terminal::event::MouseButton;
    use crate::terminal::event::MouseEvent;
    use crate::terminal::event::MouseEventKind;

    fn test_editor(
        text: &str,
        words: &[&str],
        personal: Option<PathBuf>,
        kitty: bool,
    ) -> Editor {
        let tabs = vec![Tab::new("note.md".into(), Document::new(text.into()))];
        let caps = TerminalCapabilities {
            sizing: kitty,
            explicit_width: kitty,
            graphics: kitty,
            curly_underlines: kitty,
            theme: TerminalTheme::Dark,
        };
        let spell = SpellChecker::with_test_words(words.iter().copied(), personal);
        Editor::with_spell(tabs, caps, spell)
    }

    fn right_click(
        column: u16,
        row: u16,
    ) -> Event {
        Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Right),
            column,
            row,
            modifiers: KeyModifiers::NONE,
        })
    }

    fn left_click(
        column: u16,
        row: u16,
    ) -> Event {
        Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column,
            row,
            modifiers: KeyModifiers::NONE,
        })
    }

    fn key(
        code: KeyCode,
        modifiers: KeyModifiers,
    ) -> Event {
        Event::Key(KeyEvent::new(code, modifiers))
    }

    #[test]
    fn markdown_pipeline_checks_prose_and_skips_code_frontmatter_math_urls_and_html() {
        let text = concat!(
            "---\n",
            "titl: frontmattr\n",
            "---\n",
            "# Helo world\n\n",
            "Good `badcode` **wrd** [link wrd](https://exmple.com/badpath) $alpa + bta$\n\n",
            "```rust\n",
            "let wrng = 1;\n",
            "```\n\n",
            "```\n",
            "unlabeled_wrng wrng\n",
            "```\n\n",
            "```customlang\n",
            "custom_wrng wrng\n",
            "```\n\n",
            "See [^fnref] and <span>ok</span>.\n\n",
            "[^fnref]: Footnte body\n\n",
            "| Col | Val |\n",
            "| --- | --- |\n",
            "| ok | tblwrd |\n",
            "\n[Note]: This is mispelled prose.\n",
            "\n> [badkey]: https://badurl.test\n",
            "\n[badref]: https://badurl.test\n",
            "\n<!-- <summary>commentwrd</summary> -->\n",
            "\n<details open><summary>Sumary \
             <code>codewrd</code></summary><pre>prewrd</pre></details>\n",
        );
        let preview = markdown::test_tree(text);
        let view = View {
            width: 80,
            height: 40,
            kitty: false,
            explicit_width: false,
            prose: crate::layout::ProseMode::FullWidth,
        };
        let rope = crop::Rope::from(text);
        let window = view.window(&rope, &preview, 0);
        let mut checker = SpellChecker::with_test_words(
            [
                "world", "good", "link", "see", "and", "ok", "body", "col", "val", "note", "this",
                "is", "prose",
            ],
            None,
        );
        let page = view.page_with_state(
            &window,
            &preview,
            Selection::at(0),
            Default::default(),
            None,
            None,
            Some(&mut checker),
        );
        let words: Vec<&str> = page.misspellings.iter().map(|r| &text[r.clone()]).collect();
        assert_eq!(
            words,
            vec![
                "Helo",
                "wrd",
                "wrd",
                "Footnte",
                "tblwrd",
                "mispelled",
                "Sumary"
            ]
        );
    }

    #[test]
    fn right_click_replaces_misspelled_word_and_supports_undo() {
        let mut editor = test_editor("Helo world", &["hello", "world"], None, false);
        let now = Instant::now();

        // Right-click on "world" (valid word) opens the general menu, not the
        // spelling menu.
        editor.send(right_click(6, 0), 40, 10, now);
        assert!(!editor.context_menu.is_spell_menu());
        assert!(editor.context_menu.is_general_menu());

        // Right-click on "Helo" (column 1, row 0) opens the menu with "Hello".
        editor.send(right_click(1, 0), 40, 10, now);
        assert!(editor.context_menu.is_spell_menu());
        let menu_view = editor.context_menu.view(40, 10).unwrap();
        assert_eq!(menu_view.rect.x, 1);
        assert_eq!(menu_view.rect.y, 1);

        // Left-click the first suggestion row inside the popup menu.
        editor.send(
            left_click(menu_view.rect.x + 2, menu_view.rect.y + 1),
            40,
            10,
            now,
        );
        assert!(!editor.context_menu.is_open());
        assert_eq!(editor.tabs[0].document.source(), "Hello world");
        assert_eq!(editor.tabs[0].selection, Selection::at(5));

        // Ctrl-Z undoes the spelling replacement cleanly.
        editor.send(key(KeyCode::Char('z'), KeyModifiers::CONTROL), 40, 10, now);
        assert_eq!(editor.tabs[0].document.source(), "Helo world");
    }

    #[test]
    fn right_click_add_to_dictionary_and_ignore_session_and_f7_toggle() {
        let dir = tempfile::tempdir().unwrap();
        let dict_path = dir.path().join("dictionary.txt");
        let mut editor = test_editor(
            "ratatui tempword world",
            &["world"],
            Some(dict_path.clone()),
            false,
        );
        let now = Instant::now();

        // Open menu via keyboard Alt-. at cursor on "ratatui".
        editor.send(key(KeyCode::Char('.'), KeyModifiers::ALT), 60, 12, now);
        assert!(editor.context_menu.is_spell_menu());
        // No suggestions -> first selectable item is "Add to dictionary".
        editor.send(key(KeyCode::Enter, KeyModifiers::NONE), 60, 12, now);
        assert!(!editor.context_menu.is_open());
        assert!(editor.status().contains("Added \"ratatui\""));
        assert_eq!(std::fs::read_to_string(&dict_path).unwrap(), "ratatui\n");
        // Right-clicking "ratatui" now opens the general menu because it is
        // valid.
        editor.send(right_click(2, 0), 60, 12, now);
        assert!(!editor.context_menu.is_spell_menu());
        assert!(editor.context_menu.is_general_menu());

        // Right-click "tempword" (column 10) and select "Ignore in session".
        editor.send(right_click(10, 0), 60, 12, now);
        assert!(editor.context_menu.is_spell_menu());
        editor.send(key(KeyCode::Down, KeyModifiers::NONE), 60, 12, now);
        editor.send(key(KeyCode::Enter, KeyModifiers::NONE), 60, 12, now);
        assert!(!editor.context_menu.is_open());
        assert!(editor.status().contains("Ignored \"tempword\""));
        assert_eq!(std::fs::read_to_string(&dict_path).unwrap(), "ratatui\n");
        editor.send(right_click(10, 0), 60, 12, now);
        assert!(!editor.context_menu.is_spell_menu());
        assert!(editor.context_menu.is_general_menu());

        // F7 toggles spellcheck off and back on.
        editor.send(key(KeyCode::F(7), KeyModifiers::NONE), 60, 12, now);
        assert!(!editor.spell.is_enabled());
        assert!(editor.status().contains("Spellcheck off"));
        editor.send(key(KeyCode::F(7), KeyModifiers::NONE), 60, 12, now);
        assert!(editor.spell.is_enabled());
        assert!(editor.status().contains("Spellcheck on"));
    }

    #[test]
    fn right_click_works_in_kitty_scaled_headings_and_tables() {
        // Scaled H1 heading ("# Helo" with cursor at EOF so `# ` is hidden,
        // scale = 3).
        let mut heading_ed = test_editor("# Helo\nworld", &["hello", "world"], None, true);
        heading_ed.tabs[0].selection = Selection::at(12);
        let now = Instant::now();
        // Scaled H1 occupies rows 0..3 and columns 0..12 (4 chars * scale 3).
        heading_ed.send(right_click(4, 1), 60, 15, now);
        assert!(heading_ed.context_menu.is_spell_menu());
        heading_ed.send(key(KeyCode::Enter, KeyModifiers::NONE), 60, 15, now);
        assert_eq!(heading_ed.tabs[0].document.source(), "# Hello\nworld");

        // Markdown table cell misspelling.
        let table = "| A | B |\n| - | - |\n| ok | wrld |\n";
        let mut table_ed = test_editor(table, &["ok", "world"], None, false);
        table_ed.tabs[0].selection = Selection::at(0);
        // Row 2 is "| ok | wrld |" -> column 7 is inside "wrld".
        table_ed.send(right_click(7, 2), 60, 15, now);
        assert!(table_ed.context_menu.is_spell_menu());
        table_ed.send(key(KeyCode::Enter, KeyModifiers::NONE), 60, 15, now);
        assert_eq!(
            table_ed.tabs[0].document.source(),
            "| A | B |\n| - | - |\n| ok | world |\n"
        );
    }

    #[test]
    fn clicking_outside_or_pressing_esc_dismisses_menu_without_editing() {
        let mut editor = test_editor("Helo world", &["hello", "world"], None, false);
        let now = Instant::now();
        editor.send(right_click(1, 0), 40, 10, now);
        assert!(editor.context_menu.is_spell_menu());

        // Click outside the menu rect.
        editor.send(left_click(35, 0), 40, 10, now);
        assert!(!editor.context_menu.is_open());
        assert_eq!(editor.tabs[0].document.source(), "Helo world");

        // Re-open and dismiss with Esc.
        editor.send(right_click(1, 0), 40, 10, now);
        assert!(editor.context_menu.is_spell_menu());
        editor.send(key(KeyCode::Esc, KeyModifiers::NONE), 40, 10, now);
        assert!(!editor.context_menu.is_open());
        assert_eq!(editor.tabs[0].document.source(), "Helo world");
    }

    #[test]
    fn replacing_decomposed_nfd_word_replaces_combining_mark_and_max_suggestions_fit() {
        // Decomposed NFD word `cafe\u{0301}x` -> replaced completely by `café`
        // without leaving an orphaned U+0301 combining mark.
        let mut nfd_ed = test_editor("cafe\u{0301}x", &["caf\u{00e9}"], None, false);
        let now = Instant::now();
        nfd_ed.send(right_click(1, 0), 80, 24, now);
        assert!(nfd_ed.context_menu.is_spell_menu());
        nfd_ed.send(key(KeyCode::Enter, KeyModifiers::NONE), 80, 24, now);
        assert_eq!(nfd_ed.tabs[0].document.source(), "caf\u{00e9}");

        // Maximum 8 suggestions + separator + 2 dictionary actions all fit in
        // an 80x24 terminal and allow clicking "Add to dictionary" directly.
        let dir = tempfile::tempdir().unwrap();
        let dict_path = dir.path().join("dictionary.txt");
        let words = [
            "wrd1", "wrd2", "wrd3", "wrd4", "wrd5", "wrd6", "wrd7", "wrd8",
        ];
        let mut full_ed = test_editor("wrdx", &words, Some(dict_path.clone()), false);
        full_ed.send(right_click(1, 0), 80, 24, now);
        assert!(full_ed.context_menu.is_spell_menu());
        let view = full_ed.context_menu.view(80, 24).unwrap();
        assert_eq!(view.rows.len(), 11);
        let add_y = view.rect.y + 1 + 9;
        full_ed.send(left_click(view.rect.x + 2, add_y), 80, 24, now);
        assert!(!full_ed.context_menu.is_open());
        assert_eq!(std::fs::read_to_string(&dict_path).unwrap(), "wrdx\n");
    }

    #[test]
    fn right_click_closes_find_replace_and_release_preserves_scroll_state() {
        let now = Instant::now();

        // 1. Right-clicking the body while Find/Replace is open closes
        //    Find/Replace so stale match offsets cannot corrupt subsequent
        //    edits: an active match selection opens the selection menu, while
        //    an unmatched query (no selection) opens the spelling menu on a
        //    misspelled word.
        let mut find_ed = test_editor("Helo world", &["hello", "world"], None, false);
        find_ed.send(key(KeyCode::Char('h'), KeyModifiers::CONTROL), 80, 24, now);
        for ch in "world".chars() {
            find_ed.send(key(KeyCode::Char(ch), KeyModifiers::NONE), 80, 24, now);
        }
        find_ed.send(key(KeyCode::Tab, KeyModifiers::NONE), 80, 24, now);
        for ch in "earth".chars() {
            find_ed.send(key(KeyCode::Char(ch), KeyModifiers::NONE), 80, 24, now);
        }
        assert!(find_ed.find.is_open());
        // Right-clicking the Find/Replace footer bar must NOT dismiss it.
        find_ed.send(right_click(4, 23), 80, 24, now);
        assert!(find_ed.find.is_open());
        assert!(!find_ed.context_menu.is_open());
        // Right-clicking the document body closes Find/Replace and opens the
        // selection menu because the matched text "world" is selected.
        find_ed.send(right_click(1, 0), 80, 24, now);
        assert!(!find_ed.find.is_open());
        assert!(find_ed.context_menu.is_selection_menu());
        find_ed.send(key(KeyCode::Esc, KeyModifiers::NONE), 80, 24, now);
        find_ed.send(key(KeyCode::Esc, KeyModifiers::NONE), 80, 24, now);
        assert!(find_ed.tabs[0].selection.range().is_empty());

        // With Find open and an unmatched query (no active selection),
        // right-clicking "Helo" closes Find and opens the spelling menu.
        find_ed.send(key(KeyCode::Char('f'), KeyModifiers::CONTROL), 80, 24, now);
        for ch in "missing".chars() {
            find_ed.send(key(KeyCode::Char(ch), KeyModifiers::NONE), 80, 24, now);
        }
        assert!(find_ed.find.is_open());
        assert!(find_ed.tabs[0].selection.range().is_empty());
        find_ed.send(right_click(1, 0), 80, 24, now);
        assert!(!find_ed.find.is_open());
        assert!(find_ed.context_menu.is_spell_menu());
        find_ed.send(key(KeyCode::Enter, KeyModifiers::NONE), 80, 24, now);
        assert_eq!(find_ed.tabs[0].document.source(), "Hello world");

        // Right-clicking the Save As footer bar must NOT dismiss it.
        find_ed.send(key(KeyCode::F(12), KeyModifiers::NONE), 40, 10, now);
        assert!(find_ed.save_as.is_open());
        find_ed.send(right_click(4, 9), 40, 10, now);
        assert!(find_ed.save_as.is_open());
        find_ed.send(key(KeyCode::Esc, KeyModifiers::NONE), 40, 10, now);
        assert!(!find_ed.save_as.is_open());

        // 2. Scrolled viewport stays scrolled across Down+Up when dismissing or
        //    activating a spell menu item.
        let mut lines = String::new();
        for i in 0..30 {
            if i == 10 {
                lines.push_str("Helo world\n");
            } else {
                lines.push_str("ok line\n");
            }
        }
        let mut scroll_ed = test_editor(&lines, &["hello", "world", "ok", "line"], None, false);
        for _ in 0..3 {
            scroll_ed.send(
                Event::Mouse(MouseEvent {
                    kind: MouseEventKind::ScrollDown,
                    column: 0,
                    row: 0,
                    modifiers: KeyModifiers::NONE,
                }),
                40,
                10,
                now,
            );
        }
        assert!(scroll_ed.scrolled);
        assert!(!scroll_ed.follow);
        let top_before = scroll_ed.tabs[0].top;

        // Right-click "Helo" on visible row 1 (line 10 with top at line 9).
        scroll_ed.send(right_click(1, 1), 40, 10, now);
        assert!(scroll_ed.context_menu.is_spell_menu());
        // Click outside menu: Down followed by Up.
        scroll_ed.send(left_click(35, 0), 40, 10, now);
        scroll_ed.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column: 35,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
            40,
            10,
            now,
        );
        assert!(!scroll_ed.context_menu.is_open());
        assert!(scroll_ed.scrolled);
        assert!(!scroll_ed.follow);
        assert_eq!(scroll_ed.tabs[0].top, top_before);

        // Subsequent F7 must keep the scrolled viewport rather than jumping to
        // cursor at line 0.
        scroll_ed.send(key(KeyCode::F(7), KeyModifiers::NONE), 40, 10, now);
        assert!(scroll_ed.scrolled);
        assert!(!scroll_ed.follow);
        assert_eq!(scroll_ed.tabs[0].top, top_before);

        // Toggle spellcheck back on and accept a replacement while scrolled:
        // editing resumes cursor following so the corrected text stays visible.
        scroll_ed.send(key(KeyCode::F(7), KeyModifiers::NONE), 40, 10, now);
        scroll_ed.send(right_click(1, 1), 40, 10, now);
        assert!(scroll_ed.context_menu.is_spell_menu());
        let menu_view = scroll_ed.context_menu.view(40, 10).unwrap();
        scroll_ed.send(
            left_click(menu_view.rect.x + 2, menu_view.rect.y + 1),
            40,
            10,
            now,
        );
        scroll_ed.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column: menu_view.rect.x + 2,
                row: menu_view.rect.y + 1,
                modifiers: KeyModifiers::NONE,
            }),
            40,
            10,
            now,
        );
        assert!(scroll_ed.follow);
        assert!(!scroll_ed.scrolled);
        assert!(scroll_ed.tabs[0].document.source().contains("Hello world"));
    }

    #[test]
    fn incremental_edit_in_leading_fenced_code_clips_no_spell_without_panicking() {
        let initial = "```rust\nlet x = 1;\n```\n\n# Heading\n\nBody\n";
        let mut doc = Document::new(initial.into());
        let _ = doc.tree();
        // Delete one byte inside the leading fenced code block so incremental
        // DocumentTree::apply_edit updates the unchanged suffix.
        let x_pos = initial.find('x').unwrap();
        doc.replace(Selection::at(x_pos + 1), x_pos..x_pos + 1, "", None);
        let text = doc.source();
        let md = markdown::viewport_markdown(
            doc.tree(),
            text,
            0..text.len(),
            usize::MAX,
            usize::MAX,
            None,
            false,
            None,
            &crate::theme::DEFAULT_THEME,
        );
        let mut checker = SpellChecker::with_test_words(["heading", "body"], None);
        let misspellings = super::misspellings_in_window(text, 0, &md.no_spell, &mut checker);
        assert!(misspellings.is_empty(), "got {misspellings:?}");
    }

    #[test]
    fn correcting_shortcut_or_collapsed_reference_link_preserves_target() {
        let now = Instant::now();

        // Shortcut reference link: `[Helo]` -> `[Hello][Helo]` still resolves!
        let shortcut = "[Helo]\n\n[Helo]: https://example.com\n";
        let mut ed = test_editor(shortcut, &["hello"], None, false);
        // Cursor at EOF so `[` and `]` are hidden; column 1 hits "Helo".
        ed.tabs[0].selection = Selection::at(shortcut.len());
        ed.send(right_click(1, 0), 50, 10, now);
        assert!(ed.context_menu.is_spell_menu());
        ed.send(key(KeyCode::Enter, KeyModifiers::NONE), 50, 10, now);
        assert_eq!(
            ed.tabs[0].document.source(),
            "[Hello][Helo]\n\n[Helo]: https://example.com\n"
        );
        let mut syntax = markdown::SyntaxCache::default();
        let parsed = markdown::parse(ed.tabs[0].document.source(), &mut syntax);
        let md = parsed.formats(
            ed.tabs[0].document.source(),
            0..ed.tabs[0].document.source().len(),
            ed.tabs[0].document.source().len(),
            None,
        );
        assert_eq!(md.links.len(), 1);
        assert_eq!(
            md.links[0].target,
            markdown::Target::Url("https://example.com".into())
        );

        // Collapsed reference link: `[See Helo][]` -> `[See Hello][See Helo]`.
        let collapsed = "[See Helo][]\n\n[See Helo]: https://example.com\n";
        let mut col_ed = test_editor(collapsed, &["see", "hello"], None, false);
        col_ed.tabs[0].selection = Selection::at(collapsed.len());
        col_ed.send(right_click(5, 0), 50, 10, now);
        assert!(col_ed.context_menu.is_spell_menu());
        col_ed.send(key(KeyCode::Enter, KeyModifiers::NONE), 50, 10, now);
        assert_eq!(
            col_ed.tabs[0].document.source(),
            "[See Hello][See Helo]\n\n[See Helo]: https://example.com\n"
        );

        // Unresolved bracketed text (no definition) is NOT expanded.
        let plain = "[Helo] world";
        let mut plain_ed = test_editor(plain, &["hello", "world"], None, false);
        plain_ed.send(right_click(2, 0), 50, 10, now);
        assert!(plain_ed.context_menu.is_spell_menu());
        plain_ed.send(key(KeyCode::Enter, KeyModifiers::NONE), 50, 10, now);
        assert_eq!(plain_ed.tabs[0].document.source(), "[Hello] world");
    }

    #[test]
    fn entity_encoded_contractions_and_accents_are_not_split_or_corrupted() {
        let now = Instant::now();
        let text = "isn&apos;t clich&eacute; clich&eacute;x";
        let mut ed = test_editor(text, &["isn't", "in", "clich\u{00e9}"], None, false);

        // Cursor on valid `isn&apos;t`: Alt-. finds no misspelling.
        ed.send(key(KeyCode::Char('.'), KeyModifiers::ALT), 80, 12, now);
        assert!(!ed.context_menu.is_open());
        assert_eq!(ed.tabs[0].document.source(), text);

        // Right-click misspelled `clich&eacute;x` replaces the entire token.
        // Rendered text is `isn't cliché clichéx`, so column 13 hits
        // `clich&eacute;x`.
        let bad_col = "isn't clich\u{00e9} ".chars().count() as u16;
        ed.send(right_click(bad_col, 0), 80, 12, now);
        assert!(ed.context_menu.is_spell_menu());
        ed.send(key(KeyCode::Enter, KeyModifiers::NONE), 80, 12, now);
        assert_eq!(
            ed.tabs[0].document.source(),
            "isn&apos;t clich&eacute; clich\u{00e9}"
        );

        // Combining-mark entity `cafe&#x301;` is kept whole and recognized
        // against NFC `"café"`; `cafe&#x301;x` replaces the entire range
        // including `&#x301;` without duplicating the accent.
        let comb = "cafe&#x301; cafe&#x301;x";
        let mut comb_ed = test_editor(comb, &["caf\u{00e9}"], None, false);
        comb_ed.send(right_click(1, 0), 80, 12, now);
        assert!(!comb_ed.context_menu.is_spell_menu());
        assert!(comb_ed.context_menu.is_general_menu());
        let bad_comb = comb.find("cafe&#x301;x").unwrap() as u16;
        comb_ed.send(right_click(bad_comb, 0), 80, 12, now);
        assert!(comb_ed.context_menu.is_spell_menu());
        comb_ed.send(key(KeyCode::Enter, KeyModifiers::NONE), 80, 12, now);
        assert_eq!(comb_ed.tabs[0].document.source(), "cafe&#x301; caf\u{00e9}");

        // Collapsed `<details>` block skips hidden misspellings during layout.
        let details = "<details>\n<summary>Info</summary>\n\nhiddenwrd\n</details>\n\nviswrd\n";
        let preview = markdown::test_tree(details);
        let rope = crop::Rope::from(details);
        let view = View {
            width: 60,
            height: 20,
            kitty: false,
            explicit_width: false,
            prose: crate::layout::ProseMode::FullWidth,
        };
        let open = std::collections::HashMap::new();
        let window = view.window_with_state(&rope, &preview, details.len(), None, &open);
        let details_ctx = crate::layout::DetailsContext {
            open: &open,
            revealed: None,
        };
        let mut checker = SpellChecker::with_test_words(["info"], None);
        let page = view.page_with_state(
            &window,
            &preview,
            Selection::at(details.len()),
            Default::default(),
            None,
            Some(&details_ctx),
            Some(&mut checker),
        );
        let found: Vec<&str> = page
            .misspellings
            .iter()
            .map(|r| &details[r.clone()])
            .collect();
        assert_eq!(found, vec!["viswrd"]);
    }

    #[test]
    fn escaped_prose_inline_html_code_and_f1_help_shortcut_work_end_to_end() {
        let now = Instant::now();

        // Backslash-escaped intra-word punctuation stays spellable end-to-end:
        // `isnn\'t` and `well\-mispelled` are underlined and replaceable, while
        // valid `isn\'t` and identifier `foo\_bar` are not flagged.
        let escaped = r"isn\'t isnn\'t well\-mispelled foo\_bar";
        let mut ed = test_editor(escaped, &["isn't", "well", "misspelled"], None, false);
        let preview = markdown::test_tree(escaped);
        let rope = crop::Rope::from(escaped);
        let view = View {
            width: 80,
            height: 10,
            kitty: false,
            explicit_width: false,
            prose: crate::layout::ProseMode::FullWidth,
        };
        let window = view.window(&rope, &preview, 0);
        let page = view.page_with_state(
            &window,
            &preview,
            Selection::at(0),
            Default::default(),
            None,
            None,
            Some(&mut ed.spell),
        );
        let bad: Vec<&str> = page
            .misspellings
            .iter()
            .map(|r| &escaped[r.clone()])
            .collect();
        assert_eq!(bad, vec![r"isnn\'t", "mispelled"]);

        // Alt-. on `isnn\'t` offers `isn't` and replaces the full escaped
        // token.
        ed.tabs[0].selection = Selection::at(escaped.find(r"isnn\'t").unwrap() + 1);
        ed.send(key(KeyCode::Char('.'), KeyModifiers::ALT), 80, 10, now);
        assert!(ed.context_menu.is_spell_menu());
        ed.send(key(KeyCode::Enter, KeyModifiers::NONE), 80, 10, now);
        assert_eq!(
            ed.tabs[0].document.source(),
            r"isn\'t isn't well\-mispelled foo\_bar"
        );

        // Alt-. on `mispelled` inside `well\-mispelled` fixes only the bad
        // segment and preserves `well\-`.
        let pos = ed.tabs[0].document.source().find("mispelled").unwrap() + 1;
        ed.tabs[0].selection = Selection::at(pos);
        ed.send(key(KeyCode::Char('.'), KeyModifiers::ALT), 80, 10, now);
        assert!(ed.context_menu.is_spell_menu());
        // Pressing F1 while the spelling menu is open closes it and opens help.
        ed.send(key(KeyCode::F(1), KeyModifiers::NONE), 80, 10, now);
        assert!(!ed.context_menu.is_open());
        assert!(ed.help.is_open());
        ed.send(key(KeyCode::Esc, KeyModifiers::NONE), 80, 10, now);
        assert!(!ed.help.is_open());

        ed.send(key(KeyCode::Char('.'), KeyModifiers::ALT), 80, 10, now);
        assert!(ed.context_menu.is_spell_menu());
        ed.send(key(KeyCode::Enter, KeyModifiers::NONE), 80, 10, now);
        assert_eq!(
            ed.tabs[0].document.source(),
            r"isn\'t isn't well\-misspelled foo\_bar"
        );

        // Inline HTML `<code>` and `<pre>` contents are excluded from
        // spellchecking while surrounding prose is still checked.
        let html_code = "Here <code>mispelled</code> and <pre>badpre</pre> plus mispelled";
        let mut code_ed = test_editor(
            html_code,
            &["here", "and", "plus", "misspelled"],
            None,
            false,
        );
        let code_preview = markdown::test_tree(html_code);
        let code_rope = crop::Rope::from(html_code);
        let code_window = view.window(&code_rope, &code_preview, 0);
        let code_page = view.page_with_state(
            &code_window,
            &code_preview,
            Selection::at(0),
            Default::default(),
            None,
            None,
            Some(&mut code_ed.spell),
        );
        let code_bad: Vec<(usize, &str)> = code_page
            .misspellings
            .iter()
            .map(|r| (r.start, &html_code[r.clone()]))
            .collect();
        let trailing = html_code.rfind("mispelled").unwrap();
        assert_eq!(code_bad, vec![(trailing, "mispelled")]);

        // Alt-. inside `<code>mispelled</code>` does not open the spell menu.
        let inside_code = html_code.find("mispelled").unwrap() + 1;
        code_ed.tabs[0].selection = Selection::at(inside_code);
        code_ed.send(key(KeyCode::Char('.'), KeyModifiers::ALT), 80, 10, now);
        assert!(!code_ed.context_menu.is_open());

        // `<summary>` inside `<pre>`, `<script>`, or comments is suppressed,
        // while real `<details><summary>` prose is still checked (excluding
        // nested `<code>`).
        let summary_html = "\
<pre><summary>badpre</summary></pre>

<script>const s = \"<summary>badjs</summary>\";</script>

<!-- <summary>badcomment</summary> -->

<details>
<summary>A <code>badcode</code> badsum</summary>
hiddenbody
</details>
";
        let mut sum_syntax = markdown::SyntaxCache::default();
        let sum_index = markdown::parse(summary_html, &mut sum_syntax);
        let mut sum_checker = SpellChecker::with_test_words(["a"], None);
        let sum_bad: Vec<&str> =
            super::misspellings_in_window(summary_html, 0, sum_index.no_spell(), &mut sum_checker)
                .into_iter()
                .map(|r| &summary_html[r])
                .collect();
        assert_eq!(sum_bad, vec!["badsum"]);

        // Words split by inline Markdown or HTML formatting do not trigger
        // false fragment misspellings, while complete formatted words and
        // words after `<br>` are still checked and replaceable.
        let split_doc = "**H**ello un*believ*able <b>H</b>ello **isn**'t **they**'re \
                         2<sup>nd</sup> **helo** well-**mispelled** foo<br>badbr";
        let mut split_ed = test_editor(
            split_doc,
            &[
                "hello",
                "unbelievable",
                "isn't",
                "they're",
                "well",
                "misspelled",
                "foo",
            ],
            None,
            false,
        );
        let split_preview = markdown::test_tree(split_doc);
        let split_rope = crop::Rope::from(split_doc);
        let split_window = view.window(&split_rope, &split_preview, 0);
        let split_page = view.page_with_state(
            &split_window,
            &split_preview,
            Selection::at(0),
            Default::default(),
            None,
            None,
            Some(&mut split_ed.spell),
        );
        let split_bad: Vec<&str> = split_page
            .misspellings
            .iter()
            .map(|r| &split_doc[r.clone()])
            .collect();
        assert_eq!(split_bad, vec!["helo", "mispelled", "badbr"]);

        // Clicking "Add to dictionary" when saving fails keeps the error
        // message visible even after the matching Left mouse-up release.
        let dir = tempfile::tempdir().unwrap();
        let mut fail_ed = test_editor(
            "florb word",
            &["word"],
            Some(dir.path().to_path_buf()),
            false,
        );
        fail_ed.send(right_click(1, 0), 60, 12, now);
        assert!(fail_ed.context_menu.is_spell_menu());
        let menu_view = fail_ed.context_menu.view(60, 12).unwrap();
        // No suggestions: row 0 is "(No suggestions)", row 1 is separator,
        // row 2 is "Add to dictionary".
        let add_x = menu_view.rect.x + 2;
        let add_y = menu_view.rect.y + 1 + 2;
        fail_ed.send(left_click(add_x, add_y), 60, 12, now);
        assert!(!fail_ed.context_menu.is_open());
        assert!(
            fail_ed.message().contains("save failed"),
            "expected save failure warning, got: {:?}",
            fail_ed.message()
        );
        fail_ed.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column: add_x,
                row: add_y,
                modifiers: KeyModifiers::NONE,
            }),
            60,
            12,
            now,
        );
        assert!(
            fail_ed.message().contains("save failed"),
            "mouse release must preserve save failure warning, got: {:?}",
            fail_ed.message()
        );
    }
}
