use std::ops::Range;

use crop::Rope;

use super::Editor;
use crate::layout;
use crate::tabs::Tab;

impl Editor {
    pub(crate) fn apply_pending_open_error(&mut self) {
        if self.is_dragging() {
            return;
        }
        // Keep active modal footers and foreground status messages (such as a
        // save failure) visible instead of consuming a deferred background
        // image error before the user sees them.
        if self.conflict.is_none()
            && self.confirm.is_none()
            && !self.has_modal_overlay()
            && self.message.is_empty()
            && let Some(err) = self.images.take_open_error()
        {
            self.message = format!(" Cannot open image: {err}");
        }
    }

    #[cfg(test)]
    pub(crate) fn poll_async_image_updates(&mut self) {
        if self.is_dragging() {
            return;
        }
        self.images.poll_finished();
        self.apply_pending_open_error();
    }
}

pub(crate) fn contains_blank_line(text: &str) -> bool {
    let mut lines = text.split('\n');
    let Some(_) = lines.next() else {
        return false;
    };
    let mut iter = lines.peekable();
    while let Some(line) = iter.next() {
        // A whitespace-only line followed by another newline creates a blank
        // line that splits a Markdown paragraph (and any enclosing `$$` math
        // block).
        if iter.peek().is_some() && line.trim_matches([' ', '\t', '\r']).is_empty() {
            return true;
        }
    }
    false
}

pub(crate) fn update_stable_preview(
    preview: &mut Option<layout::StableBlockPreview>,
    range: &Range<usize>,
    inserted: &str,
    before: &Rope,
) {
    let Some(active) = preview.as_mut() else {
        return;
    };
    if range.start < active.line_start
        || range.end > active.line_end
        || (range.start == active.line_start && range.end == active.line_end)
    {
        *preview = None;
        return;
    }
    let has_newline = inserted.contains(['\r', '\n'])
        || before
            .byte_slice(range.clone())
            .chunks()
            .any(|c| c.contains(['\r', '\n']));
    if has_newline {
        if !matches!(active.source, layout::StablePreviewSource::Math(_)) {
            *preview = None;
            return;
        }
        // Keep math previews alive across line-break edits strictly inside the
        // block, while clearing if a newline is added outside its outer edges
        // or introduces a blank line that breaks the Markdown paragraph.
        let touches_outer_edge = (range.start == active.line_start
            && inserted.starts_with(['\r', '\n']))
            || (range.end == active.line_end && inserted.ends_with(['\r', '\n']));
        if touches_outer_edge {
            *preview = None;
            return;
        }
        let mut updated = String::with_capacity(
            active.line_end - active.line_start - range.len() + inserted.len(),
        );
        for chunk in before.byte_slice(active.line_start..range.start).chunks() {
            updated.push_str(chunk);
        }
        updated.push_str(inserted);
        for chunk in before.byte_slice(range.end..active.line_end).chunks() {
            updated.push_str(chunk);
        }
        if contains_blank_line(&updated) {
            *preview = None;
            return;
        }
    }
    active.line_end = active.line_end - range.len() + inserted.len();
}

pub(crate) fn sync_tab_image_state(
    tab: &mut Tab,
    page: &layout::Page<'_>,
) {
    if tab.selection.drag_reveal.is_some() || !page.contains_cursor {
        return;
    }
    // Preserve an active multi-line stable preview when scrolling leaves part
    // of its source range outside the layout window so plan_images could not
    // evaluate it.
    let keep_partial_stable = tab.stable_image_preview.as_ref().is_some_and(|stable| {
        (stable.line_start..=stable.line_end).contains(&tab.selection.cursor)
            && (stable.line_start < page.start || stable.line_end > page.start + page.source.len())
    });
    if !keep_partial_stable {
        tab.stable_image_preview = page.active_block_preview.clone();
    }
    if let Some(start) = tab.revealed_inline_image
        && !page.keeps_inline_reveal(start, tab.selection.cursor)
    {
        tab.revealed_inline_image = None;
    }
    if let Some(start) = tab.revealed_details
        && !page.keeps_details_reveal(start, tab.selection.cursor)
    {
        tab.revealed_details = None;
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
    fn block_image_keeps_stable_preview_height_while_editing_path() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let dir = tempfile::tempdir().unwrap();
        write_test_png(
            &dir.path().join("diagram.png"),
            200,
            100,
            [10, 200, 30, 255],
        );
        let text = "![Arch](diagram.png)\nnext";
        let doc_path = dir.path().join("note.md");
        let mut editor =
            crate::editor::Editor::new(vec![Tab::new(doc_path, Document::new(text.into()))], true);
        editor.images = crate::images::ImageStore::synchronous();
        // Place cursor right after 'g' in "diagram.png".
        let after_g = text.find("png)").unwrap() + 3;
        editor.tabs[0].selection = Selection::at(after_g);
        let now = Instant::now();

        // First send populates stable_image_preview while cursor is on the
        // valid image line.
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE)),
            60,
            21,
            now,
        );
        assert_eq!(
            editor.tabs[0].document.source(),
            "![Arch](diagram.pn)\nnext"
        );

        let view = crate::layout::View {
            width: 60,
            height: 20,
            kitty: true,
            explicit_width: true,
            prose: crate::layout::ProseMode::FullWidth,
        };
        let tab = &editor.tabs[0];
        let index = tab.document.preview(&mut editor.syntax);
        let window = view.window(&tab.document.text, index, tab.selection.cursor);
        let mut ctx = crate::layout::ImageContext {
            store: &mut editor.images,
            base_dir: tab.path.as_deref().and_then(std::path::Path::parent),
            cell: editor.cell,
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
        // Source row + 5 stable slice rows + 1 Missing caption row + "next" = 8
        // rows (no jump).
        assert_eq!(page.rows.len(), 8);
        assert!(matches!(
            page.rows[1].block_image,
            Some(crate::layout::BlockImageRow::Slice {
                stale: true,
                total_rows: 5,
                ..
            })
        ));
        assert!(matches!(
            &page.rows[6].block_image,
            Some(crate::layout::BlockImageRow::Label {
                kind: crate::layout::ImageLabelKind::Missing,
                ..
            })
        ));

        // Moving cursor to "next" while broken collapses to a 1-row Missing
        // notice.
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)),
            60,
            21,
            now,
        );
        let tab = &editor.tabs[0];
        let index = tab.document.preview(&mut editor.syntax);
        let window = view.window(&tab.document.text, index, tab.selection.cursor);
        let mut ctx = crate::layout::ImageContext {
            store: &mut editor.images,
            base_dir: tab.path.as_deref().and_then(std::path::Path::parent),
            cell: editor.cell,
            revealed_inline: tab.revealed_inline_image,
            stable_preview: tab.stable_image_preview.as_ref(),
            kitty_graphics: true,
            theme: crate::terminal::TerminalTheme::Dark,
        };
        let collapsed = view.page_with_images(
            &window,
            index,
            tab.selection,
            Default::default(),
            Some(&mut ctx),
        );
        assert_eq!(collapsed.rows.len(), 2);
        assert!(matches!(
            &collapsed.rows[0].block_image,
            Some(crate::layout::BlockImageRow::Label {
                kind: crate::layout::ImageLabelKind::Missing,
                ..
            })
        ));
    }

    #[test]
    fn deleting_image_line_invalidates_stable_preview_and_empty_selection_does_not_highlight() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let dir = tempfile::tempdir().unwrap();
        write_test_png(&dir.path().join("valid.png"), 100, 60, [20, 80, 140, 255]);
        let text = "![Valid](valid.png)\n![Missing](missing.png)";
        let doc_path = dir.path().join("note.md");
        let mut editor =
            crate::editor::Editor::new(vec![Tab::new(doc_path, Document::new(text.into()))], true);
        editor.images = crate::images::ImageStore::synchronous();
        let now = Instant::now();

        // Move caret strictly inside the first image with an empty selection:
        // must NOT highlight.
        editor.tabs[0].selection = Selection::at(4);
        let view = crate::layout::View {
            width: 60,
            height: 20,
            kitty: true,
            explicit_width: true,
            prose: crate::layout::ProseMode::FullWidth,
        };
        {
            let tab = &editor.tabs[0];
            let index = tab.document.preview(&mut editor.syntax);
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
            assert!(matches!(
                page.rows[1].block_image,
                Some(crate::layout::BlockImageRow::Slice {
                    selected: false,
                    ..
                })
            ));
            assert!(matches!(
                &page.rows[4].block_image,
                Some(crate::layout::BlockImageRow::Label {
                    selected: false,
                    ..
                })
            ));
        }

        // Populate stable_image_preview on line 0, then select line 0 + newline
        // and delete it.
        let first_line_with_nl = text.find('\n').unwrap() + 1;
        editor.tabs[0].selection = Selection {
            anchor: first_line_with_nl,
            cursor: 0,
            drag_reveal: None,
        };
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Delete, KeyModifiers::NONE)),
            60,
            21,
            now,
        );
        assert_eq!(editor.tabs[0].document.source(), "![Missing](missing.png)");
        assert!(editor.tabs[0].stable_image_preview.is_none());

        let tab = &editor.tabs[0];
        let index = tab.document.preview(&mut editor.syntax);
        let window = view.window(&tab.document.text, index, tab.selection.cursor);
        let mut ctx = crate::layout::ImageContext {
            store: &mut editor.images,
            base_dir: tab.path.as_deref().and_then(std::path::Path::parent),
            cell: editor.cell,
            revealed_inline: None,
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
        // Missing image must NOT inherit valid.png's 3-row slice preview.
        assert_eq!(page.rows.len(), 2);
        assert!(matches!(
            &page.rows[1].block_image,
            Some(crate::layout::BlockImageRow::Label {
                kind: crate::layout::ImageLabelKind::Missing,
                ..
            })
        ));
    }

    #[test]
    fn async_loading_image_retains_dimensions_when_path_edited_before_decode_completes() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let dir = tempfile::tempdir().unwrap();
        write_test_png(&dir.path().join("slow.png"), 100, 80, [10, 50, 90, 255]);
        let text = "![Slow](slow.png)\nnext";
        let doc_path = dir.path().join("note.md");
        // Use real asynchronous ImageStore (not synchronous) and never
        // poll_finished.
        let mut editor =
            crate::editor::Editor::new(vec![Tab::new(doc_path, Document::new(text.into()))], true);
        let after_g = text.find("png)").unwrap() + 3;
        editor.tabs[0].selection = Selection::at(after_g);
        let now = Instant::now();

        // First send triggers Loading (header says 100x80 -> 4 rows) and
        // backspaces 'g'.
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE)),
            60,
            20,
            now,
        );
        assert_eq!(editor.tabs[0].document.source(), "![Slow](slow.pn)\nnext");
        let stable = editor.tabs[0]
            .stable_image_preview
            .as_ref()
            .expect("loading preview dimensions retained");
        assert_eq!((stable.cols, stable.rows), (10, 4));
    }

    #[test]
    fn typing_text_after_standalone_image_discards_stale_block_preview() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let dir = tempfile::tempdir().unwrap();
        let img = image::RgbaImage::from_pixel(80, 60, image::Rgba([30, 120, 40, 255]));
        img.save(dir.path().join("pic.png")).unwrap();

        let source = "![Pic](pic.png)".to_string();
        let end = source.len();
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new(dir.path().join("note.md"), Document::new(source))],
            true,
        );
        editor.images = crate::images::ImageStore::synchronous();
        editor.tabs[0].selection = Selection::at(end);
        let now = Instant::now();

        // First frame establishes stable_image_preview for the standalone
        // block.
        editor.send(Event::Paste(" text".into()), 60, 12, now);
        // Run one more layout pass (via an ignored key) to sync tab image state
        // after the edit turned the standalone image into an inline image.
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            60,
            12,
            now,
        );

        assert_eq!(editor.tabs[0].document.source(), "![Pic](pic.png) text");
        assert!(
            editor.tabs[0].stable_image_preview.is_none(),
            "stale block preview must be cleared once image becomes inline"
        );

        let view = crate::layout::View {
            width: 60,
            height: 11,
            kitty: true,
            explicit_width: true,
            prose: crate::layout::ProseMode::FullWidth,
        };
        let index = editor.tabs[0].document.preview(&mut editor.syntax);
        let window = view.window(&editor.tabs[0].document.text, index, 0);
        let mut ctx = crate::layout::ImageContext {
            store: &mut editor.images,
            base_dir: Some(dir.path()),
            cell: editor.cell,
            revealed_inline: editor.tabs[0].revealed_inline_image,
            stable_preview: editor.tabs[0].stable_image_preview.as_ref(),
            kitty_graphics: true,
            theme: crate::terminal::TerminalTheme::Dark,
        };
        let page = view.page_with_images(
            &window,
            index,
            editor.tabs[0].selection,
            crate::find::Highlights::default(),
            Some(&mut ctx),
        );
        assert!(
            page.rows.iter().all(|r| r.block_image.is_none()),
            "no stale block preview rows may appear alongside an inline image"
        );
        assert_eq!(page.rows[0].inline_images.len(), 1);
    }

    #[test]
    fn mouse_gesture_defers_async_image_completion_until_release() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;
        use crate::terminal::event::MouseButton;
        use crate::terminal::event::MouseEvent;
        use crate::terminal::event::MouseEventKind;

        let dir = tempfile::tempdir().unwrap();
        let img = image::RgbaImage::from_pixel(40, 40, image::Rgba([20, 120, 200, 255]));
        img.save(dir.path().join("x.png")).unwrap();

        let source = "![x](x.png)\n\nAfter".to_string();
        let after_offset = source.find("After").unwrap();
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new(dir.path().join("note.md"), Document::new(source))],
            true,
        );
        // Start with cursor on "After" so the image is collapsed and shows the
        // "Loading x..." caption (width 12) before async decoding finishes,
        // then shrinks to "x" (width 1) once decoded.
        editor.tabs[0].selection = Selection::at(after_offset);
        let now = Instant::now();

        // Find the caption row dynamically on the first async layout pass by
        // computing the image's block rows (40x40 at 10x20 cell = 2 slice rows,
        // so row 2 is the caption row).
        editor.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 8,
                row: 2,
                modifiers: KeyModifiers::NONE,
            }),
            60,
            12,
            now,
        );
        assert!(editor.tabs[0].selection.drag_reveal.is_some());
        assert_eq!(editor.tabs[0].selection.anchor, 0);
        assert_eq!(editor.tabs[0].selection.cursor, 0);

        // Wait long enough for the tiny 40x40 PNG to finish decoding on the
        // worker thread while the mouse button is still pressed.
        let deadline = Instant::now() + Duration::from_secs(5);
        while editor.images.queued_decode_count() > 0 {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(40));

        // Releasing at column 8 on the same caption row must still resolve
        // against "Loading x..." (placing the cursor at 0 with an empty
        // selection instead of selecting 0..11 because the caption shrank to
        // "x").
        editor.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column: 8,
                row: 2,
                modifiers: KeyModifiers::NONE,
            }),
            60,
            12,
            now,
        );
        assert_eq!(editor.tabs[0].selection, Selection::at(0));
        assert!(editor.tabs[0].selection.drag_reveal.is_none());

        // Once released, the next frame drains the completed decode
        // immediately.
        let deadline = Instant::now() + Duration::from_secs(5);
        while editor.images.has_pending() {
            editor.send(
                Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
                60,
                12,
                now,
            );
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!editor.images.has_pending());
    }

    #[test]
    fn indenting_standalone_image_into_code_block_discards_stable_preview() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let dir = tempfile::tempdir().unwrap();
        let img = image::RgbaImage::from_pixel(80, 60, image::Rgba([60, 80, 140, 255]));
        img.save(dir.path().join("pic.png")).unwrap();

        let source = "![Pic](pic.png)".to_string();
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new(dir.path().join("note.md"), Document::new(source))],
            true,
        );
        editor.images = crate::images::ImageStore::synchronous();
        editor.tabs[0].selection = Selection::at(0);
        let now = Instant::now();

        // First frame establishes stable_image_preview, then pastes 4 spaces to
        // convert the standalone image into an indented code block.
        editor.send(Event::Paste("    ".into()), 60, 12, now);
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            60,
            12,
            now,
        );

        assert_eq!(editor.tabs[0].document.source(), "    ![Pic](pic.png)");
        assert!(editor.tabs[0].stable_image_preview.is_none());

        let view = crate::layout::View {
            width: 60,
            height: 11,
            kitty: true,
            explicit_width: true,
            prose: crate::layout::ProseMode::FullWidth,
        };
        let index = editor.tabs[0].document.preview(&mut editor.syntax);
        let window = view.window(&editor.tabs[0].document.text, index, 0);
        let mut ctx = crate::layout::ImageContext {
            store: &mut editor.images,
            base_dir: Some(dir.path()),
            cell: editor.cell,
            revealed_inline: editor.tabs[0].revealed_inline_image,
            stable_preview: editor.tabs[0].stable_image_preview.as_ref(),
            kitty_graphics: true,
            theme: crate::terminal::TerminalTheme::Dark,
        };
        let page = view.page_with_images(
            &window,
            index,
            editor.tabs[0].selection,
            crate::find::Highlights::default(),
            Some(&mut ctx),
        );
        assert!(page.rows.iter().all(|r| r.block_image.is_none()));
    }

    #[test]
    fn resizing_viewport_or_cell_size_invalidates_stable_block_preview() {
        let dir = tempfile::tempdir().unwrap();
        image::RgbaImage::from_pixel(160, 80, image::Rgba([40, 120, 200, 255]))
            .save(dir.path().join("pic.png"))
            .unwrap();

        let mut cache = crate::markdown::SyntaxCache::default();
        let mut store = crate::images::ImageStore::synchronous();
        let source = "![Pic](pic.png)";
        let cell = crate::images::CellSize::default();

        // Establish a stable block preview at (60, 12) with default cell size.
        let stable = {
            let mut ctx = crate::layout::ImageContext {
                store: &mut store,
                base_dir: Some(dir.path()),
                cell,
                revealed_inline: None,
                stable_preview: None,
                kitty_graphics: true,
                theme: crate::terminal::TerminalTheme::Dark,
            };
            let page = crate::layout::layout_with_images(
                source,
                Selection::at(source.len()),
                crate::find::Highlights::default(),
                60,
                12,
                true,
                &mut cache,
                Some(&mut ctx),
            );
            page.active_block_preview
                .clone()
                .expect("stable preview established")
        };

        // Break the path while keeping the same viewport and cell size: stable
        // preview retains the old geometry.
        let broken = "![Pic](pix.png)";
        {
            let mut ctx = crate::layout::ImageContext {
                store: &mut store,
                base_dir: Some(dir.path()),
                cell,
                revealed_inline: None,
                stable_preview: Some(&stable),
                kitty_graphics: true,
                theme: crate::terminal::TerminalTheme::Dark,
            };
            let page = crate::layout::layout_with_images(
                broken,
                Selection::at(broken.len()),
                crate::find::Highlights::default(),
                60,
                12,
                true,
                &mut cache,
                Some(&mut ctx),
            );
            assert!(page.active_block_preview.is_some());
        }

        // Narrow the terminal: stale geometry must be invalidated instead of
        // stretching the old image into clamped columns.
        {
            let mut ctx = crate::layout::ImageContext {
                store: &mut store,
                base_dir: Some(dir.path()),
                cell,
                revealed_inline: None,
                stable_preview: Some(&stable),
                kitty_graphics: true,
                theme: crate::terminal::TerminalTheme::Dark,
            };
            let page = crate::layout::layout_with_images(
                broken,
                Selection::at(broken.len()),
                crate::find::Highlights::default(),
                20,
                12,
                true,
                &mut cache,
                Some(&mut ctx),
            );
            assert!(page.active_block_preview.is_none());
        }

        // Keep the same character grid (60, 12) but change pixel cell size:
        // stale geometry must also be invalidated.
        {
            let mut ctx = crate::layout::ImageContext {
                store: &mut store,
                base_dir: Some(dir.path()),
                cell: crate::images::CellSize {
                    width: 14,
                    height: 28,
                },
                revealed_inline: None,
                stable_preview: Some(&stable),
                kitty_graphics: true,
                theme: crate::terminal::TerminalTheme::Dark,
            };
            let page = crate::layout::layout_with_images(
                broken,
                Selection::at(broken.len()),
                crate::find::Highlights::default(),
                60,
                12,
                true,
                &mut cache,
                Some(&mut ctx),
            );
            assert!(page.active_block_preview.is_none());
        }

        // Changing the document's base directory (for example via Save As into
        // a directory where the relative image does not exist) must also
        // invalidate the old stable preview rather than reusing the previous
        // directory's pixels.
        let other_dir = tempfile::tempdir().unwrap();
        {
            let mut ctx = crate::layout::ImageContext {
                store: &mut store,
                base_dir: Some(other_dir.path()),
                cell,
                revealed_inline: None,
                stable_preview: Some(&stable),
                kitty_graphics: true,
                theme: crate::terminal::TerminalTheme::Dark,
            };
            let page = crate::layout::layout_with_images(
                source,
                Selection::at(source.len()),
                crate::find::Highlights::default(),
                60,
                12,
                true,
                &mut cache,
                Some(&mut ctx),
            );
            assert!(page.active_block_preview.is_none());
            assert!(page.rows.iter().all(|r| !matches!(
                r.block_image,
                Some(crate::layout::BlockImageRow::Slice { .. })
            )));
        }
    }

    #[test]
    fn mouse_drag_freezes_image_geometry_when_missing_file_appears_mid_gesture() {
        use crate::terminal::event::Event;
        use crate::terminal::event::MouseButton;
        use crate::terminal::event::MouseEvent;
        use crate::terminal::event::MouseEventKind;

        let dir = tempfile::tempdir().unwrap();
        let source = "![Missing](new.png)\n\nTarget line".to_string();
        let target_start = source.find("Target").unwrap();
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new(dir.path().join("note.md"), Document::new(source))],
            true,
        );
        editor.images = crate::images::ImageStore::synchronous();
        editor.tabs[0].selection = Selection::at(target_start);
        let now = Instant::now();

        // Before new.png exists: row 0 is the 1-row missing placeholder, row 1
        // is blank, row 2 is "Target line". Start dragging across "Target
        // line".
        editor.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 0,
                row: 2,
                modifiers: KeyModifiers::NONE,
            }),
            60,
            15,
            now,
        );
        assert!(editor.tabs[0].selection.drag_reveal.is_some());

        // Create a tall PNG on disk mid-drag. Without gesture freezing, row 0
        // would expand into multiple preview rows and push "Target line" off
        // row 2.
        image::RgbaImage::from_pixel(120, 100, image::Rgba([20, 130, 80, 255]))
            .save(dir.path().join("new.png"))
            .unwrap();

        editor.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Drag(MouseButton::Left),
                column: 6,
                row: 2,
                modifiers: KeyModifiers::NONE,
            }),
            60,
            15,
            now,
        );
        editor.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column: 6,
                row: 2,
                modifiers: KeyModifiers::NONE,
            }),
            60,
            15,
            now,
        );
        assert_eq!(
            editor.tabs[0].selection.range(),
            target_start..target_start + 6
        );
    }

    #[test]
    fn incomplete_multiline_image_longer_than_margin_retains_stable_preview() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let dir = tempfile::tempdir().unwrap();
        image::RgbaImage::from_pixel(80, 60, image::Rgba([30, 140, 90, 255]))
            .save(dir.path().join("pic.png"))
            .unwrap();

        // Build a 25-line standalone HTML <img> (longer than margin = height +
        // 4 = 10 when body height = 6).
        let mut source = String::from("<img\n");
        for i in 0..23 {
            source.push_str(&format!("  data-line-{i}=\"{i}\"\n"));
        }
        source.push_str("  src=\"pic.png\">");
        let end = source.len();

        let mut editor = crate::editor::Editor::new(
            vec![Tab::new(dir.path().join("note.md"), Document::new(source))],
            true,
        );
        editor.images = crate::images::ImageStore::synchronous();
        editor.tabs[0].selection = Selection::at(end);
        let now = Instant::now();

        // First frame establishes stable_image_preview across all 25 lines,
        // then Backspace deletes the closing `>` so the image disappears from
        // the Markdown index.
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE)),
            60,
            7,
            now,
        );
        // Run one more frame to sync tab state after the edit.
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            60,
            7,
            now,
        );
        assert!(
            editor.tabs[0].stable_image_preview.is_some(),
            "stable preview must survive when incomplete multiline image exceeds layout margin"
        );
    }

    #[test]
    fn incomplete_multiline_image_retains_stable_preview_when_scrolled_partially_offscreen() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;
        use crate::terminal::event::MouseEvent;
        use crate::terminal::event::MouseEventKind;

        let dir = tempfile::tempdir().unwrap();
        image::RgbaImage::from_pixel(80, 60, image::Rgba([30, 140, 90, 255]))
            .save(dir.path().join("pic.png"))
            .unwrap();

        // 25-line standalone HTML <img> followed by trailing lines so the user
        // can scroll the top of the incomplete <img> out of the window while
        // keeping the cursor at its last line inside the window.
        let mut source = String::from("<img\n");
        for i in 0..23 {
            source.push_str(&format!("  data-line-{i}=\"{i}\"\n"));
        }
        source.push_str("  src=\"pic.png\">");
        let img_end = source.len();
        for i in 0..40 {
            source.push_str(&format!("\ntrailing line {i}"));
        }

        let mut editor = crate::editor::Editor::new(
            vec![Tab::new(dir.path().join("note.md"), Document::new(source))],
            true,
        );
        editor.images = crate::images::ImageStore::synchronous();
        editor.tabs[0].selection = Selection::at(img_end);
        let now = Instant::now();

        // Delete `>` to make the <img> temporarily incomplete and establish
        // `stable_image_preview`.
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE)),
            60,
            7,
            now,
        );
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            60,
            7,
            now,
        );
        assert!(editor.tabs[0].stable_image_preview.is_some());

        // Scroll down several wheel steps so line 0 of the <img> leaves the
        // layout window while the cursor on line 24 stays inside the window.
        for _ in 0..4 {
            editor.send(
                Event::Mouse(MouseEvent {
                    kind: MouseEventKind::ScrollDown,
                    column: 5,
                    row: 2,
                    modifiers: KeyModifiers::NONE,
                }),
                60,
                7,
                now,
            );
        }
        assert!(
            editor.tabs[0].stable_image_preview.is_some(),
            "scrolling top of incomplete multiline image offscreen must not drop stable preview"
        );

        // Scroll further down so the top of the viewport sits on the first line
        // AFTER the 25-line incomplete <img> (focus outside stable range), then
        // verify the layout window still extends over the intersecting stable
        // range and renders its preview rows so scrolling back up does not skip
        // the preview.
        for _ in 0..4 {
            editor.send(
                Event::Mouse(MouseEvent {
                    kind: MouseEventKind::ScrollDown,
                    column: 5,
                    row: 2,
                    modifiers: KeyModifiers::NONE,
                }),
                60,
                7,
                now,
            );
        }
        let stable = editor.tabs[0]
            .stable_image_preview
            .clone()
            .expect("stable preview should stay active");
        let first_trailing = editor.tabs[0]
            .document
            .source()
            .find("trailing line 0")
            .unwrap();
        let view = crate::layout::View {
            width: 60,
            height: 6,
            kitty: true,
            explicit_width: true,
            prose: crate::layout::ProseMode::FullWidth,
        };
        let index = editor.tabs[0].document.preview(&mut editor.syntax);
        // Focus on the first line after the incomplete <img> (outside stable
        // range).
        let win = view.window_with_stable(
            &editor.tabs[0].document.text,
            index,
            first_trailing,
            Some(&stable),
        );
        assert!(
            win.start <= stable.line_start && win.start + win.text.len() >= stable.line_end,
            "window intersecting stable preview must extend over the full stable range"
        );
        let mut img_ctx = crate::layout::ImageContext {
            store: &mut editor.images,
            base_dir: Some(dir.path()),
            cell: editor.cell,
            revealed_inline: None,
            stable_preview: Some(&stable),
            kitty_graphics: true,
            theme: crate::terminal::TerminalTheme::Dark,
        };
        let page = view.page_with_images(
            &win,
            index,
            editor.tabs[0].selection,
            crate::find::Highlights::default(),
            Some(&mut img_ctx),
        );
        assert!(
            page.rows
                .iter()
                .any(|row| row.preview_only && row.block_image.is_some()),
            "rendered page must include preview rows when scrolling back upward toward an \
             incomplete multiline image"
        );
    }

    #[test]
    fn async_image_open_error_preserves_active_save_conflict_prompt() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let dir = tempfile::tempdir().unwrap();
        let note = dir.path().join("note.md");
        std::fs::write(&note, "original").unwrap();

        let corrupt_jpg = dir.path().join("corrupt.jpg");
        let mut bad_jpeg = Vec::new();
        bad_jpeg.extend_from_slice(&[0xFF, 0xD8, 0xFF, 0xC0, 0x00, 0x0B, 0x08]);
        bad_jpeg.extend_from_slice(&16u16.to_be_bytes());
        bad_jpeg.extend_from_slice(&16u16.to_be_bytes());
        bad_jpeg.extend_from_slice(&[0x01, 0x01, 0x11, 0x00, 0xFF, 0xDA, 0x00, 0x02]);
        std::fs::write(&corrupt_jpg, &bad_jpeg).unwrap();

        let mut editor = crate::editor::Editor::new(
            vec![Tab::new(note.clone(), Document::new("original".into()))],
            true,
        );
        let now = Instant::now();
        // Edit locally and overwrite on disk externally so Ctrl-S raises a
        // conflict warning.
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('!'), KeyModifiers::NONE)),
            80,
            10,
            now,
        );
        std::fs::write(&note, "external change").unwrap();
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL)),
            80,
            10,
            now,
        );
        assert!(editor.conflict.is_some());
        assert!(editor.status().contains("Ctrl-O to overwrite"));

        // Queue an async image open that fails validation on the background
        // thread.
        editor
            .images
            .request_open(crate::images::OpenTarget::Local(corrupt_jpg))
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while editor.images.has_pending() {
            assert!(Instant::now() < deadline, "async open timed out");
            editor.poll_async_image_updates();
            std::thread::sleep(Duration::from_millis(5));
        }
        // The active save-conflict prompt must stay visible while conflict is
        // armed.
        assert!(editor.conflict.is_some());
        assert!(
            editor.status().contains("Ctrl-O to overwrite"),
            "async image open error must not hide an active save conflict prompt"
        );

        // Once the user cancels the conflict with Esc, the deferred image open
        // error is surfaced on the next update.
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            80,
            10,
            now,
        );
        editor.poll_async_image_updates();
        assert!(editor.conflict.is_none());
        assert!(editor.status().contains("Cannot open image:"));
    }

    #[test]
    fn queued_terminal_input_is_processed_before_completed_image_redraw() {
        use crate::terminal::event::Event;
        use crate::terminal::event::MouseButton;
        use crate::terminal::event::MouseEvent;
        use crate::terminal::event::MouseEventKind;

        let dir = tempfile::tempdir().unwrap();
        let png = dir.path().join("ready.png");
        image::RgbaImage::from_pixel(20, 20, image::Rgba([10, 20, 30, 255]))
            .save(&png)
            .unwrap();

        // Queue an async decode and wait until the worker finishes so
        // `poll_finished()` is ready to trigger a redraw.
        let mut store = crate::images::ImageStore::default();
        store.begin_frame();
        let _ = store.resolve(
            "ready.png",
            "r",
            Default::default(),
            crate::images::ImageMode::Block,
            Some(dir.path()),
            (60, 20),
            crate::images::CellSize::default(),
            true,
        );
        store.end_frame();
        // Give the background thread a moment to push its completed response.
        std::thread::sleep(Duration::from_millis(50));

        let click = Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 3,
            row: 1,
            modifiers: KeyModifiers::NONE,
        });
        let queued = std::cell::RefCell::new(std::collections::VecDeque::from([click.clone()]));
        let first = crate::terminal::poll_next_input_or_image(
            &mut store,
            false,
            |_timeout| Ok(!queued.borrow().is_empty()),
            || Ok(queued.borrow_mut().pop_front().expect("queued event")),
        )
        .unwrap();
        assert_eq!(
            first,
            Some(click),
            "already-queued mouse input must be returned before applying background image \
             completions"
        );

        // Once input is drained, the completed background image wakes the loop.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            assert!(Instant::now() < deadline, "expected completed image wakeup");
            let next = crate::terminal::poll_next_input_or_image(
                &mut store,
                false,
                |_timeout| Ok(false),
                || panic!("read_fn should not be called when no input is queued"),
            )
            .unwrap();
            if next.is_none() {
                break;
            }
        }
    }

    #[test]
    fn queued_events_drain_before_failed_image_collapses_and_combining_end_keeps_inline_reveal() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;
        use crate::terminal::event::MouseButton;
        use crate::terminal::event::MouseEvent;
        use crate::terminal::event::MouseEventKind;

        let dir = tempfile::tempdir().unwrap();

        // 1. Multiple queued input events (such as Esc followed by a mouse
        //    click) must drain before a failed background decode collapses a
        //    tall image, so the click targets the row shown on screen.
        let tall_jpg = dir.path().join("tall.jpg");
        let mut bad_tall_jpeg = Vec::new();
        bad_tall_jpeg.extend_from_slice(&[0xFF, 0xD8, 0xFF, 0xC0, 0x00, 0x0B, 0x08]);
        bad_tall_jpeg.extend_from_slice(&120u16.to_be_bytes()); // height=120 -> tall multi-row preview
        bad_tall_jpeg.extend_from_slice(&80u16.to_be_bytes()); // width=80
        bad_tall_jpeg.extend_from_slice(&[0x01, 0x01, 0x11, 0x00, 0xFF, 0xDA, 0x00, 0x02]);
        std::fs::write(&tall_jpg, &bad_tall_jpeg).unwrap();

        let note = dir.path().join("queued.md");
        let source = "![tall](tall.jpg)\nTarget\nA\nB\nC";
        let target_offset = source.find("Target").unwrap();
        let end_offset = source.len();
        let mut tab = Tab::new(note, Document::new(source.into()));
        tab.selection = Selection::at(end_offset);
        let mut editor = crate::editor::Editor::new(vec![tab], true);
        let now = Instant::now();
        let term_size = crate::style::Size::new(80, 20);

        // Frame 0 queues the background decode and records which screen row
        // renders "Target" below the tall pending image.
        let mut target_row = None;
        let initial = std::cell::RefCell::new(std::collections::VecDeque::from([Event::Key(
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
        )]));
        let _ = crate::editor::step_editor(
            &mut editor,
            term_size,
            |_ed, page, top, _w, _h, _bar| {
                let idx = page
                    .rows
                    .iter()
                    .position(|r| r.glyphs.iter().map(|g| g.text).collect::<String>() == "Target")
                    .expect("Target row must be rendered");
                target_row = Some((idx - top) as u16);
                Ok(())
            },
            |_timeout| Ok(!initial.borrow().is_empty()),
            || Ok(initial.borrow_mut().pop_front().expect("initial event")),
            || now,
        )
        .unwrap();
        let target_row = target_row.expect("captured target row");
        assert!(
            target_row >= 3,
            "tall pending image should occupy multiple rows above Target (got row {target_row})"
        );
        assert!(editor.images.has_pending());

        // Wait briefly so the tiny corrupt JPEG finishes failing on the
        // background thread and is waiting in the worker response channel.
        std::thread::sleep(Duration::from_millis(80));

        // Queue Esc followed immediately by a click on Target's screen row.
        let click_down = Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 0,
            row: target_row,
            modifiers: KeyModifiers::NONE,
        });
        let click_up = Event::Mouse(MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: 0,
            row: target_row,
            modifiers: KeyModifiers::NONE,
        });
        let queued = std::cell::RefCell::new(std::collections::VecDeque::from([
            Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            click_down,
            click_up,
        ]));
        for _ in 0..3 {
            let _ = crate::editor::step_editor(
                &mut editor,
                term_size,
                |_ed, _page, _top, _w, _h, _bar| Ok(()),
                |_timeout| Ok(!queued.borrow().is_empty()),
                || Ok(queued.borrow_mut().pop_front().expect("queued event")),
                || now,
            )
            .unwrap();
        }
        assert_eq!(
            editor.tabs[0].selection,
            Selection::at(target_offset),
            "click queued behind Esc must land on Target instead of shifting after decode failure"
        );

        // Once queued input has drained, the next idle step applies the decode
        // failure (waking the loop with Ok(false)), and the following frame
        // renders the collapsed single error row.
        let _ = crate::editor::step_editor(
            &mut editor,
            term_size,
            |_ed, _page, _top, _w, _h, _bar| Ok(()),
            |_timeout| Ok(false),
            || panic!("read_fn should not run while draining failed image wakeup"),
            || now,
        )
        .unwrap();
        let mut collapsed_row = target_row;
        let done_esc = std::cell::RefCell::new(std::collections::VecDeque::from([Event::Key(
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
        )]));
        let _ = crate::editor::step_editor(
            &mut editor,
            term_size,
            |_ed, page, top, _w, _h, _bar| {
                let idx = page
                    .rows
                    .iter()
                    .position(|r| r.glyphs.iter().map(|g| g.text).collect::<String>() == "Target")
                    .expect("Target row must remain rendered");
                collapsed_row = (idx - top) as u16;
                Ok(())
            },
            |_timeout| Ok(!done_esc.borrow().is_empty()),
            || Ok(done_esc.borrow_mut().pop_front().expect("final esc")),
            || now,
        )
        .unwrap();
        assert!(collapsed_row < target_row);

        // 2. Clicking an inline image followed by a combining mark, pressing
        //    End, and clicking inside the revealed source keeps the reveal
        //    active and places the caret cleanly instead of collapsing and
        //    selecting 4..8.
        write_test_png(&dir.path().join("i.png"), 20, 20, [10, 120, 200, 255]);
        let inline_note = dir.path().join("combining_end.md");
        let inline_src = "See ![icon](i.png)\u{0301}";
        let mut inline_editor = crate::editor::Editor::new(
            vec![Tab::new(inline_note, Document::new(inline_src.into()))],
            true,
        );
        inline_editor.images = crate::images::ImageStore::synchronous();

        let t0 = Instant::now();
        // Click the inline image at column 4 to reveal its source.
        inline_editor.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 4,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
            80,
            10,
            t0,
        );
        inline_editor.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column: 4,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
            80,
            10,
            t0,
        );
        assert_eq!(inline_editor.tabs[0].selection, Selection::at(4));
        assert_eq!(inline_editor.tabs[0].revealed_inline_image, Some(4));

        // Press End so the caret moves past the trailing combining mark.
        inline_editor.send(
            Event::Key(KeyEvent::new(KeyCode::End, KeyModifiers::NONE)),
            80,
            10,
            t0,
        );
        assert_eq!(
            inline_editor.tabs[0].selection,
            Selection::at(inline_src.len())
        );
        assert_eq!(inline_editor.tabs[0].revealed_inline_image, Some(4));

        // Click column 8 inside the revealed source; the image must stay
        // revealed and place the caret at byte 8 rather than selecting 4..8.
        let t1 = t0 + Duration::from_millis(500);
        inline_editor.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 8,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
            80,
            10,
            t1,
        );
        inline_editor.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column: 8,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
            80,
            10,
            t1,
        );
        assert_eq!(inline_editor.tabs[0].selection, Selection::at(8));
        assert_eq!(inline_editor.tabs[0].revealed_inline_image, Some(4));
    }

    #[test]
    fn open_error_deferred_during_find_and_save_as_and_html_entity_does_not_close_comment() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let dir = tempfile::tempdir().unwrap();
        let corrupt_jpg = dir.path().join("corrupt.jpg");
        let mut bad_jpeg = Vec::new();
        bad_jpeg.extend_from_slice(&[0xFF, 0xD8, 0xFF, 0xC0, 0x00, 0x0B, 0x08]);
        bad_jpeg.extend_from_slice(&16u16.to_be_bytes());
        bad_jpeg.extend_from_slice(&16u16.to_be_bytes());
        bad_jpeg.extend_from_slice(&[0x01, 0x01, 0x11, 0x00, 0xFF, 0xDA, 0x00, 0x02]);
        std::fs::write(&corrupt_jpg, &bad_jpeg).unwrap();

        // 1a. Image-open errors arriving while Find is open stay deferred until
        //     Find closes and the status footer becomes visible.
        let note = dir.path().join("find.md");
        std::fs::write(&note, "hello world").unwrap();
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new(note, Document::new("hello world".into()))],
            true,
        );
        let now = Instant::now();
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL)),
            80,
            10,
            now,
        );
        assert!(editor.find.is_open());
        editor
            .images
            .request_open(crate::images::OpenTarget::Local(corrupt_jpg.clone()))
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while editor.images.has_pending() {
            assert!(Instant::now() < deadline, "async open timed out");
            editor.poll_async_image_updates();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            editor.message.is_empty(),
            "open error must not be consumed into a hidden message while Find is open"
        );
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            80,
            10,
            now,
        );
        assert!(!editor.find.is_open());
        editor.apply_pending_open_error();
        assert!(editor.status().contains("Cannot open image:"));

        // 1b. Image-open errors arriving while Save As is open also stay
        // deferred     until Save As closes.
        let mut untitled =
            crate::editor::Editor::new(vec![Tab::from_stdin(Document::untitled())], true);
        untitled.send(
            Event::Key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL)),
            80,
            10,
            now,
        );
        assert!(untitled.save_as.is_open());
        untitled
            .images
            .request_open(crate::images::OpenTarget::Local(corrupt_jpg))
            .unwrap();
        while untitled.images.has_pending() {
            assert!(Instant::now() < deadline, "async open timed out");
            untitled.poll_async_image_updates();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            untitled.message.is_empty(),
            "open error must not be consumed into a hidden message while Save As is open"
        );
        untitled.send(
            Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            80,
            10,
            now,
        );
        assert!(!untitled.save_as.is_open());
        untitled.apply_pending_open_error();
        assert!(untitled.status().contains("Cannot open image:"));

        // 2. Character references like `--&gt;` in text or image alt text must
        //    not prematurely close an open cross-block HTML comment.
        let mut cache = crate::markdown::SyntaxCache::default();
        let doc = concat!(
            "<div>\n",
            "<!--\n\n",
            "--&gt;\n\n",
            "![--&gt;](alt_entity.png)\n\n",
            "![hidden](hidden.png)\n\n",
            "-->\n\n",
            "![shown](shown.png)\n",
        );
        let idx = crate::markdown::parse(doc, &mut cache);
        let md = idx.formats(doc, 0..doc.len(), usize::MAX, None);
        let srcs: Vec<&str> = md.images.iter().map(|img| img.file_src()).collect();
        assert_eq!(srcs, vec!["shown.png"]);
    }

    #[test]
    fn save_failure_beats_deferred_open_error_queued_input_freezes_fs_and_multiline_collapse_anchors()
     {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;
        use crate::terminal::event::MouseButton;
        use crate::terminal::event::MouseEvent;
        use crate::terminal::event::MouseEventKind;

        let dir = tempfile::tempdir().unwrap();
        let now = Instant::now();
        let term_size = crate::style::Size::new(80, 20);

        // 1. If a background image-open error is pending during a save conflict
        //    and Ctrl-O fails to save, the save failure message must be
        //    displayed first rather than immediately overwritten by the
        //    deferred open error.
        let corrupt_jpg = dir.path().join("corrupt.jpg");
        let mut bad_jpeg = Vec::new();
        bad_jpeg.extend_from_slice(&[0xFF, 0xD8, 0xFF, 0xC0, 0x00, 0x0B, 0x08]);
        bad_jpeg.extend_from_slice(&16u16.to_be_bytes());
        bad_jpeg.extend_from_slice(&16u16.to_be_bytes());
        bad_jpeg.extend_from_slice(&[0x01, 0x01, 0x11, 0x00, 0xFF, 0xDA, 0x00, 0x02]);
        std::fs::write(&corrupt_jpg, &bad_jpeg).unwrap();

        let note = dir.path().join("save_fail.md");
        std::fs::write(&note, "original").unwrap();
        let mut save_editor = crate::editor::Editor::new(
            vec![Tab::new(note.clone(), Document::new("original".into()))],
            true,
        );
        save_editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('!'), KeyModifiers::NONE)),
            80,
            10,
            now,
        );
        std::fs::write(&note, "external").unwrap();
        save_editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL)),
            80,
            10,
            now,
        );
        assert!(save_editor.conflict.is_some());

        save_editor
            .images
            .request_open(crate::images::OpenTarget::Local(corrupt_jpg))
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while save_editor.images.has_pending() {
            assert!(Instant::now() < deadline, "async open timed out");
            save_editor.poll_async_image_updates();
            std::thread::sleep(Duration::from_millis(5));
        }

        // Replace the note path with a directory so overwriting with Ctrl-O
        // fails.
        std::fs::remove_file(&note).unwrap();
        std::fs::create_dir(&note).unwrap();
        save_editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL)),
            80,
            10,
            now,
        );
        assert!(save_editor.conflict.is_none());
        assert!(save_editor.status().contains("Save failed:"));

        // Next step_editor frame must display the save failure instead of
        // replacing it with the deferred open error.
        let mut observed_status = String::new();
        let esc_queue = std::cell::RefCell::new(std::collections::VecDeque::from([Event::Key(
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
        )]));
        let _ = crate::editor::step_editor(
            &mut save_editor,
            term_size,
            |ed, _page, _top, _w, _h, _bar| {
                observed_status = ed.status();
                Ok(())
            },
            |_timeout| Ok(!esc_queue.borrow().is_empty()),
            || Ok(esc_queue.borrow_mut().pop_front().expect("esc")),
            || now,
        )
        .unwrap();
        assert!(
            observed_status.contains("Save failed:"),
            "deferred open error must not overwrite foreground save failure (got: \
             {observed_status})"
        );
        // After the user presses Esc (clearing the save error), the deferred
        // open error is surfaced on the next update.
        save_editor.apply_pending_open_error();
        assert!(save_editor.status().contains("Cannot open image:"));

        // 2. Creating a previously missing image between drawing it and
        //    draining queued [Esc, MouseDown, MouseUp] must not expand the
        //    image before the queued click resolves.
        let fs_note = dir.path().join("fs_freeze.md");
        let fs_src = "![soon](soon.png)\nBelow\nMore";
        let below_offset = fs_src.find("Below").unwrap();
        let mut fs_tab = Tab::new(fs_note, Document::new(fs_src.into()));
        fs_tab.selection = Selection::at(fs_src.len());
        let mut fs_editor = crate::editor::Editor::new(vec![fs_tab], true);

        let mut below_row = None;
        let init_ev = std::cell::RefCell::new(std::collections::VecDeque::from([Event::Key(
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
        )]));
        let _ = crate::editor::step_editor(
            &mut fs_editor,
            term_size,
            |_ed, page, top, _w, _h, _bar| {
                let idx = page
                    .rows
                    .iter()
                    .position(|r| r.glyphs.iter().map(|g| g.text).collect::<String>() == "Below")
                    .expect("Below row must render");
                below_row = Some((idx - top) as u16);
                Ok(())
            },
            |_timeout| Ok(!init_ev.borrow().is_empty()),
            || Ok(init_ev.borrow_mut().pop_front().expect("init esc")),
            || now,
        )
        .unwrap();
        let below_row = below_row.expect("captured Below row");
        assert_eq!(below_row, 1);

        // Create a tall image at soon.png after Frame 0 drew the 1-row Missing
        // fallback.
        write_test_png(&dir.path().join("soon.png"), 80, 120, [40, 100, 180, 255]);
        let queued = std::cell::RefCell::new(std::collections::VecDeque::from([
            Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 0,
                row: below_row,
                modifiers: KeyModifiers::NONE,
            }),
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column: 0,
                row: below_row,
                modifiers: KeyModifiers::NONE,
            }),
        ]));
        for _ in 0..3 {
            let _ = crate::editor::step_editor(
                &mut fs_editor,
                term_size,
                |_ed, _page, _top, _w, _h, _bar| Ok(()),
                |_timeout| Ok(!queued.borrow().is_empty()),
                || Ok(queued.borrow_mut().pop_front().expect("queued event")),
                || now,
            )
            .unwrap();
        }
        assert_eq!(
            fs_editor.tabs[0].selection,
            Selection::at(below_offset),
            "queued click on Below must not hit newly created image before input drains"
        );

        // Once input has drained, the next idle frame unfreezes and probes
        // soon.png so the newly created image expands above Below.
        let mut expanded_row = below_row;
        let _ = crate::editor::step_editor(
            &mut fs_editor,
            term_size,
            |_ed, page, top, _w, _h, _bar| {
                let idx = page
                    .rows
                    .iter()
                    .position(|r| r.glyphs.iter().map(|g| g.text).collect::<String>() == "Below")
                    .expect("Below row must remain rendered");
                expanded_row = (idx - top) as u16;
                Ok(())
            },
            |_timeout| Ok(false),
            || panic!("read_fn should not block while newly queued soon.png decode completes"),
            || now,
        )
        .unwrap();
        assert!(
            expanded_row > below_row,
            "after queued input drains, newly created soon.png must expand above Below"
        );

        // 3. Moving Down off a revealed 6-line HTML image in a 4-row body
        //    viewport maps an interior anchor onto the collapsed image group
        //    rather than jumping past it so only the following line is visible.
        write_test_png(&dir.path().join("pic.png"), 40, 40, [10, 150, 80, 255]);
        let html_note = dir.path().join("multiline_anchor.md");
        let html_src = concat!(
            "<img\n",
            "  src=\"pic.png\"\n",
            "  alt=\"tall\"\n",
            "  width=\"40\"\n",
            "  height=\"40\"\n",
            "/>\n",
            "After",
        );
        let after_offset = html_src.find("After").unwrap();
        let html_tab = Tab::new(html_note, Document::new(html_src.into()));
        let mut html_editor = crate::editor::Editor::new(vec![html_tab], true);
        html_editor.images = crate::images::ImageStore::synchronous();

        // Move Down through the 6 revealed source lines in a 4-row body
        // viewport (height 5 = 4 body rows + 1 status row) so `tab.top`
        // advances onto an interior line of the HTML image.
        for _ in 0..5 {
            html_editor.send(
                Event::Key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)),
                80,
                5,
                now,
            );
        }
        assert!(
            html_editor.tabs[0].top.offset > 0 && html_editor.tabs[0].top.offset < after_offset,
            "viewport anchor should be on an interior line of the revealed multiline image"
        );

        // Moving Down onto "After" collapses the multiline image on the next
        // frame; the interior anchor must map onto the collapsed image group
        // (offset 0) instead of jumping past it to "After".
        html_editor.send(
            Event::Key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)),
            80,
            5,
            now,
        );
        assert_eq!(html_editor.tabs[0].selection, Selection::at(after_offset));
        // Trigger the collapsed frame redraw so `tab.top` resolves against the
        // collapsed multiline image.
        html_editor.send(
            Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            80,
            5,
            now,
        );
        assert_eq!(html_editor.tabs[0].top.offset, 0);

        // Measure resolved top row before and after ScrollDown to ensure
        // scrolling down never moves the viewport upward.
        let resolve_top = |ed: &mut crate::editor::Editor| {
            let view = crate::layout::View {
                width: 80,
                height: 4,
                kitty: true,
                explicit_width: true,
                prose: crate::layout::ProseMode::FullWidth,
            };
            let tab = &mut ed.tabs[0];
            let index = tab.document.preview(&mut ed.syntax);
            let win = view.window_with_stable(
                &tab.document.text,
                index,
                tab.top.offset,
                tab.stable_image_preview.as_ref(),
            );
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
                &win,
                index,
                tab.selection,
                Default::default(),
                Some(&mut ctx),
            );
            page.resolve(tab.top)
        };
        let top_before_scroll = resolve_top(&mut html_editor);
        html_editor.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: 0,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
            80,
            5,
            now,
        );
        let top_after_scroll = resolve_top(&mut html_editor);
        assert!(
            top_after_scroll >= top_before_scroll,
            "scrolling down after multiline image collapse must not move the viewport upward \
             ({top_before_scroll} -> {top_after_scroll})"
        );
    }

    #[test]
    fn linked_local_image_frozen_retry_deadline_and_indented_list_incomplete_preview() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;
        use crate::terminal::event::MouseButton;
        use crate::terminal::event::MouseEvent;
        use crate::terminal::event::MouseEventKind;

        let dir = tempfile::tempdir().unwrap();
        let now = Instant::now();

        // 1. Linking to another local image (`<a href="..."><img ...></a>`)
        //    routes through the image opener instead of `tabs::follow` (UTF-8
        //    Markdown reader), while document links, anchors, and remote URLs
        //    keep normal link handling.
        assert_eq!(
            crate::images::local_image_open_target("big.png", Some(dir.path())),
            Some(crate::images::OpenTarget::Local(dir.path().join("big.png")))
        );
        assert_eq!(
            crate::images::local_image_open_target("doc.md", Some(dir.path())),
            None
        );
        assert_eq!(
            crate::images::local_image_open_target("#figure.png", Some(dir.path())),
            None
        );
        assert_eq!(
            crate::images::local_image_open_target("doc.md#figure.png", Some(dir.path())),
            None
        );
        assert_eq!(
            crate::images::local_image_open_target("https://example.com/big.png", Some(dir.path())),
            None
        );

        write_test_png(&dir.path().join("thumb.png"), 40, 40, [20, 120, 200, 255]);
        // Use a corrupt JPEG as the linked local image so `request_open`
        // validates it asynchronously and fails cleanly without spawning an
        // external viewer.
        let corrupt_jpg = dir.path().join("big.jpg");
        let mut bad_jpeg = Vec::new();
        bad_jpeg.extend_from_slice(&[0xFF, 0xD8, 0xFF, 0xC0, 0x00, 0x0B, 0x08]);
        bad_jpeg.extend_from_slice(&16u16.to_be_bytes());
        bad_jpeg.extend_from_slice(&16u16.to_be_bytes());
        bad_jpeg.extend_from_slice(&[0x01, 0x01, 0x11, 0x00, 0xFF, 0xDA, 0x00, 0x02]);
        std::fs::write(&corrupt_jpg, &bad_jpeg).unwrap();

        let link_note = dir.path().join("linked_img.md");
        let link_src = "See <a href=\"big.jpg\"><img src=\"thumb.png\"></a> end";
        let mut link_editor = crate::editor::Editor::new(
            vec![Tab::new(link_note, Document::new(link_src.into()))],
            true,
        );
        link_editor.images = crate::images::ImageStore::synchronous();
        // Ctrl-click the rendered inline thumbnail after `See ` (since
        // `<a href="big.jpg">` is hidden in preview).
        let thumb_col = "See ".len() as u16;
        link_editor.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: thumb_col,
                row: 0,
                modifiers: KeyModifiers::CONTROL,
            }),
            80,
            10,
            now,
        );
        link_editor.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column: thumb_col,
                row: 0,
                modifiers: KeyModifiers::CONTROL,
            }),
            80,
            10,
            now,
        );
        assert_eq!(
            link_editor.tabs.len(),
            1,
            "Ctrl-clicking a link to a local image must not open it as a Markdown tab"
        );
        assert!(
            !link_editor.message.contains("Cannot follow link"),
            "linked local image must not fail UTF-8 tab loading (got: {})",
            link_editor.message
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while link_editor.images.has_pending() {
            assert!(Instant::now() < deadline, "linked image open timed out");
            link_editor.poll_async_image_updates();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            link_editor.status().contains("Cannot open image:"),
            "linked local image must route through images::request_open"
        );

        // 2. A frozen layout pass caused by an ignored queued event (such as
        //    MouseMoved) must preserve pending image retry deadlines so the
        //    event loop still wakes to retry transient errors.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let locked = dir.path().join("locked.png");
            write_test_png(&locked, 30, 30, [50, 90, 130, 255]);
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();

            let retry_note = dir.path().join("retry.md");
            let retry_src = "![locked](locked.png)\nBelow";
            let mut retry_tab = Tab::new(retry_note, Document::new(retry_src.into()));
            retry_tab.selection = Selection::at(retry_src.len());
            let mut retry_editor = crate::editor::Editor::new(vec![retry_tab], true);
            let term_size = crate::style::Size::new(80, 10);

            // Initial frame probes locked.png and schedules a retry deadline
            // (unless running as root where mode 000 is still readable).
            let first_ev = std::cell::RefCell::new(std::collections::VecDeque::from([Event::Key(
                KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            )]));
            let _ = crate::editor::step_editor(
                &mut retry_editor,
                term_size,
                |_ed, _page, _top, _w, _h, _bar| Ok(()),
                |_timeout| Ok(!first_ev.borrow().is_empty()),
                || Ok(first_ev.borrow_mut().pop_front().expect("esc")),
                || now,
            )
            .unwrap();
            if let Some(initial_deadline) = retry_editor.images.next_retry_at() {
                // Queue a MouseMoved (ignored) event followed by no other
                // events: `step_editor` freezes geometry on entry, discards
                // MouseMoved, and must preserve the retry deadline.
                let moved = std::cell::RefCell::new(std::collections::VecDeque::from([
                    Event::Mouse(MouseEvent {
                        kind: MouseEventKind::Moved,
                        column: 0,
                        row: 0,
                        modifiers: KeyModifiers::NONE,
                    }),
                    Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
                ]));
                let mut deadline_during_frozen = None;
                let _ = crate::editor::step_editor(
                    &mut retry_editor,
                    term_size,
                    |ed, _page, _top, _w, _h, _bar| {
                        deadline_during_frozen = ed.images.next_retry_at();
                        Ok(())
                    },
                    |_timeout| Ok(!moved.borrow().is_empty()),
                    || Ok(moved.borrow_mut().pop_front().expect("queued")),
                    || now,
                )
                .unwrap();
                assert_eq!(
                    deadline_during_frozen,
                    Some(initial_deadline),
                    "frozen layout pass must preserve pending retry deadlines"
                );
            }
            let _ = std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o644));
        }

        // 3. Editing an image inside an indented list item (`- item\n\n
        //    ![alt](x.png)`) preserves its stable preview height when syntax
        //    becomes temporarily incomplete, whereas a real indented code block
        //    inside a list (6 spaces) does not.
        write_test_png(&dir.path().join("x.png"), 80, 80, [10, 180, 90, 255]);
        let list_note = dir.path().join("list_img.md");
        let list_src = "- item\n\n    ![alt](x.png)";
        let mut list_tab = Tab::new(list_note, Document::new(list_src.into()));
        list_tab.selection = Selection::at(list_src.len());
        let mut list_editor = crate::editor::Editor::new(vec![list_tab], true);
        list_editor.images = crate::images::ImageStore::synchronous();

        // Render once so `stable_image_preview` is established for the list
        // image.
        list_editor.send(
            Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            80,
            20,
            now,
        );
        assert!(list_editor.tabs[0].stable_image_preview.is_some());

        // Delete the closing `)` so the image syntax becomes temporarily
        // incomplete.
        list_editor.send(
            Event::Key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE)),
            80,
            20,
            now,
        );
        assert_eq!(
            list_editor.tabs[0].document.source(),
            "- item\n\n    ![alt](x.png"
        );

        let view = crate::layout::View {
            width: 80,
            height: 19,
            kitty: true,
            explicit_width: true,
            prose: crate::layout::ProseMode::FullWidth,
        };
        let tab = &mut list_editor.tabs[0];
        let index = tab.document.preview(&mut list_editor.syntax);
        let win = view.window_with_stable(
            &tab.document.text,
            index,
            tab.selection.cursor,
            tab.stable_image_preview.as_ref(),
        );
        let mut ctx = crate::layout::ImageContext {
            store: &mut list_editor.images,
            base_dir: tab.path.as_deref().and_then(std::path::Path::parent),
            cell: list_editor.cell,
            revealed_inline: tab.revealed_inline_image,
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
            page.active_block_preview.is_some(),
            "4-space indented list item image must retain stable preview when closing ')' is \
             deleted"
        );
        assert!(page.rows.iter().any(|r| matches!(
            r.block_image,
            Some(crate::layout::BlockImageRow::Slice { stale: true, .. })
        )));

        // 4. Collapsing a multiline inline image after moving Down from its
        //    last revealed source line maps an interior scroll anchor onto the
        //    collapsed inline image row instead of jumping past it to the
        //    following line.
        let inline_note = dir.path().join("multiline_inline_anchor.md");
        let inline_src = concat!(
            "Intro <img\n",
            "  src=\"x.png\"\n",
            "  alt=\"x\"\n",
            "  width=\"40\"\n",
            "/>\n",
            "After",
        );
        let after_offset = inline_src.find("After").unwrap();
        let inline_tab = Tab::new(inline_note, Document::new(inline_src.into()));
        let mut inline_editor = crate::editor::Editor::new(vec![inline_tab], true);
        inline_editor.images = crate::images::ImageStore::synchronous();

        // Click the collapsed inline image at column 6 to reveal all 5 source
        // lines.
        inline_editor.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 6,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
            80,
            4,
            now,
        );
        inline_editor.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column: 6,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
            80,
            4,
            now,
        );
        assert_eq!(inline_editor.tabs[0].revealed_inline_image, Some(6));

        // Viewport height 4 => 3 body rows + 1 status row. Move Down through
        // the 5 revealed source lines so `tab.top` moves onto an interior line.
        for _ in 0..4 {
            inline_editor.send(
                Event::Key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)),
                80,
                4,
                now,
            );
        }
        inline_editor.send(
            Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            80,
            4,
            now,
        );
        assert!(
            inline_editor.tabs[0].top.offset > 0 && inline_editor.tabs[0].top.offset < after_offset,
            "viewport anchor should be on an interior line of the revealed multiline inline image \
             (got {:?})",
            inline_editor.tabs[0].top
        );

        // Move Down onto "After" and trigger redraw so the multiline inline
        // image collapses.
        inline_editor.send(
            Event::Key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)),
            80,
            4,
            now,
        );
        assert!(inline_editor.tabs[0].selection.cursor >= after_offset);
        inline_editor.send(
            Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            80,
            4,
            now,
        );
        assert_eq!(
            inline_editor.tabs[0].top.offset, 0,
            "collapsing a multiline inline image must keep its row visible instead of jumping to \
             After"
        );
    }

    #[test]
    fn editing_to_truncated_image_keeps_stable_preview_and_retry_wakes_during_pending_work() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let dir = tempfile::tempdir().unwrap();
        let now = Instant::now();

        // 1. Editing a working tall image path (`a.png`, 10-row preview) to
        //    point to a differently sized file with a valid header but invalid
        //    pixel data (`ab.png`, 1-row header) keeps `a.png`'s exact preview
        //    row count BOTH while `ab.png` is loading AND after `ab.png` fails
        //    to decode.
        let a_path = dir.path().join("a.png");
        write_test_png(&a_path, 80, 160, [20, 120, 220, 255]);
        let small_valid = dir.path().join("small_valid.png");
        write_test_png(&small_valid, 16, 16, [200, 40, 20, 255]);
        let full_small = std::fs::read(&small_valid).unwrap();
        let ab_path = dir.path().join("ab.png");
        std::fs::write(&ab_path, &full_small[..full_small.len() / 2]).unwrap();

        let note = dir.path().join("edit_trunc.md");
        let src = "![pic](a.png)";
        let insert_pos = src.find(".png").unwrap();
        let mut tab = Tab::new(note, Document::new(src.into()));
        tab.selection = Selection::at(insert_pos);
        let mut editor = crate::editor::Editor::new(vec![tab], true);

        // Let `a.png` decode asynchronously and establish
        // `stable_image_preview`.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            assert!(Instant::now() < deadline, "a.png decode timed out");
            editor.send(
                Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
                80,
                20,
                now,
            );
            if editor.tabs[0]
                .stable_image_preview
                .as_ref()
                .is_some_and(|s| s.image_id.is_some())
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let stable_before = editor.tabs[0].stable_image_preview.clone().unwrap();
        assert_eq!(
            stable_before.source,
            crate::layout::StablePreviewSource::File("a.png".into())
        );
        assert!(stable_before.rows >= 5);

        // Insert 'b' so the path becomes `ab.png` (1-row valid header,
        // truncated pixels).
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::NONE)),
            80,
            20,
            now,
        );
        assert_eq!(editor.tabs[0].document.source(), "![pic](ab.png)");

        // Build layout while `ab.png` is still Pending and verify the displayed
        // slice row count stays at `stable_before.rows` instead of shrinking to
        // 1.
        let view = crate::layout::View {
            width: 80,
            height: 19,
            kitty: true,
            explicit_width: true,
            prose: crate::layout::ProseMode::FullWidth,
        };
        {
            let tab = &mut editor.tabs[0];
            let index = tab.document.preview(&mut editor.syntax);
            let win = view.window_with_stable(
                &tab.document.text,
                index,
                tab.selection.cursor,
                tab.stable_image_preview.as_ref(),
            );
            let mut ctx = crate::layout::ImageContext {
                store: &mut editor.images,
                base_dir: tab.path.as_deref().and_then(std::path::Path::parent),
                cell: editor.cell,
                revealed_inline: tab.revealed_inline_image,
                stable_preview: tab.stable_image_preview.as_ref(),
                kitty_graphics: true,
                theme: crate::terminal::TerminalTheme::Dark,
            };
            let mut loading_page = view.page_with_images(
                &win,
                index,
                tab.selection,
                Default::default(),
                Some(&mut ctx),
            );
            loading_page.prepare_visible_images(&mut editor.images, 0, view.height);
            let loading_slices = loading_page
                .rows
                .iter()
                .filter(|r| {
                    matches!(
                        r.block_image,
                        Some(crate::layout::BlockImageRow::Slice { .. })
                    )
                })
                .count();
            assert_eq!(
                loading_slices,
                usize::from(stable_before.rows),
                "preview slice count must not shrink while replacement image is decoding"
            );
            assert_eq!(
                loading_page
                    .active_block_preview
                    .as_ref()
                    .map(|s| &s.source),
                Some(&crate::layout::StablePreviewSource::File("a.png".into())),
                "pending replacement must not overwrite the previous working stable preview"
            );
        }

        while editor.images.has_pending() {
            assert!(Instant::now() < deadline, "ab.png failure timed out");
            editor.poll_async_image_updates();
            std::thread::sleep(Duration::from_millis(5));
        }

        // After `ab.png` fails to decode, layout must still retain `a.png`'s
        // exact working preview row count instead of jumping or collapsing.
        let tab = &mut editor.tabs[0];
        let index = tab.document.preview(&mut editor.syntax);
        let win = view.window_with_stable(
            &tab.document.text,
            index,
            tab.selection.cursor,
            tab.stable_image_preview.as_ref(),
        );
        let mut ctx = crate::layout::ImageContext {
            store: &mut editor.images,
            base_dir: tab.path.as_deref().and_then(std::path::Path::parent),
            cell: editor.cell,
            revealed_inline: tab.revealed_inline_image,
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
        let failed_slices = page
            .rows
            .iter()
            .filter(|r| {
                matches!(
                    r.block_image,
                    Some(crate::layout::BlockImageRow::Slice { stale: true, .. })
                )
            })
            .count();
        assert_eq!(
            failed_slices,
            usize::from(stable_before.rows),
            "failed replacement decode after editing path must keep previous working preview row \
             count"
        );
    }
}
