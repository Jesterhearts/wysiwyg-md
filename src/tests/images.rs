use super::*;

fn write_test_png(
    path: &std::path::Path,
    width: u32,
    height: u32,
    rgba: [u8; 4],
) {
    let img = image::RgbaImage::from_pixel(width, height, image::Rgba(rgba));
    img.save(path).unwrap();
}

#[test]
fn block_image_reveals_source_above_image_on_click_and_keeps_preview_visible() {
    use crossterm::event::Event;
    use crossterm::event::KeyEvent;
    use crossterm::event::MouseButton;
    use crossterm::event::MouseEvent;
    use crossterm::event::MouseEventKind;

    let dir = tempfile::tempdir().unwrap();
    let img_path = dir.path().join("diagram.png");
    write_test_png(&img_path, 200, 100, [40, 120, 200, 255]);

    let text = "Before\n\n![Arch](diagram.png)\n\nAfter";
    let doc_path = dir.path().join("note.md");
    let mut editor = crate::Editor::new(vec![Tab::new(doc_path, Document::new(text.into()))], true);
    editor.images = crate::images::ImageStore::synchronous();

    let build = |ed: &mut crate::Editor| {
        let view = crate::layout::View {
            width: 60,
            height: 20,
            kitty: true,
        };
        let tab = &ed.tabs[0];
        let index = tab.document.preview(&mut ed.syntax);
        let window = view.window(&tab.document.text, index, tab.selection.cursor);
        let mut ctx = crate::layout::ImageContext {
            store: &mut ed.images,
            base_dir: tab.path.as_deref().and_then(std::path::Path::parent),
            cell: ed.cell,
            revealed_inline: tab.revealed_inline_image,
            stable_preview: tab.stable_image_preview.as_ref(),
            kitty_graphics: true,
        };
        let mut page = view.page_with_images(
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

    // Collapsed state: 5 slice rows (100px / 20px) + 1 caption row, raw source
    // hidden.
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

    // Down arrow skips all preview_only rows and lands on the blank line below
    // the image.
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
fn block_image_keeps_stable_preview_height_while_editing_path() {
    use crossterm::event::Event;
    use crossterm::event::KeyEvent;

    let dir = tempfile::tempdir().unwrap();
    write_test_png(
        &dir.path().join("diagram.png"),
        200,
        100,
        [10, 200, 30, 255],
    );
    let text = "![Arch](diagram.png)\nnext";
    let doc_path = dir.path().join("note.md");
    let mut editor = crate::Editor::new(vec![Tab::new(doc_path, Document::new(text.into()))], true);
    editor.images = crate::images::ImageStore::synchronous();
    // Place cursor right after 'g' in "diagram.png".
    let after_g = text.find("png)").unwrap() + 3;
    editor.tabs[0].selection = Selection::at(after_g);
    let now = Instant::now();

    // First send populates stable_image_preview while cursor is on the valid
    // image line.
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

    // Moving cursor to "next" while broken collapses to a 1-row Missing notice.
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
fn inline_image_hides_on_click_and_reappears_when_cursor_leaves() {
    use crossterm::event::Event;
    use crossterm::event::KeyEvent;
    use crossterm::event::MouseButton;
    use crossterm::event::MouseEvent;
    use crossterm::event::MouseEventKind;

    let dir = tempfile::tempdir().unwrap();
    write_test_png(&dir.path().join("gear.png"), 40, 20, [200, 200, 50, 255]);
    let text = "Click ![gear](gear.png) now";
    let doc_path = dir.path().join("note.md");
    let mut editor = crate::Editor::new(vec![Tab::new(doc_path, Document::new(text.into()))], true);
    editor.images = crate::images::ImageStore::synchronous();
    let now = Instant::now();

    let inspect = |ed: &mut crate::Editor| {
        let view = crate::layout::View {
            width: 60,
            height: 10,
            kitty: true,
        };
        let tab = &ed.tabs[0];
        let index = tab.document.preview(&mut ed.syntax);
        let window = view.window(&tab.document.text, index, tab.selection.cursor);
        let mut ctx = crate::layout::ImageContext {
            store: &mut ed.images,
            base_dir: tab.path.as_deref().and_then(std::path::Path::parent),
            cell: ed.cell,
            revealed_inline: tab.revealed_inline_image,
            stable_preview: tab.stable_image_preview.as_ref(),
            kitty_graphics: true,
        };
        let mut page = view.page_with_images(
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

    // Collapsed inline image sits at x=6, 4 cols wide (40px / 10px), on 1 row.
    let (line, inlines) = inspect(&mut editor);
    assert_eq!(line, "Click  now");
    assert_eq!(inlines.len(), 1);
    assert_eq!(inlines[0].x, 6);
    assert_eq!(inlines[0].cols, 4);
    assert!(inlines[0].ready.is_some());

    // Click on the inline image at x=7: cursor lands at offset 6 and hides the
    // image.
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
    use crossterm::event::Event;
    use crossterm::event::MouseButton;
    use crossterm::event::MouseEvent;
    use crossterm::event::MouseEventKind;

    let dir = tempfile::tempdir().unwrap();
    write_test_png(&dir.path().join("logo.png"), 400, 200, [100, 150, 250, 255]);
    let text = "Top\n<img\n  src=\"logo.png\"\n  alt=\"Logo\"\n  width=\"100\"\n/>\nEnd";
    let doc_path = dir.path().join("note.md");
    let mut editor = crate::Editor::new(vec![Tab::new(doc_path, Document::new(text.into()))], true);
    editor.images = crate::images::ImageStore::synchronous();
    let now = Instant::now();

    // Verify HTML width="100" scaled 400x200 proportionally to 100x50 -> 10
    // cols x 3 rows.
    let view = crate::layout::View {
        width: 60,
        height: 20,
        kitty: true,
    };
    {
        let tab = &editor.tabs[0];
        let index = tab.document.preview(&mut editor.syntax);
        let window = view.window(&tab.document.text, index, 0);
        let mut ctx = crate::layout::ImageContext {
            store: &mut editor.images,
            base_dir: tab.path.as_deref().and_then(std::path::Path::parent),
            cell: editor.cell,
            revealed_inline: None,
            stable_preview: None,
            kitty_graphics: true,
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
fn kitty_placements_clip_partially_scrolled_block_images_and_transmit_once() {
    let dir = tempfile::tempdir().unwrap();
    write_test_png(&dir.path().join("tall.png"), 200, 200, [80, 90, 100, 255]);
    let text = "![Tall](tall.png)\n![Tall](tall.png)\nend";
    let mut store = crate::images::ImageStore::synchronous();
    let mut cache = crate::markdown::SyntaxCache::default();
    let mut ctx = crate::layout::ImageContext {
        store: &mut store,
        base_dir: Some(dir.path()),
        cell: crate::images::CellSize {
            width: 10,
            height: 20,
        },
        revealed_inline: None,
        stable_preview: None,
        kitty_graphics: true,
    };
    let page = crate::layout::layout_with_images(
        text,
        Selection::at(text.len()),
        Default::default(),
        60,
        20,
        true,
        &mut cache,
        Some(&mut ctx),
    );

    // Scroll 3 rows into the first 10-row image with viewport height 5.
    let clipped = crate::render::collect_kitty_placements(&page, 3, 5, 1);
    assert_eq!(clipped.len(), 1);
    assert_eq!(clipped[0].screen_y, 1);
    assert_eq!(clipped[0].src_y, 60);
    assert_eq!(clipped[0].src_h, 100);
    assert_eq!(clipped[0].cols, 20);
    assert_eq!(clipped[0].rows, 5);

    // Show both copies of the same image on screen: distinct placement IDs,
    // transmitted once.
    let both = crate::render::collect_kitty_placements(&page, 8, 8, 0);
    assert_eq!(both.len(), 2);
    assert_eq!(both[0].image_id, both[1].image_id);
    assert_ne!(both[0].placement_id, both[1].placement_id);

    let mut frame1 = Vec::new();
    crate::render::emit_kitty_placements(&mut frame1, &both, &mut store).unwrap();
    let s1 = String::from_utf8(frame1).unwrap();
    assert_eq!(s1.matches("a=t,").count(), 1);
    assert_eq!(s1.matches("a=p,").count(), 2);

    let mut frame2 = Vec::new();
    crate::render::emit_kitty_placements(&mut frame2, &both, &mut store).unwrap();
    let s2 = String::from_utf8(frame2).unwrap();
    assert_eq!(s2.matches("a=t,").count(), 0);
    assert_eq!(s2.matches("a=p,").count(), 2);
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
    // Preview image slices still appear right beneath the revealed find match.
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

    // Async ImageStore returns Loading with exact header-derived dimensions,
    // then Ready.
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
    use crossterm::event::Event;
    use crossterm::event::MouseButton;
    use crossterm::event::MouseEvent;
    use crossterm::event::MouseEventKind;

    let dir = tempfile::tempdir().unwrap();
    write_test_png(&dir.path().join("box.png"), 100, 60, [50, 60, 70, 255]);
    let text = "Start\n![Box](box.png)\nEnd";
    let doc_path = dir.path().join("note.md");
    let mut editor = crate::Editor::new(vec![Tab::new(doc_path, Document::new(text.into()))], true);
    editor.images = crate::images::ImageStore::synchronous();
    let now = Instant::now();

    // Row 0 = "Start", Rows 1..=3 = 3 image slices, Row 4 = caption, Row 5 =
    // "End".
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

    // Render body into a Ratatui test buffer and confirm selection highlight on
    // image & caption.
    let view = crate::layout::View {
        width: 40,
        height: 9,
        kitty: true,
    };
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
    };
    let page = view.page_with_images(
        &window,
        index,
        tab.selection,
        Default::default(),
        Some(&mut ctx),
    );
    let backend = ratatui::backend::TestBackend::new(40, 10);
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    let bar = crate::render::TabBar::default();
    terminal
        .draw(|frame| {
            crate::render::body(frame, &page, 0, 9, &crate::render::Footer::Status(""), &bar);
        })
        .unwrap();
    let buf = terminal.backend().buffer();
    assert_eq!(buf[(10, 1)].bg, ratatui::style::Color::Blue);
    assert_eq!(buf[(0, 4)].bg, ratatui::style::Color::Blue);
}

#[test]
fn multiline_collapsed_images_do_not_block_scrolling_and_below_eof_ignores_image_hits() {
    use crossterm::event::Event;
    use crossterm::event::MouseButton;
    use crossterm::event::MouseEvent;
    use crossterm::event::MouseEventKind;

    // 1 text line + 8 three-line <img> tags + trailing lines in --plain mode.
    let mut text = String::from("Top\n");
    for i in 0..8 {
        text.push_str(&format!(
            "<img\n  src=\"pic{i}.png\"\n  alt=\"Pic {i}\"\n/>\n"
        ));
    }
    text.push_str("Tail 1\nTail 2\nTail 3\nTail 4");

    let mut editor =
        crate::Editor::new(vec![Tab::new("note.md".into(), Document::new(text))], false);
    let now = Instant::now();
    // Scroll down several times in a 10-row viewport; top must advance past the
    // images.
    for _ in 0..5 {
        editor.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: 0,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
            60,
            11,
            now,
        );
    }
    assert!(editor.tabs[0].top.offset > 0);

    // Clicking or double-clicking blank area below a final image at EOF must
    // not select it.
    let short = "![Last](last.png)";
    let mut ed2 = crate::Editor::new(
        vec![Tab::new("note.md".into(), Document::new(short.into()))],
        false,
    );
    for step in 0..2 {
        let t = now + Duration::from_millis(step * 100);
        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
        ] {
            ed2.send(
                Event::Mouse(MouseEvent {
                    kind,
                    column: 2,
                    row: 5,
                    modifiers: KeyModifiers::NONE,
                }),
                60,
                11,
                t,
            );
        }
    }
    assert!(ed2.tabs[0].selection.range().is_empty());
    assert_eq!(ed2.tabs[0].selection.cursor, short.len());
}

#[test]
fn deleting_image_line_invalidates_stable_preview_and_empty_selection_does_not_highlight() {
    use crossterm::event::Event;
    use crossterm::event::KeyEvent;

    let dir = tempfile::tempdir().unwrap();
    write_test_png(&dir.path().join("valid.png"), 100, 60, [20, 80, 140, 255]);
    let text = "![Valid](valid.png)\n![Missing](missing.png)";
    let doc_path = dir.path().join("note.md");
    let mut editor = crate::Editor::new(vec![Tab::new(doc_path, Document::new(text.into()))], true);
    editor.images = crate::images::ImageStore::synchronous();
    let now = Instant::now();

    // Move caret strictly inside the first image with an empty selection: must
    // NOT highlight.
    editor.tabs[0].selection = Selection::at(4);
    let view = crate::layout::View {
        width: 60,
        height: 20,
        kitty: true,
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

    // Populate stable_image_preview on line 0, then select line 0 + newline and
    // delete it.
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
fn follow_keeps_revealed_block_preview_in_view_and_context_exclusions_hold() {
    let dir = tempfile::tempdir().unwrap();
    write_test_png(&dir.path().join("pic.png"), 100, 80, [40, 200, 80, 255]);
    // 10 lines above + 1 image (1 source + 4 slices + 1 caption = 6 rows) in a
    // 10-row viewport.
    let text = format!("{}![Pic](pic.png)\n", "line\n".repeat(10));
    let img_offset = text.find("![Pic]").unwrap();
    let mut store = crate::images::ImageStore::synchronous();
    let mut cache = crate::markdown::SyntaxCache::default();
    let mut ctx = crate::layout::ImageContext {
        store: &mut store,
        base_dir: Some(dir.path()),
        cell: crate::images::CellSize::default(),
        revealed_inline: None,
        stable_preview: None,
        kitty_graphics: true,
    };
    let page = crate::layout::layout_with_images(
        &text,
        Selection::at(img_offset),
        Default::default(),
        60,
        10,
        true,
        &mut cache,
        Some(&mut ctx),
    );
    // Caret is at row 10, preview runs through row 15; follow(0, 10) must
    // scroll to row 6 so both row 10 (source) and rows 11..=15 (slices +
    // caption) are visible.
    let top = page.follow(0, 10);
    assert_eq!(top, 6);
    assert!(page.visible(top, 10).any(|(i, _, _)| i == 10));
    assert!(page.visible(top, 10).any(|(i, _, _)| i == 15));

    // Setext headings and quote-prefixed tables must keep raw image syntax.
    let ctx_text =
        "Setext ![H](pic.png)\n===\n\n> | ![T](pic.png) |\n> |---|\n> | a |\n\n<p>界</p>\nend";
    let mut ctx2 = crate::layout::ImageContext {
        store: &mut store,
        base_dir: Some(dir.path()),
        cell: crate::images::CellSize::default(),
        revealed_inline: None,
        stable_preview: None,
        kitty_graphics: true,
    };
    let page2 = crate::layout::layout_with_images(
        ctx_text,
        Selection::at(ctx_text.len()),
        Default::default(),
        60,
        20,
        true,
        &mut cache,
        Some(&mut ctx2),
    );
    assert!(crate::render::collect_kitty_placements(&page2, 0, 20, 0).is_empty());
    let lines: Vec<String> = page2
        .rows
        .iter()
        .map(|r| r.glyphs.iter().map(|g| g.text).collect())
        .collect();
    assert!(lines.iter().any(|l| l == "Setext ![H](pic.png)"));
    assert!(lines.iter().any(|l| l.contains("![T](pic.png)")));
    assert!(lines.iter().any(|l| l == "<p>界</p>"));
}

#[test]
fn selected_opaque_inline_image_renders_foreground_markers_over_negative_z_placement() {
    let dir = tempfile::tempdir().unwrap();
    write_test_png(&dir.path().join("dot.png"), 40, 20, [255, 255, 255, 255]);
    let text = "A ![dot](dot.png) B";
    let mut store = crate::images::ImageStore::synchronous();
    let mut cache = crate::markdown::SyntaxCache::default();
    let mut ctx = crate::layout::ImageContext {
        store: &mut store,
        base_dir: Some(dir.path()),
        cell: crate::images::CellSize::default(),
        revealed_inline: None,
        stable_preview: None,
        kitty_graphics: true,
    };
    let page = crate::layout::layout_with_images(
        text,
        Selection {
            anchor: 0,
            cursor: text.len(),
            drag_reveal: None,
        },
        Default::default(),
        40,
        5,
        true,
        &mut cache,
        Some(&mut ctx),
    );

    let placements = crate::render::collect_kitty_placements(&page, 0, 4, 0);
    assert_eq!(placements.len(), 1);
    assert_eq!(placements[0].z, -1);

    let mut wire = Vec::new();
    crate::render::emit_kitty_placements(&mut wire, &placements, &mut store).unwrap();
    let wire_str = String::from_utf8(wire).unwrap();
    assert!(wire_str.contains(",z=-1,C=1,q=2"));

    let backend = ratatui::backend::TestBackend::new(40, 5);
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    let bar = crate::render::TabBar::default();
    terminal
        .draw(|frame| {
            crate::render::body(frame, &page, 0, 4, &crate::render::Footer::Status(""), &bar);
        })
        .unwrap();
    let buf = terminal.backend().buffer();
    assert_eq!(buf[(2, 0)].symbol(), "▌");
    assert_eq!(buf[(2, 0)].fg, ratatui::style::Color::Blue);
    assert_eq!(buf[(5, 0)].symbol(), "▐");
    assert_eq!(buf[(5, 0)].fg, ratatui::style::Color::Blue);
}

#[test]
fn consecutive_full_kitty_draws_preserve_image_data_without_csi_2j() {
    let dir = tempfile::tempdir().unwrap();
    write_test_png(&dir.path().join("pic.png"), 100, 60, [20, 120, 220, 255]);
    let text = "![Pic](pic.png)\nend";
    let mut store = crate::images::ImageStore::synchronous();
    let mut cache = crate::markdown::SyntaxCache::default();
    let mut ctx = crate::layout::ImageContext {
        store: &mut store,
        base_dir: Some(dir.path()),
        cell: crate::images::CellSize::default(),
        revealed_inline: None,
        stable_preview: None,
        kitty_graphics: true,
    };
    let page = crate::layout::layout_with_images(
        text,
        Selection::at(text.len()),
        Default::default(),
        40,
        10,
        true,
        &mut cache,
        Some(&mut ctx),
    );
    #[derive(Clone, Default)]
    struct SharedBuf(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
    impl std::io::Write for SharedBuf {
        fn write(
            &mut self,
            buf: &[u8],
        ) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let mut shared = SharedBuf::default();
    let bar = crate::render::TabBar::default();
    let backend = ratatui::backend::CrosstermBackend::new(shared.clone());
    let mut terminal = ratatui::Terminal::with_options(
        backend,
        ratatui::TerminalOptions {
            viewport: ratatui::Viewport::Fixed(ratatui::layout::Rect::new(0, 0, 40, 10)),
        },
    )
    .unwrap();

    crate::render::draw_frame(
        &mut terminal,
        &mut shared,
        &page,
        0,
        9,
        crate::render::Footer::Status("ready"),
        &bar,
        true,
        Some(&mut store),
    )
    .unwrap();
    let frame1 = String::from_utf8(std::mem::take(&mut *shared.0.lock().unwrap())).unwrap();
    assert!(!frame1.contains("\x1b[2J"));
    assert!(frame1.contains("\x1b[2K"));
    assert!(frame1.contains("\x1b_Ga=d,d=a,q=2\x1b\\"));
    assert_eq!(frame1.matches("a=t,").count(), 1);
    assert_eq!(frame1.matches("a=p,").count(), 1);

    crate::render::draw_frame(
        &mut terminal,
        &mut shared,
        &page,
        0,
        9,
        crate::render::Footer::Status("ready"),
        &bar,
        true,
        Some(&mut store),
    )
    .unwrap();
    let frame2 = String::from_utf8(std::mem::take(&mut *shared.0.lock().unwrap())).unwrap();
    assert!(!frame2.contains("\x1b[2J"));
    assert!(frame2.contains("\x1b[2K"));
    assert!(frame2.contains("\x1b_Ga=d,d=a,q=2\x1b\\"));
    assert_eq!(frame2.matches("a=t,").count(), 0);
    assert_eq!(frame2.matches("a=p,").count(), 1);
}

#[test]
fn visible_images_at_focus_claim_cache_budget_before_offscreen_margins() {
    let dir = tempfile::tempdir().unwrap();
    for i in 0..6 {
        write_test_png(
            &dir.path().join(format!("p{i}.png")),
            60,
            20,
            [i as u8 * 40, 100, 200, 255],
        );
    }
    // Single wrapped source line with 6 distinct inline images (6 cols each).
    // At width 15 (limit 14), each wrapped row fits 2 images -> 3 visual rows.
    let text = "![0](p0.png) ![1](p1.png) ![2](p2.png) ![3](p3.png) ![4](p4.png) ![5](p5.png)";
    let mut store = crate::images::ImageStore::with_limits(2, 32 * 1024 * 1024);
    let mut cache = crate::markdown::SyntaxCache::default();
    let view = crate::layout::View {
        width: 15,
        height: 1,
        kitty: true,
    };
    let index = crate::markdown::Preview::new(text, &mut cache);
    let rope = crop::Rope::from(text);
    let window = view.window(&rope, &index, 0);
    let mut ctx = crate::layout::ImageContext {
        store: &mut store,
        base_dir: Some(dir.path()),
        cell: crate::images::CellSize::default(),
        revealed_inline: None,
        stable_preview: None,
        kitty_graphics: true,
    };
    let mut page = view.page_with_images(
        &window,
        &index,
        Selection::at(text.len()),
        Default::default(),
        Some(&mut ctx),
    );
    assert!(page.rows.len() >= 3);
    // Scroll to row 2 (only images 4 and 5 are visible!) with a 2-image budget.
    page.prepare_visible_images(&mut store, 2, 1);
    // Row 0 images (offscreen) were deferred to Plain; Row 2 images (visible)
    // claimed the 2-image decode budget!
    assert!(
        page.rows[0]
            .inline_images
            .iter()
            .all(|img| img.kind == crate::layout::ImageLabelKind::Plain)
    );
    assert!(
        page.rows[2]
            .inline_images
            .iter()
            .all(|img| img.kind == crate::layout::ImageLabelKind::Loading)
    );
}

#[test]
fn markdown_parse_preserves_raw_text_html_state_and_handles_quoted_multiline_img() {
    let mut cache = crate::markdown::SyntaxCache::default();
    let script_doc =
        "Text <script>const x = '<img src=\"pic.png\">'; const y = '![m](pic.png)';</script> end";
    let parsed_script = crate::markdown::parse(script_doc, &mut cache);
    let md_script = parsed_script.formats(script_doc, 0..script_doc.len(), 0, None);
    assert!(md_script.images.is_empty());

    // Pathological '&'-filled HTML attribute completes cleanly in linear time.
    let amps = "&".repeat(20_000);
    let big_html = format!("<img src=\"a.png\" alt=\"{amps}\" />");
    let parsed_big = crate::markdown::parse(&big_html, &mut cache);
    let md_big = parsed_big.formats(&big_html, 0..big_html.len(), 0, None);
    assert_eq!(md_big.images.len(), 1);
    assert_eq!(md_big.images[0].alt.len(), 20_000);

    let quoted = "> Text <img\n> src=\"pic.png\" alt=\"Q\"> tail";
    let parsed_quoted = crate::markdown::parse(quoted, &mut cache);
    let md_quoted = parsed_quoted.formats(quoted, 0..quoted.len(), 0, None);
    assert_eq!(md_quoted.images.len(), 1);
    assert_eq!(md_quoted.images[0].src, "pic.png");
    assert_eq!(md_quoted.images[0].alt, "Q");
    assert_eq!(
        &quoted[md_quoted.images[0].range.clone()],
        "<img\n> src=\"pic.png\" alt=\"Q\">"
    );
}

#[test]
fn async_loading_image_retains_dimensions_when_path_edited_before_decode_completes() {
    use crossterm::event::Event;
    use crossterm::event::KeyEvent;

    let dir = tempfile::tempdir().unwrap();
    write_test_png(&dir.path().join("slow.png"), 100, 80, [10, 50, 90, 255]);
    let text = "![Slow](slow.png)\nnext";
    let doc_path = dir.path().join("note.md");
    // Use real asynchronous ImageStore (not synchronous) and never
    // poll_finished.
    let mut editor = crate::Editor::new(vec![Tab::new(doc_path, Document::new(text.into()))], true);
    let after_g = text.find("png)").unwrap() + 3;
    editor.tabs[0].selection = Selection::at(after_g);
    let now = Instant::now();

    // First send triggers Loading (header says 100x80 -> 4 rows) and backspaces
    // 'g'.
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
fn double_click_on_image_snaps_trailing_combining_mark_to_grapheme_boundary() {
    use crossterm::event::Event;
    use crossterm::event::MouseButton;
    use crossterm::event::MouseEvent;
    use crossterm::event::MouseEventKind;

    let text = "![a](b.png)\u{0301} next";
    let mut editor = crate::Editor::new(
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

#[cfg(unix)]
#[test]
fn local_open_target_preserves_non_utf8_unix_directory_bytes() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    use std::path::PathBuf;

    let base = PathBuf::from(OsStr::from_bytes(b"/tmp/dir_\xff_notes"));
    let mut store = crate::images::ImageStore::default();
    let display = store.resolve(
        "pic.png",
        "Pic",
        Default::default(),
        crate::images::ImageMode::Block,
        Some(&base),
        (60, 20),
        crate::images::CellSize::default(),
        false,
    );
    let crate::images::ImageDisplay::Fallback(fb) = display else {
        panic!("expected Fallback in plain mode");
    };
    assert_eq!(
        fb.open_target,
        Some(crate::images::OpenTarget::Local(base.join("pic.png")))
    );
}

#[test]
fn network_paths_and_non_image_open_targets_are_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("run.sh");
    std::fs::write(&script, "#!/bin/sh\necho hi\n").unwrap();

    assert!(matches!(
        crate::images::resolve_source("//server/share/photo.png", None),
        crate::images::ResolvedSource::Invalid(_)
    ));
    assert!(matches!(
        crate::images::resolve_source(r"\\server\share\photo.png", None),
        crate::images::ResolvedSource::Invalid(_)
    ));
    assert!(
        crate::images::OpenTarget::Local(script)
            .open_detached()
            .is_err()
    );
    assert!(
        crate::images::OpenTarget::Remote("file:///etc/passwd".into())
            .open_detached()
            .is_err()
    );
}

#[test]
fn fullscreen_resize_invalidates_transmitted_images_and_retransmits() {
    use ratatui::backend::Backend;
    use ratatui::backend::ClearType;
    use ratatui::backend::WindowSize;
    use ratatui::layout::Position;
    use ratatui::layout::Size;

    #[derive(Clone, Default)]
    struct SharedBuf(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
    impl std::io::Write for SharedBuf {
        fn write(
            &mut self,
            buf: &[u8],
        ) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    struct ResizableBackend {
        inner: ratatui::backend::CrosstermBackend<SharedBuf>,
        size: Size,
    }
    impl Backend for ResizableBackend {
        type Error = std::io::Error;

        fn draw<'a, I>(
            &mut self,
            content: I,
        ) -> Result<(), Self::Error>
        where
            I: Iterator<Item = (u16, u16, &'a ratatui::buffer::Cell)>,
        {
            self.inner.draw(content)
        }

        fn hide_cursor(&mut self) -> Result<(), Self::Error> {
            self.inner.hide_cursor()
        }

        fn show_cursor(&mut self) -> Result<(), Self::Error> {
            self.inner.show_cursor()
        }

        fn get_cursor_position(&mut self) -> Result<Position, Self::Error> {
            Ok(Position::ORIGIN)
        }

        fn set_cursor_position<P: Into<Position>>(
            &mut self,
            position: P,
        ) -> Result<(), Self::Error> {
            self.inner.set_cursor_position(position)
        }

        fn clear(&mut self) -> Result<(), Self::Error> {
            self.inner.clear()
        }

        fn clear_region(
            &mut self,
            clear_type: ClearType,
        ) -> Result<(), Self::Error> {
            self.inner.clear_region(clear_type)
        }

        fn size(&self) -> Result<Size, Self::Error> {
            Ok(self.size)
        }

        fn window_size(&mut self) -> Result<WindowSize, Self::Error> {
            Ok(WindowSize {
                columns_rows: self.size,
                pixels: Size::new(self.size.width * 10, self.size.height * 20),
            })
        }

        fn flush(&mut self) -> Result<(), Self::Error> {
            self.inner.flush()
        }
    }

    let dir = tempfile::tempdir().unwrap();
    write_test_png(&dir.path().join("pic.png"), 100, 60, [20, 120, 220, 255]);
    let text = "![Pic](pic.png)\nend";
    let mut store = crate::images::ImageStore::synchronous();
    let mut cache = crate::markdown::SyntaxCache::default();
    let mut ctx = crate::layout::ImageContext {
        store: &mut store,
        base_dir: Some(dir.path()),
        cell: crate::images::CellSize::default(),
        revealed_inline: None,
        stable_preview: None,
        kitty_graphics: true,
    };
    let page = crate::layout::layout_with_images(
        text,
        Selection::at(text.len()),
        Default::default(),
        40,
        10,
        true,
        &mut cache,
        Some(&mut ctx),
    );

    let mut shared = SharedBuf::default();
    let backend = ResizableBackend {
        inner: ratatui::backend::CrosstermBackend::new(shared.clone()),
        size: Size::new(40, 10),
    };
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    let bar = crate::render::TabBar::default();

    crate::render::draw_frame(
        &mut terminal,
        &mut shared,
        &page,
        0,
        9,
        crate::render::Footer::Status("ok"),
        &bar,
        true,
        Some(&mut store),
    )
    .unwrap();
    let f1 = String::from_utf8(std::mem::take(&mut *shared.0.lock().unwrap())).unwrap();
    assert_eq!(f1.matches("a=t,").count(), 1);

    // Resize fullscreen backend: autoresize emits CSI 2J, so draw_frame must
    // invalidate transmitted flags and retransmit the image on frame 2.
    terminal.backend_mut().size = Size::new(50, 12);
    crate::render::draw_frame(
        &mut terminal,
        &mut shared,
        &page,
        0,
        11,
        crate::render::Footer::Status("ok"),
        &bar,
        true,
        Some(&mut store),
    )
    .unwrap();
    let f2 = String::from_utf8(std::mem::take(&mut *shared.0.lock().unwrap())).unwrap();
    assert!(f2.contains("\x1b[2J"));
    assert_eq!(f2.matches("a=t,").count(), 1);
    assert_eq!(f2.matches("a=p,").count(), 1);
}

#[test]
fn inline_image_wrap_boundary_incomplete_syntax_offscreen_scroll_and_premultiplied_alpha() {
    use crossterm::event::Event;
    use crossterm::event::KeyEvent;
    use crossterm::event::MouseButton;
    use crossterm::event::MouseEvent;
    use crossterm::event::MouseEventKind;

    let dir = tempfile::tempdir().unwrap();
    write_test_png(&dir.path().join("ok.png"), 100, 60, [50, 100, 150, 255]);

    // 1. Inline image followed by combining mark keeps wrap boundary on whole
    //    grapheme. "[img: a]" is 8 cells wide, so width 9 (limit 8) wraps right
    //    after the image and its trailing combining mark.
    let combining = "![a](ok.png)\u{0301}ZZZZZZZZ";
    let page_wrap = layout(combining, combining.len(), 9, 5, false);
    let expected_boundary = "![a](ok.png)\u{0301}".len();
    assert_eq!(page_wrap.rows[0].hit(u16::MAX), expected_boundary);
    assert_eq!(page_wrap.rows[1].home(), expected_boundary);

    // 2. Inserting an unmatched '(' makes Markdown image syntax temporarily
    // incomplete without collapsing the stable preview height.
    let text = "![Ok](ok.png)\nnext";
    let mut editor = crate::Editor::new(
        vec![Tab::new(
            dir.path().join("note.md"),
            Document::new(text.into()),
        )],
        true,
    );
    editor.images = crate::images::ImageStore::synchronous();
    editor.tabs[0].selection = Selection::at(text.find("ok.png").unwrap() + 2);
    let now = Instant::now();
    editor.send(
        Event::Key(KeyEvent::new(KeyCode::Char('('), KeyModifiers::NONE)),
        60,
        20,
        now,
    );
    assert_eq!(editor.tabs[0].document.source(), "![Ok](ok(.png)\nnext");
    let view = crate::layout::View {
        width: 60,
        height: 19,
        kitty: true,
    };
    {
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
        };
        let page = view.page_with_images(
            &window,
            index,
            tab.selection,
            Default::default(),
            Some(&mut ctx),
        );
        // 1 source + 3 preserved slices + 1 incomplete-syntax caption + "next"
        // = 6 rows.
        assert_eq!(page.rows.len(), 6);
        assert!(matches!(
            &page.rows[4].block_image,
            Some(crate::layout::BlockImageRow::Label { text, .. })
                if text == "[Incomplete image syntax]"
        ));
    }

    // 3. Scrolling far offscreen preserves revealed_inline_image when cursor is
    //    outside window.
    let tall_doc = format!("Click ![i](ok.png) here\n{}", "line\n".repeat(40));
    let mut scroll_ed = crate::Editor::new(
        vec![Tab::new(
            dir.path().join("scroll.md"),
            Document::new(tall_doc),
        )],
        true,
    );
    scroll_ed.images = crate::images::ImageStore::synchronous();
    let img_col = 6;
    for kind in [
        MouseEventKind::Down(MouseButton::Left),
        MouseEventKind::Up(MouseButton::Left),
    ] {
        scroll_ed.send(
            Event::Mouse(MouseEvent {
                kind,
                column: img_col,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
            60,
            6,
            now,
        );
    }
    assert_eq!(scroll_ed.tabs[0].revealed_inline_image, Some(6));
    for _ in 0..12 {
        scroll_ed.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: 0,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
            60,
            6,
            now,
        );
    }
    assert_eq!(scroll_ed.tabs[0].revealed_inline_image, Some(6));

    // 4. Premultiplied alpha resize avoids dark fringes between white and
    //    transparent black.
    let alpha_path = dir.path().join("edge.png");
    let mut edge = image::RgbaImage::new(40, 20);
    for y in 0..20 {
        for x in 0..40 {
            let px = if x < 20 {
                image::Rgba([255, 255, 255, 255])
            } else {
                image::Rgba([0, 0, 0, 0])
            };
            edge.put_pixel(x, y, px);
        }
    }
    edge.save(&alpha_path).unwrap();
    let mut alpha_store = crate::images::ImageStore::synchronous();
    let display = alpha_store.resolve(
        "edge.png",
        "Edge",
        crate::markdown::ImageSizeHint {
            width: Some(crate::markdown::HtmlDimension::Pixels(21)),
            height: Some(crate::markdown::HtmlDimension::Pixels(20)),
        },
        crate::images::ImageMode::Block,
        Some(dir.path()),
        (60, 20),
        crate::images::CellSize::default(),
        true,
    );
    let crate::images::ImageDisplay::Ready(ready) = display else {
        panic!("expected Ready");
    };
    let (w, _, rgba, _) = alpha_store.image_data(ready.id).unwrap();
    // Inspect the transition pixel at x=10 (halfway across the 21px resized
    // width): translucent white must stay near 255, not darkened to gray ~128.
    let idx = (10usize) * 4;
    assert!(w >= 21);
    let (r, g, b, a) = (rgba[idx], rgba[idx + 1], rgba[idx + 2], rgba[idx + 3]);
    assert!(a > 0 && a < 255, "expected blended alpha, got {a}");
    assert!(
        r >= 245 && g >= 245 && b >= 245,
        "expected white edge without dark fringe, got ({r}, {g}, {b}, {a})"
    );
}

#[test]
fn clicking_scrolled_block_image_keeps_viewport_stationary_until_release() {
    use crossterm::event::Event;
    use crossterm::event::MouseButton;
    use crossterm::event::MouseEvent;
    use crossterm::event::MouseEventKind;

    let dir = tempfile::tempdir().unwrap();
    let img = image::RgbaImage::from_pixel(200, 160, image::Rgba([20, 40, 80, 255]));
    img.save(dir.path().join("tall.png")).unwrap();

    let text = "![Tall](tall.png)\n\na\nb\nc\nd\ne\nf\n".to_string();
    let mut editor = crate::Editor::new(
        vec![Tab::new(dir.path().join("note.md"), Document::new(text))],
        true,
    );
    editor.images = crate::images::ImageStore::synchronous();
    // Cursor is at offset 0, so the standalone image source is revealed at row
    // 0 with preview slices below it. Scroll down so the source row is above
    // the viewport while preview slices remain visible.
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

    // Press MouseDown on a visible slice row at column 5 (which would hit byte
    // 5 of `![Tall](tall.png)` if the viewport jumped back to row 0).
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

    // Releasing at the same cell must resolve against the stationary slice row
    // (placing cursor cleanly at 0 with empty selection) instead of selecting
    // source bytes 0..5.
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
fn typing_text_after_standalone_image_discards_stale_block_preview() {
    use crossterm::event::Event;
    use crossterm::event::KeyEvent;

    let dir = tempfile::tempdir().unwrap();
    let img = image::RgbaImage::from_pixel(80, 60, image::Rgba([30, 120, 40, 255]));
    img.save(dir.path().join("pic.png")).unwrap();

    let source = "![Pic](pic.png)".to_string();
    let end = source.len();
    let mut editor = crate::Editor::new(
        vec![Tab::new(dir.path().join("note.md"), Document::new(source))],
        true,
    );
    editor.images = crate::images::ImageStore::synchronous();
    editor.tabs[0].selection = Selection::at(end);
    let now = Instant::now();

    // First frame establishes stable_image_preview for the standalone block.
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
fn prepare_visible_images_preserves_frame_failed_pins_and_prunes_empty_frames() {
    use crop::Rope;

    let dir = tempfile::tempdir().unwrap();
    // Valid 24-byte PNG header with corrupt pixel payload so header probing
    // succeeds and background pixel decoding fails.
    let mut corrupt_png = b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR".to_vec();
    corrupt_png.extend_from_slice(&20u32.to_be_bytes());
    corrupt_png.extend_from_slice(&20u32.to_be_bytes());
    corrupt_png.extend_from_slice(&[8, 6, 0, 0, 0, 0, 0, 0, 0]);
    for i in 0..5 {
        std::fs::write(dir.path().join(format!("bad{i}.png")), &corrupt_png).unwrap();
    }

    let doc = "![b0](bad0.png)\n\n![b1](bad1.png)\n\n![b2](bad2.png)\n\n![b3](bad3.png)";
    let mut cache = crate::markdown::SyntaxCache::default();
    let preview = crate::markdown::Preview::new(doc, &mut cache);
    let rope = Rope::from(doc);
    let view = crate::layout::View {
        width: 60,
        height: 40,
        kitty: true,
    };
    let window = view.window(&rope, &preview, 0);

    // Budget only 2 images per wave and cap failed entries at 2 to force
    // multi-wave async failures above max_failed_entries in one layout window.
    let mut store =
        crate::images::ImageStore::with_limits(2, 16 * 1024 * 1024).with_failed_limit(2);
    for wave in 0..6 {
        let mut ctx = crate::layout::ImageContext {
            store: &mut store,
            base_dir: Some(dir.path()),
            cell: crate::images::CellSize::default(),
            revealed_inline: None,
            stable_preview: None,
            kitty_graphics: true,
        };
        let mut page = view.page_with_images(
            &window,
            &preview,
            Selection::default(),
            crate::find::Highlights::default(),
            Some(&mut ctx),
        );
        page.prepare_visible_images(&mut store, 0, view.height);
        if !store.has_pending() {
            assert!(wave >= 2, "expected at least two async waves to fail all 4");
            break;
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while store.has_pending() {
            store.poll_finished();
            assert!(
                Instant::now() < deadline,
                "timed out waiting for failed decodes"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    assert_eq!(store.failed_count(), 4);
    assert!(!store.has_pending());

    // Another frame over the same window must not enqueue any retries.
    {
        let mut ctx = crate::layout::ImageContext {
            store: &mut store,
            base_dir: Some(dir.path()),
            cell: crate::images::CellSize::default(),
            revealed_inline: None,
            stable_preview: None,
            kitty_graphics: true,
        };
        let mut page = view.page_with_images(
            &window,
            &preview,
            Selection::default(),
            crate::find::Highlights::default(),
            Some(&mut ctx),
        );
        page.prepare_visible_images(&mut store, 0, view.height);
        assert!(!store.has_pending());
        assert_eq!(store.failed_count(), 4);
    }

    // Switching to an image-less frame prunes queued pending decodes and drops
    // superseded completions without requesting redraws.
    let good = image::RgbaImage::from_pixel(32, 32, image::Rgba([10, 20, 30, 255]));
    let mut many_doc = String::new();
    for i in 0..16 {
        good.save(dir.path().join(format!("good{i}.png"))).unwrap();
        many_doc.push_str(&format!("![g{i}](good{i}.png)\n\n"));
    }
    let mut prune_store = crate::images::ImageStore::default();
    let many_preview = crate::markdown::Preview::new(&many_doc, &mut cache);
    let many_rope = Rope::from(many_doc.as_str());
    let many_window = view.window(&many_rope, &many_preview, 0);
    {
        let mut ctx = crate::layout::ImageContext {
            store: &mut prune_store,
            base_dir: Some(dir.path()),
            cell: crate::images::CellSize::default(),
            revealed_inline: None,
            stable_preview: None,
            kitty_graphics: true,
        };
        let mut page = view.page_with_images(
            &many_window,
            &many_preview,
            Selection::default(),
            crate::find::Highlights::default(),
            Some(&mut ctx),
        );
        page.prepare_visible_images(&mut prune_store, 0, view.height);
    }
    assert!(prune_store.has_pending());

    let empty_doc = "Just plain text with no images";
    let empty_preview = crate::markdown::Preview::new(empty_doc, &mut cache);
    let empty_rope = Rope::from(empty_doc);
    let empty_window = view.window(&empty_rope, &empty_preview, 0);
    {
        let mut ctx = crate::layout::ImageContext {
            store: &mut prune_store,
            base_dir: Some(dir.path()),
            cell: crate::images::CellSize::default(),
            revealed_inline: None,
            stable_preview: None,
            kitty_graphics: true,
        };
        let mut page = view.page_with_images(
            &empty_window,
            &empty_preview,
            Selection::default(),
            crate::find::Highlights::default(),
            Some(&mut ctx),
        );
        page.prepare_visible_images(&mut prune_store, 0, view.height);
    }
    assert_eq!(prune_store.queued_decode_count(), 0);
    let deadline = Instant::now() + Duration::from_secs(5);
    while prune_store.has_pending() {
        // Any in-flight decode from the previous tab is superseded and must
        // not trigger a redraw for the text-only frame.
        assert!(!prune_store.poll_finished());
        assert!(
            Instant::now() < deadline,
            "timed out draining superseded decode"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn blockquoted_html_block_strips_container_prefixes_and_maps_offsets() {
    let mut cache = crate::markdown::SyntaxCache::default();
    let lf = "> <div>\n> <img\n> src=\"pic.png\" alt=\"Quoted\">\n> </div>";
    let index = crate::markdown::parse(lf, &mut cache);
    let md = index.formats(lf, 0..lf.len(), usize::MAX, None);
    assert_eq!(md.images.len(), 1);
    let img = &md.images[0];
    assert_eq!(img.src, "pic.png");
    assert_eq!(img.alt, "Quoted");
    assert_eq!(
        &lf[img.range.clone()],
        "<img\n> src=\"pic.png\" alt=\"Quoted\">"
    );

    let crlf = "> <div>\r\n> <img\r\n> src=\"pic.png\">\r\n> </div>";
    let crlf_index = crate::markdown::parse(crlf, &mut cache);
    let crlf_md = crlf_index.formats(crlf, 0..crlf.len(), usize::MAX, None);
    assert_eq!(crlf_md.images.len(), 1);
    assert_eq!(crlf_md.images[0].src, "pic.png");
    assert_eq!(
        &crlf[crlf_md.images[0].range.clone()],
        "<img\r\n> src=\"pic.png\">"
    );
}

#[test]
fn plain_inline_image_label_width_matches_ratatui_cell_width() {
    use std::path::PathBuf;

    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    let mut cache = crate::markdown::SyntaxCache::default();
    let tabs = vec![Tab::new(
        PathBuf::from("note.md"),
        Document::new(String::new()),
    )];
    let bar = crate::render::TabBar::new(&tabs, 0, None, 40, 4);

    for (case_name, source) in [
        ("arabic_lam_alef", "A ![لا](a.png) B"),
        ("halfwidth_katakana_dakuten", "A ![ｶﾞ](a.png) B"),
    ] {
        let mut store = crate::images::ImageStore::synchronous();
        let mut ctx = crate::layout::ImageContext {
            store: &mut store,
            base_dir: None,
            cell: crate::images::CellSize::default(),
            revealed_inline: None,
            stable_preview: None,
            kitty_graphics: true,
        };
        let page = crate::layout::layout_with_images(
            source,
            Selection::default(),
            crate::find::Highlights::default(),
            40,
            3,
            false,
            &mut cache,
            Some(&mut ctx),
        );
        let inline = &page.rows[0].inline_images[0];
        let after_x = inline.x + inline.cols;
        let b_offset = source.rfind('B').unwrap();

        let backend = TestBackend::new(40, 4);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| {
                crate::render::body(frame, &page, 0, 3, &crate::render::Footer::Status(""), &bar);
            })
            .unwrap();
        let buf = terminal.backend().buffer();
        let row_y = bar.height();
        assert_eq!(
            buf[(after_x, row_y)].symbol(),
            " ",
            "{case_name}: space after label must not be overwritten"
        );
        assert_eq!(
            buf[(after_x + 1, row_y)].symbol(),
            "B",
            "{case_name}: trailing glyph must align with layout column"
        );
        assert_eq!(
            page.hit(after_x + 1, 0, 0, 3),
            Some((0, b_offset)),
            "{case_name}: hit test must match rendered column of B"
        );
    }
}

#[test]
fn incremental_multiline_image_window_expansion_avoids_double_counting() {
    use crop::Rope;

    // Separate each multiline image with a blank line so each image forms its
    // own paragraph checkpoint for incremental Preview updates.
    let mut doc = String::new();
    for i in 0..120 {
        doc.push_str(&format!("![a{i}\nb{i}\nc{i}](pic.png)\n\n"));
    }
    let mut cache = crate::markdown::SyntaxCache::default();
    let mut rope = Rope::from(doc.as_str());
    let mut preview = crate::markdown::Preview::new(&doc, &mut cache);

    // Apply a length-changing local edit in the middle so Preview.edit produces
    // three distinct segments (unchanged prefix, edited middle, and non-zero
    // shifted suffix).
    let mid = doc.find("a60").unwrap();
    let replacement = "edited_longer_60";
    let before = rope.clone();
    rope.replace(mid..mid + 3, replacement);
    assert!(preview.update(&before, &rope, mid..mid + 3, replacement.len()));

    let view = crate::layout::View {
        width: 40,
        height: 10,
        kitty: false,
    };
    let focus = rope.byte_of_line(240);
    let window = view.window(&rope, &preview, focus);
    let first_line = rope.line_of_byte(window.start);
    let last_line = rope.line_of_byte(window.start + window.text.len());
    // Each 4-line block (3-line image + blank line) displays as 2 rows, so
    // margin = 14 displayed rows needs 28 source lines on each side.
    assert!(first_line <= 240 - 28, "first_line={first_line}");
    assert!(last_line >= 240 + 28, "last_line={last_line}");

    // Verify incremental helpers across ranges crossing both edit boundaries as
    // well as ranges strictly inside the shifted suffix.
    let full_text = rope.to_string();
    let fresh = crate::markdown::parse(&full_text, &mut cache);
    let fresh_md = fresh.formats(&full_text, 0..full_text.len(), usize::MAX, None);
    for range in [
        rope.byte_of_line(50)..rope.byte_of_line(350),
        rope.byte_of_line(280)..rope.byte_of_line(420),
        rope.byte_of_line(10)..rope.byte_of_line(245),
    ] {
        let expected_start: usize = fresh_md
            .images
            .iter()
            .filter(|img| range.start <= img.range.start && img.range.start < range.end)
            .map(|img| {
                rope.line_of_byte(img.range.end)
                    .saturating_sub(rope.line_of_byte(img.range.start))
            })
            .sum();
        let expected_end: usize = fresh_md
            .images
            .iter()
            .filter(|img| range.start < img.range.end && img.range.end <= range.end)
            .map(|img| {
                rope.line_of_byte(img.range.end)
                    .saturating_sub(rope.line_of_byte(img.range.start))
            })
            .sum();
        assert_eq!(
            preview.extra_image_lines_starting_in(&rope, range.clone()),
            expected_start
        );
        assert_eq!(
            preview.extra_image_lines_ending_in(&rope, range),
            expected_end
        );
    }
}

#[test]
fn mouse_gesture_defers_async_image_completion_until_release() {
    use crossterm::event::Event;
    use crossterm::event::KeyEvent;
    use crossterm::event::MouseButton;
    use crossterm::event::MouseEvent;
    use crossterm::event::MouseEventKind;

    let dir = tempfile::tempdir().unwrap();
    let img = image::RgbaImage::from_pixel(40, 40, image::Rgba([20, 120, 200, 255]));
    img.save(dir.path().join("x.png")).unwrap();

    let source = "![x](x.png)\n\nAfter".to_string();
    let after_offset = source.find("After").unwrap();
    let mut editor = crate::Editor::new(
        vec![Tab::new(dir.path().join("note.md"), Document::new(source))],
        true,
    );
    // Start with cursor on "After" so the image is collapsed and shows the
    // "Loading x..." caption (width 12) before async decoding finishes, then
    // shrinks to "x" (width 1) once decoded.
    editor.tabs[0].selection = Selection::at(after_offset);
    let now = Instant::now();

    // Find the caption row dynamically on the first async layout pass by
    // computing the image's block rows (40x40 at 10x20 cell = 2 slice rows, so
    // row 2 is the caption row).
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

    // Wait long enough for the tiny 40x40 PNG to finish decoding on the worker
    // thread while the mouse button is still pressed.
    let deadline = Instant::now() + Duration::from_secs(5);
    while editor.images.queued_decode_count() > 0 {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
    }
    std::thread::sleep(Duration::from_millis(40));

    // Releasing at column 8 on the same caption row must still resolve against
    // "Loading x..." (placing the cursor at 0 with an empty selection instead
    // of selecting 0..11 because the caption shrank to "x").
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

    // Once released, the next frame drains the completed decode immediately.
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
    use crossterm::event::Event;
    use crossterm::event::KeyEvent;

    let dir = tempfile::tempdir().unwrap();
    let img = image::RgbaImage::from_pixel(80, 60, image::Rgba([60, 80, 140, 255]));
    img.save(dir.path().join("pic.png")).unwrap();

    let source = "![Pic](pic.png)".to_string();
    let mut editor = crate::Editor::new(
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
fn inline_image_starting_inside_prepend_grapheme_and_many_inline_images_on_one_line() {
    let mut cache = crate::markdown::SyntaxCache::default();

    // U+0600 (Arabic Number Sign, Prepend) merges with the following `!`, so
    // `![a](a.png)` starts mid-grapheme. It must not stall the iterator and
    // prevent `![b](b.png)` from rendering as an inline image.
    let source = "\u{0600}![a](a.png) ![b](b.png)";
    let mut store = crate::images::ImageStore::synchronous();
    let mut ctx = crate::layout::ImageContext {
        store: &mut store,
        base_dir: None,
        cell: crate::images::CellSize::default(),
        revealed_inline: None,
        stable_preview: None,
        kitty_graphics: false,
    };
    let page = crate::layout::layout_with_images(
        source,
        Selection::at(source.len()),
        crate::find::Highlights::default(),
        60,
        6,
        false,
        &mut cache,
        Some(&mut ctx),
    );
    let labels: Vec<&str> = page
        .rows
        .iter()
        .flat_map(|r| r.inline_images.iter())
        .filter_map(|img| img.label.as_deref())
        .collect();
    assert_eq!(labels, vec!["[img: b]"]);

    // Many inline images on a single long line (both ASCII- and
    // non-ASCII-preceded) must classify and check grapheme starts in linear
    // time.
    for long_line in ["![a](x.png) ".repeat(1500), "界![a](x.png)".repeat(1500)] {
        let mut store2 = crate::images::ImageStore::synchronous();
        let mut ctx2 = crate::layout::ImageContext {
            store: &mut store2,
            base_dir: None,
            cell: crate::images::CellSize::default(),
            revealed_inline: None,
            stable_preview: None,
            kitty_graphics: true,
        };
        let long_page = crate::layout::layout_with_images(
            &long_line,
            Selection::at(long_line.len()),
            crate::find::Highlights::default(),
            80,
            20,
            false,
            &mut cache,
            Some(&mut ctx2),
        );
        assert!(long_page.rows.iter().all(|r| r.block_image.is_none()));
        let inline_count: usize = long_page.rows.iter().map(|r| r.inline_images.len()).sum();
        assert_eq!(inline_count, 1500);
    }
}

#[test]
fn dragging_from_revealed_image_source_into_preview_selects_forward() {
    use crossterm::event::Event;
    use crossterm::event::MouseButton;
    use crossterm::event::MouseEvent;
    use crossterm::event::MouseEventKind;

    let dir = tempfile::tempdir().unwrap();
    let img = image::RgbaImage::from_pixel(120, 80, image::Rgba([20, 90, 160, 255]));
    img.save(dir.path().join("diagram.png")).unwrap();

    let source = "![Arch](diagram.png)\n\nAfter".to_string();
    let source_end = "![Arch](diagram.png)".len();
    let mut editor = crate::Editor::new(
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

    // A plain click on the revealed preview slice still places the cursor at 0.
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
fn resize_event_without_grid_clear_preserves_transmitted_image_state() {
    use crossterm::event::Event;

    let dir = tempfile::tempdir().unwrap();
    let img = image::RgbaImage::from_pixel(80, 60, image::Rgba([90, 40, 130, 255]));
    img.save(dir.path().join("pic.png")).unwrap();

    let mut editor = crate::Editor::new(
        vec![Tab::new(
            dir.path().join("note.md"),
            Document::new("![Pic](pic.png)".into()),
        )],
        true,
    );
    editor.images = crate::images::ImageStore::synchronous();
    let now = Instant::now();
    // Lay out once and mark the cached image as transmitted.
    editor.send(Event::FocusGained, 60, 12, now);
    let view = crate::layout::View {
        width: 60,
        height: 11,
        kitty: true,
    };
    let index = editor.tabs[0].document.preview(&mut editor.syntax);
    let window = view.window(&editor.tabs[0].document.text, index, 0);
    let mut ctx = crate::layout::ImageContext {
        store: &mut editor.images,
        base_dir: Some(dir.path()),
        cell: editor.cell,
        revealed_inline: None,
        stable_preview: None,
        kitty_graphics: true,
    };
    let mut page = view.page_with_images(
        &window,
        index,
        editor.tabs[0].selection,
        crate::find::Highlights::default(),
        Some(&mut ctx),
    );
    page.prepare_visible_images(&mut editor.images, 0, view.height);
    let id = page
        .rows
        .iter()
        .find_map(|r| match r.block_image {
            Some(crate::layout::BlockImageRow::Slice { image_id, .. }) => image_id,
            _ => None,
        })
        .expect("ready image id");
    editor.images.mark_transmitted(id);
    assert!(editor.images.image_data(id).unwrap().3);

    // Receiving Event::Resize alone (without Ratatui clearing the fullscreen
    // grid via CSI 2J) must not clear transmitted flags.
    editor.send(Event::Resize(60, 12), 60, 12, now);
    assert!(editor.images.image_data(id).unwrap().3);
}

#[test]
fn collapsed_reference_image_includes_trailing_brackets_for_block_and_inline() {
    let dir = tempfile::tempdir().unwrap();
    image::RgbaImage::from_pixel(80, 60, image::Rgba([20, 150, 80, 255]))
        .save(dir.path().join("photo.png"))
        .unwrap();

    let mut cache = crate::markdown::SyntaxCache::default();
    let standalone = "![photo][]\n\n[photo]: photo.png";
    let index = crate::markdown::parse(standalone, &mut cache);
    let md = index.formats(standalone, 0..standalone.len(), usize::MAX, None);
    assert_eq!(md.images.len(), 1);
    assert_eq!(&standalone[md.images[0].range.clone()], "![photo][]");

    let mut store = crate::images::ImageStore::synchronous();
    let mut ctx = crate::layout::ImageContext {
        store: &mut store,
        base_dir: Some(dir.path()),
        cell: crate::images::CellSize::default(),
        revealed_inline: None,
        stable_preview: None,
        kitty_graphics: true,
    };
    let page = crate::layout::layout_with_images(
        standalone,
        Selection::at(standalone.len()),
        crate::find::Highlights::default(),
        60,
        12,
        true,
        &mut cache,
        Some(&mut ctx),
    );
    assert!(matches!(
        page.rows[0].block_image,
        Some(crate::layout::BlockImageRow::Slice { .. })
    ));

    // Inline collapsed reference must not leave trailing `[]` visible.
    let inline = "Before ![photo][] after\n\n[photo]: photo.png";
    let mut ctx2 = crate::layout::ImageContext {
        store: &mut store,
        base_dir: Some(dir.path()),
        cell: crate::images::CellSize::default(),
        revealed_inline: None,
        stable_preview: None,
        kitty_graphics: true,
    };
    let inline_page = crate::layout::layout_with_images(
        inline,
        Selection::at(inline.len()),
        crate::find::Highlights::default(),
        60,
        12,
        false,
        &mut cache,
        Some(&mut ctx2),
    );
    let row_text: String = inline_page.rows[0].glyphs.iter().map(|g| g.text).collect();
    assert!(
        !row_text.contains("[]"),
        "unexpected brackets in {row_text:?}"
    );
    assert_eq!(inline_page.rows[0].inline_images.len(), 1);
}

#[test]
fn scroll_anchor_clamps_to_collapsing_failed_image_block() {
    use crop::Rope;

    let dir = tempfile::tempdir().unwrap();
    // Valid 200x160 PNG header (produces multiple loading slice rows) with
    // corrupt payload so background decode fails and collapses to 1 error row.
    let mut corrupt_png = b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR".to_vec();
    corrupt_png.extend_from_slice(&200u32.to_be_bytes());
    corrupt_png.extend_from_slice(&160u32.to_be_bytes());
    corrupt_png.extend_from_slice(&[8, 6, 0, 0, 0, 0, 0, 0, 0]);
    std::fs::write(dir.path().join("bad.png"), &corrupt_png).unwrap();

    let doc = "![Bad](bad.png)\n\nLine 1\nLine 2\nLine 3\nLine 4\nLine 5\n";
    let mut cache = crate::markdown::SyntaxCache::default();
    let preview = crate::markdown::Preview::new(doc, &mut cache);
    let rope = Rope::from(doc);
    let view = crate::layout::View {
        width: 60,
        height: 15,
        kitty: true,
    };
    let window = view.window(&rope, &preview, 0);
    let mut store = crate::images::ImageStore::default();

    // Frame 1 (loading): image occupies multiple slice rows; anchor at slice 3.
    let anchor = {
        let mut ctx = crate::layout::ImageContext {
            store: &mut store,
            base_dir: Some(dir.path()),
            cell: crate::images::CellSize::default(),
            revealed_inline: None,
            stable_preview: None,
            kitty_graphics: true,
        };
        let mut page = view.page_with_images(
            &window,
            &preview,
            Selection::at(doc.len()),
            crate::find::Highlights::default(),
            Some(&mut ctx),
        );
        page.prepare_visible_images(&mut store, 0, view.height);
        assert!(matches!(
            page.rows[3].block_image,
            Some(crate::layout::BlockImageRow::Slice { .. })
        ));
        page.anchor(3)
    };

    let deadline = Instant::now() + Duration::from_secs(5);
    while store.has_pending() {
        store.poll_finished();
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
    }

    // Frame 2 (failed): image collapses to 1 error label row at index 0.
    // Resolving the saved slice-3 anchor must clamp to row 0 (the error label),
    // not jump down into "Line 2".
    let mut ctx = crate::layout::ImageContext {
        store: &mut store,
        base_dir: Some(dir.path()),
        cell: crate::images::CellSize::default(),
        revealed_inline: None,
        stable_preview: None,
        kitty_graphics: true,
    };
    let mut page = view.page_with_images(
        &window,
        &preview,
        Selection::at(doc.len()),
        crate::find::Highlights::default(),
        Some(&mut ctx),
    );
    page.prepare_visible_images(&mut store, 0, view.height);
    assert!(matches!(
        page.rows[0].block_image,
        Some(crate::layout::BlockImageRow::Label { .. })
    ));
    assert_eq!(page.resolve(anchor), 0);
}

#[test]
fn large_highlighted_code_fence_keeps_window_lookup_local_and_marks_no_image() {
    use crop::Rope;

    let mut doc = String::from("```rust\n");
    for i in 0..200 {
        doc.push_str(&format!("let value_{i}: usize = {i};\n"));
    }
    doc.push_str("```\n");

    let mut cache = crate::markdown::SyntaxCache::default();
    let preview = crate::markdown::Preview::new(&doc, &mut cache);
    let rope = Rope::from(doc.as_str());
    let start = rope.byte_of_line(190);
    let end = rope.byte_len();
    let sub = preview.window(start..end);
    let md = sub.formats(&doc[start..end], start..end, usize::MAX, None);
    // All bytes inside the fence must be marked no_image.
    assert!(md.formats[start].no_image);
    // And syntax-color spans from lines 0..180 must not have been copied into
    // the tail window (verifying `furthest_end` was not polluted by the fence).
    let full = crate::markdown::parse(&doc, &mut cache);
    assert!(
        sub.span_count() * 5 < full.span_count(),
        "tail window copied {} spans out of {}",
        sub.span_count(),
        full.span_count()
    );
    // Direct sanity check: formatting the tail window works cleanly and marks
    // syntax colors on the tail line.
    assert_ne!(md.formats[start].foreground, ratatui::style::Color::Reset);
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

    // Keep the same character grid (60, 12) but change pixel cell size: stale
    // geometry must also be invalidated.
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

    // Changing the document's base directory (for example via Save As into a
    // directory where the relative image does not exist) must also invalidate
    // the old stable preview rather than reusing the previous directory's
    // pixels.
    let other_dir = tempfile::tempdir().unwrap();
    {
        let mut ctx = crate::layout::ImageContext {
            store: &mut store,
            base_dir: Some(other_dir.path()),
            cell,
            revealed_inline: None,
            stable_preview: Some(&stable),
            kitty_graphics: true,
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
fn deferred_block_label_updates_hit_width_for_longer_placeholder() {
    use crop::Rope;

    let dir = tempfile::tempdir().unwrap();
    image::RgbaImage::from_pixel(20, 20, image::Rgba([20, 100, 180, 255]))
        .save(dir.path().join("a.png"))
        .unwrap();
    image::RgbaImage::from_pixel(20, 20, image::Rgba([180, 100, 20, 255]))
        .save(dir.path().join("b.png"))
        .unwrap();

    // Pre-populate cache with b.png (short caption "b", 2 cols wide), then
    // lay out a.png + b.png with a 1-image frame budget so b.png transitions
    // from "b" (width 2) to "[Image: b]" (width 10) during admission.
    let mut store = crate::images::ImageStore::with_limits(1, 16 * 1024 * 1024);
    let mut cache = crate::markdown::SyntaxCache::default();
    let doc = "![a](a.png)\n\n![b](b.png)\n";
    let b_start = doc.find("![b]").unwrap();
    let preview = crate::markdown::Preview::new(doc, &mut cache);
    let rope = Rope::from(doc);
    let view = crate::layout::View {
        width: 60,
        height: 20,
        kitty: true,
    };

    // First decode b.png so plan_geometry initially plans it as Ready with
    // short caption "b" (width 2).
    let b_only_doc = "![b](b.png)\n";
    let b_preview = crate::markdown::Preview::new(b_only_doc, &mut cache);
    let b_rope = Rope::from(b_only_doc);
    let b_window = view.window(&b_rope, &b_preview, 0);
    {
        let mut ctx = crate::layout::ImageContext {
            store: &mut store,
            base_dir: Some(dir.path()),
            cell: crate::images::CellSize::default(),
            revealed_inline: None,
            stable_preview: None,
            kitty_graphics: true,
        };
        let mut page = view.page_with_images(
            &b_window,
            &b_preview,
            Selection::at(b_only_doc.len()),
            crate::find::Highlights::default(),
            Some(&mut ctx),
        );
        page.prepare_visible_images(&mut store, 0, view.height);
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while store.has_pending() {
        store.poll_finished();
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
    }

    // Now lay out both images: a.png takes the 1-image budget and b.png is
    // deferred to "[Image: b]" (width 10).
    let window = view.window(&rope, &preview, 0);
    let mut ctx = crate::layout::ImageContext {
        store: &mut store,
        base_dir: Some(dir.path()),
        cell: crate::images::CellSize::default(),
        revealed_inline: None,
        stable_preview: None,
        kitty_graphics: true,
    };
    let mut page = view.page_with_images(
        &window,
        &preview,
        Selection::at(doc.len()),
        crate::find::Highlights::default(),
        Some(&mut ctx),
    );
    page.prepare_visible_images(&mut store, 0, view.height);

    let (label_row, label_text) = page
        .rows
        .iter()
        .enumerate()
        .find_map(|(i, row)| match &row.block_image {
            Some(crate::layout::BlockImageRow::Label {
                text,
                kind: crate::layout::ImageLabelKind::Plain,
                ..
            }) => Some((i, text.as_str())),
            _ => None,
        })
        .expect("deferred plain label row for b.png");
    assert_eq!(label_text, "[Image: b]");
    // Column 8 is inside "[Image: b]" (len 10) but beyond the original 2-col
    // caption width; both hit testing and image_at must target b.png there.
    let hit = page.hit(8, label_row as u16, 0, view.height);
    assert_eq!(hit, Some((label_row, b_start)));
    assert!(page.image_at(8, hit.unwrap()).is_some());
}

#[test]
fn mouse_drag_freezes_image_geometry_when_missing_file_appears_mid_gesture() {
    use crossterm::event::Event;
    use crossterm::event::MouseButton;
    use crossterm::event::MouseEvent;
    use crossterm::event::MouseEventKind;

    let dir = tempfile::tempdir().unwrap();
    let source = "![Missing](new.png)\n\nTarget line".to_string();
    let target_start = source.find("Target").unwrap();
    let mut editor = crate::Editor::new(
        vec![Tab::new(dir.path().join("note.md"), Document::new(source))],
        true,
    );
    editor.images = crate::images::ImageStore::synchronous();
    editor.tabs[0].selection = Selection::at(target_start);
    let now = Instant::now();

    // Before new.png exists: row 0 is the 1-row missing placeholder, row 1 is
    // blank, row 2 is "Target line". Start dragging across "Target line".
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

    // Create a tall PNG on disk mid-drag. Without gesture freezing, row 0 would
    // expand into multiple preview rows and push "Target line" off row 2.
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
fn html_anchor_wrapping_img_exposes_link_target_in_inline_and_block_html() {
    use crossterm::event::Event;
    use crossterm::event::MouseButton;
    use crossterm::event::MouseEvent;
    use crossterm::event::MouseEventKind;

    let mut cache = crate::markdown::SyntaxCache::default();
    let mut store = crate::images::ImageStore::synchronous();

    // 1. Inline HTML `<a href="#title"><img src="pic.png"></a>`.
    let inline_doc = "Click <a href=\"#title\"><img src=\"pic.png\"></a> here\n\n# Title";
    let title_offset = inline_doc.find("# Title").unwrap();
    let mut editor = crate::Editor::new(
        vec![Tab::new(
            std::path::PathBuf::from("note.md"),
            Document::new(inline_doc.into()),
        )],
        false,
    );
    editor.images = crate::images::ImageStore::synchronous();
    editor.tabs[0].selection = Selection::at(0);
    let now = Instant::now();
    // Ctrl-click on the inline image placeholder must follow `#title` instead
    // of trying to open `pic.png`.
    let img_col = "Click <a href=\"#title\">".len() as u16;
    for kind in [
        MouseEventKind::Down(MouseButton::Left),
        MouseEventKind::Up(MouseButton::Left),
    ] {
        editor.send(
            Event::Mouse(MouseEvent {
                kind,
                column: img_col,
                row: 0,
                modifiers: KeyModifiers::CONTROL,
            }),
            80,
            10,
            now,
        );
    }
    assert_eq!(editor.tabs[0].selection, Selection::at(title_offset));

    // 2. Block HTML `<div>\n<a href="#title">\n<img
    //    src="pic.png">\n</a>\n</div>`.
    let block_doc = "<div>\n<a href=\"#title\">\n<img src=\"pic.png\">\n</a>\n</div>\n\n# Title";
    let mut ctx = crate::layout::ImageContext {
        store: &mut store,
        base_dir: None,
        cell: crate::images::CellSize::default(),
        revealed_inline: None,
        stable_preview: None,
        kitty_graphics: true,
    };
    let page = crate::layout::layout_with_images(
        block_doc,
        Selection::at(block_doc.len()),
        crate::find::Highlights::default(),
        80,
        15,
        false,
        &mut cache,
        Some(&mut ctx),
    );
    let img_row = page
        .rows
        .iter()
        .position(|r| r.block_image.is_some())
        .expect("block image row");
    let hit = page.hit(1, img_row as u16, 0, 15).expect("hit block image");
    assert_eq!(page.link(1, hit), Some(&Target::Url("#title".into())));
}

#[test]
fn raw_html_script_excludes_images_across_blank_lines_and_incremental_edits() {
    let mut cache = crate::markdown::SyntaxCache::default();
    let doc = concat!(
        "Hello <script>\n\n",
        "const s = '<img src=\"photo.png\">';\n\n",
        "![md](photo.png)\n\n",
        "</script>\n\n",
        "![ok](real.png)"
    );
    let index = crate::markdown::parse(doc, &mut cache);
    let md = index.formats(doc, 0..doc.len(), usize::MAX, None);
    assert_eq!(md.images.len(), 1);
    assert_eq!(md.images[0].src, "real.png");

    // Incremental edit inserting an unclosed `<script>` in an earlier paragraph
    // must force a full reparse and hide images in later paragraphs.
    let mut document = Document::new("Intro\n\n<img src=\"photo.png\">\n\nTail".into());
    let before = document.preview(&mut cache);
    let before_full = document.source().to_owned();
    let before_md = before.window(0..before_full.len()).formats(
        &before_full,
        0..before_full.len(),
        usize::MAX,
        None,
    );
    assert_eq!(before_md.images.len(), 1);

    document.replace(Selection::at(5), 5..5, " <script>", None);
    let after = document.preview(&mut cache);
    let after_full = document.source().to_owned();
    let after_md = after.window(0..after_full.len()).formats(
        &after_full,
        0..after_full.len(),
        usize::MAX,
        None,
    );
    assert!(after_md.images.is_empty());
}

#[test]
fn incomplete_multiline_image_longer_than_margin_retains_stable_preview() {
    use crossterm::event::Event;
    use crossterm::event::KeyEvent;

    let dir = tempfile::tempdir().unwrap();
    image::RgbaImage::from_pixel(80, 60, image::Rgba([30, 140, 90, 255]))
        .save(dir.path().join("pic.png"))
        .unwrap();

    // Build a 25-line standalone HTML <img> (longer than margin = height + 4 =
    // 10 when body height = 6).
    let mut source = String::from("<img\n");
    for i in 0..23 {
        source.push_str(&format!("  data-line-{i}=\"{i}\"\n"));
    }
    source.push_str("  src=\"pic.png\">");
    let end = source.len();

    let mut editor = crate::Editor::new(
        vec![Tab::new(dir.path().join("note.md"), Document::new(source))],
        true,
    );
    editor.images = crate::images::ImageStore::synchronous();
    editor.tabs[0].selection = Selection::at(end);
    let now = Instant::now();

    // First frame establishes stable_image_preview across all 25 lines, then
    // Backspace deletes the closing `>` so the image disappears from the
    // Markdown index.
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
fn html_block_linked_images_preserve_source_order_and_share_link_targets() {
    let mut cache = crate::markdown::SyntaxCache::default();
    let mut source = String::from("<div>\n<img src=\"first.png\" alt=\"First\">\n");
    for i in 0..120 {
        source.push_str(&format!("<p>filler line {i}</p>\n"));
    }
    source.push_str(
        "<a href=\"https://example.com/shared-target\"><img src=\"second.png\" \
         alt=\"Second\"><img src=\"third.png\" alt=\"Third\"></a>\n</div>\n",
    );

    let document = Document::new(source.clone());
    let preview = document.preview(&mut cache);
    // Querying only the top slice must still find `first.png` cleanly, which
    // depends on `Index::spans` staying sorted in source order.
    let top_end = source.find("<p>filler line 0").unwrap();
    let top_md = preview
        .window(0..top_end)
        .formats(&source, 0..top_end, usize::MAX, None);
    assert_eq!(top_md.images.len(), 1);
    assert_eq!(top_md.images[0].src, "first.png");

    // Both images wrapped by one `<a>` tag share the same Arc<str> URL target.
    let full_md =
        preview
            .window(0..source.len())
            .formats(&source, 0..source.len(), usize::MAX, None);
    assert_eq!(full_md.images.len(), 3);
    assert_eq!(full_md.links.len(), 2);
    match (&full_md.links[0].target, &full_md.links[1].target) {
        (Target::Url(first), Target::Url(second)) => {
            assert_eq!(first.as_ref(), "https://example.com/shared-target");
            assert!(
                std::sync::Arc::ptr_eq(first, second),
                "wrapped HTML images should share one Arc<str> link target"
            );
        }
        other => panic!("expected shared URL targets, got {other:?}"),
    }
}

#[test]
fn cross_block_html_anchor_links_images_across_blank_lines_and_incremental_edits() {
    let mut cache = crate::markdown::SyntaxCache::default();
    let doc = "<a href=\"#title\">\n\n<img src=\"photo.png\">\n\n</a>\n\n# Title";
    let index = crate::markdown::parse(doc, &mut cache);
    let md = index.formats(doc, 0..doc.len(), usize::MAX, None);
    assert_eq!(md.images.len(), 1);
    assert_eq!(md.links.len(), 1);
    assert_eq!(md.links[0].target, Target::Url("#title".into()));

    // Incrementally closing `<a href="#title">` in an earlier block forces a
    // full reparse and removes the inherited link from later blocks.
    let mut document =
        Document::new("<a href=\"#title\">\n\n<img src=\"photo.png\">\n\nTail".into());
    let before = document.preview(&mut cache);
    let before_src = document.source().to_owned();
    let before_md = before.window(0..before_src.len()).formats(
        &before_src,
        0..before_src.len(),
        usize::MAX,
        None,
    );
    assert_eq!(before_md.links.len(), 1);
    assert_eq!(before_md.links[0].target, Target::Url("#title".into()));

    let open_end = "<a href=\"#title\">".len();
    document.replace(Selection::at(open_end), open_end..open_end, "</a>", None);
    let after = document.preview(&mut cache);
    let after_src = document.source().to_owned();
    let after_md =
        after
            .window(0..after_src.len())
            .formats(&after_src, 0..after_src.len(), usize::MAX, None);
    assert_eq!(after_md.images.len(), 1);
    assert!(after_md.links.is_empty());
}

#[test]
fn incomplete_multiline_image_retains_stable_preview_when_scrolled_partially_offscreen() {
    use crossterm::event::Event;
    use crossterm::event::KeyEvent;
    use crossterm::event::MouseEvent;
    use crossterm::event::MouseEventKind;

    let dir = tempfile::tempdir().unwrap();
    image::RgbaImage::from_pixel(80, 60, image::Rgba([30, 140, 90, 255]))
        .save(dir.path().join("pic.png"))
        .unwrap();

    // 25-line standalone HTML <img> followed by trailing lines so the user can
    // scroll the top of the incomplete <img> out of the window while keeping
    // the cursor at its last line inside the window.
    let mut source = String::from("<img\n");
    for i in 0..23 {
        source.push_str(&format!("  data-line-{i}=\"{i}\"\n"));
    }
    source.push_str("  src=\"pic.png\">");
    let img_end = source.len();
    for i in 0..40 {
        source.push_str(&format!("\ntrailing line {i}"));
    }

    let mut editor = crate::Editor::new(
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

    // Scroll down several wheel steps so line 0 of the <img> leaves the layout
    // window while the cursor on line 24 stays inside the window.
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
        "rendered page must include preview rows when scrolling back upward toward an incomplete \
         multiline image"
    );
}

#[test]
fn double_clicking_revealed_image_source_selects_word_instead_of_whole_element() {
    use crossterm::event::Event;
    use crossterm::event::MouseButton;
    use crossterm::event::MouseEvent;
    use crossterm::event::MouseEventKind;

    let dir = tempfile::tempdir().unwrap();
    let sub = dir.path().join("directory");
    std::fs::create_dir_all(&sub).unwrap();
    image::RgbaImage::from_pixel(40, 20, image::Rgba([40, 120, 200, 255]))
        .save(sub.join("file.png"))
        .unwrap();

    // 1. Revealed block image: double-clicking `directory` in the source row
    //    must select only `directory`, while double-clicking the preview row
    //    below must still select the entire image element.
    let block_src = "![name](directory/file.png)\n";
    let mut editor = crate::Editor::new(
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

    // Double-clicking the rendered preview row (row 1, below revealed source)
    // selects the whole image element.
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

    // 2. Inline image: double-clicking a word in already-revealed inline source
    //    selects only that word, while double-clicking a collapsed inline image
    //    still selects the whole element.
    let inline_src = "See ![name](directory/file.png) here";
    let img_start = inline_src.find("![").unwrap();
    let img_end = inline_src.find(')').unwrap() + 1;
    let mut inline_ed = crate::Editor::new(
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

    // Now the inline image is revealed; double-clicking `directory` must select
    // only `directory`.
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
fn html_comments_across_blocks_and_unquoted_trailing_slash_urls() {
    let mut cache = crate::markdown::SyntaxCache::default();

    // 1. HTML comment opened inside an HTML block suppresses images across
    //    blank lines until `-->` closes it.
    let doc = concat!(
        "<div>\n<!--\n\n",
        "<img src='x.png'>\n\n",
        "![md](y.png)\n\n",
        "-->\n</div>\n\n",
        "![ok](real.png)"
    );
    let index = crate::markdown::parse(doc, &mut cache);
    let md = index.formats(doc, 0..doc.len(), usize::MAX, None);
    assert_eq!(md.images.len(), 1);
    assert_eq!(md.images[0].src, "real.png");

    // Incremental edit inserting `<!--` into an earlier HTML block forces a
    // full reparse and hides the later image.
    let mut document = Document::new("<div>\n\n<img src='x.png'>\n\n</div>".into());
    let before = document.preview(&mut cache);
    let before_src = document.source().to_owned();
    let before_md = before.window(0..before_src.len()).formats(
        &before_src,
        0..before_src.len(),
        usize::MAX,
        None,
    );
    assert_eq!(before_md.images.len(), 1);

    document.replace(Selection::at(5), 5..5, "\n<!--", None);
    let after = document.preview(&mut cache);
    let after_src = document.source().to_owned();
    let after_md =
        after
            .window(0..after_src.len())
            .formats(&after_src, 0..after_src.len(), usize::MAX, None);
    assert!(after_md.images.is_empty());

    // 2. Trailing `/` inside an unquoted HTML attribute belongs to the value,
    //    not a self-closing tag delimiter.
    let linked = "<a href=https://example.com/><img src=\"pic.png\"></a>";
    let linked_index = crate::markdown::parse(linked, &mut cache);
    let linked_md = linked_index.formats(linked, 0..linked.len(), usize::MAX, None);
    assert_eq!(linked_md.images.len(), 1);
    assert_eq!(linked_md.links.len(), 1);
    assert_eq!(
        linked_md.links[0].target,
        Target::Url("https://example.com/".into())
    );

    // Apostrophe inside an unquoted value in an HTML block must not swallow
    // the following href.
    let quoted_in_unquoted =
        "<div>\n<a title=don't href=https://example.com/path/><img src=\"pic.png\"></a>\n</div>";
    let q_index = crate::markdown::parse(quoted_in_unquoted, &mut cache);
    let q_md = q_index.formats(
        quoted_in_unquoted,
        0..quoted_in_unquoted.len(),
        usize::MAX,
        None,
    );
    assert_eq!(q_md.images.len(), 1);
    assert_eq!(q_md.links.len(), 1);
    assert_eq!(
        q_md.links[0].target,
        Target::Url("https://example.com/path/".into())
    );

    // 3. Empty HTML comments (`<!-->` and `<!--->`) are self-contained and do
    //    not suppress subsequent images or disable incremental parsing.
    let empty_inline = "Before <!--> ![a](a.png) and <!---> ![b](b.png)";
    let ei_index = crate::markdown::parse(empty_inline, &mut cache);
    assert!(!ei_index.has_cross_block_html);
    let ei_md = ei_index.formats(empty_inline, 0..empty_inline.len(), usize::MAX, None);
    assert_eq!(ei_md.images.len(), 2);
    assert_eq!(ei_md.images[0].src, "a.png");
    assert_eq!(ei_md.images[1].src, "b.png");

    let empty_block = "<div>\n<!--><img src=\"a.png\"><!---><img src=\"b.png\">\n</div>";
    let eb_index = crate::markdown::parse(empty_block, &mut cache);
    assert!(!eb_index.has_cross_block_html);
    let eb_md = eb_index.formats(empty_block, 0..empty_block.len(), usize::MAX, None);
    assert_eq!(eb_md.images.len(), 2);

    // 4. Self-contained HTML comments (`<!-- toc -->`) preserve incremental
    //    parsing for unrelated edits elsewhere in the document.
    let mut long_doc = String::from("<!-- toc -->\n\n");
    for i in 0..40 {
        long_doc.push_str(&format!("Paragraph {i} body text.\n\n"));
    }
    let mut preview = crate::markdown::Preview::new(&long_doc, &mut cache);
    let before = crop::Rope::from(long_doc.as_str());
    let mut after = before.clone();
    let edit_pos = long_doc.find("Paragraph 35").unwrap();
    after.replace(edit_pos..edit_pos, "Updated ");
    assert!(
        preview.update(&before, &after, edit_pos..edit_pos, "Updated ".len()),
        "self-contained HTML comment must not disable incremental parsing"
    );

    // 5. Standard HTML named character references are decoded in image `src`,
    //    `alt`, and wrapping `<a href>` attributes.
    let named = "<a href=\"https://example.com/caf&eacute;.html?a=1&copy=2\"><img \
                 src=\"caf&eacute;.png\" alt=\"A&nbsp;B &mdash; C\"></a>";
    let named_idx = crate::markdown::parse(named, &mut cache);
    let named_md = named_idx.formats(named, 0..named.len(), usize::MAX, None);
    assert_eq!(named_md.images.len(), 1);
    assert_eq!(named_md.images[0].src, "café.png");
    assert_eq!(named_md.images[0].alt, "A\u{00A0}B \u{2014} C");
    assert_eq!(named_md.links.len(), 1);
    assert_eq!(
        named_md.links[0].target,
        Target::Url("https://example.com/café.html?a=1&copy=2".into())
    );
}

#[test]
fn async_image_open_error_preserves_active_save_conflict_prompt() {
    use crossterm::event::Event;
    use crossterm::event::KeyEvent;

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

    let mut editor = crate::Editor::new(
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

    // Queue an async image open that fails validation on the background thread.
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
    use crossterm::event::Event;
    use crossterm::event::MouseButton;
    use crossterm::event::MouseEvent;
    use crossterm::event::MouseEventKind;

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
    let first = crate::poll_next_input_or_image(
        &mut store,
        false,
        |_timeout| Ok(!queued.borrow().is_empty()),
        || Ok(queued.borrow_mut().pop_front().expect("queued event")),
    )
    .unwrap();
    assert_eq!(
        first,
        Some(click),
        "already-queued mouse input must be returned before applying background image completions"
    );

    // Once input is drained, the completed background image wakes the loop.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        assert!(Instant::now() < deadline, "expected completed image wakeup");
        let next = crate::poll_next_input_or_image(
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
fn excluded_image_descriptions_isolate_html_and_trailing_cr_keeps_caret_on_image_row() {
    use crossterm::event::Event;
    use crossterm::event::KeyEvent;

    // 1. HTML tags inside Markdown image alt text in headings or tables must
    //    not leak raw-text or anchor state to subsequent images.
    let mut cache = crate::markdown::SyntaxCache::default();
    let heading_doc = "# ![<title> card](logo.png)\n\n![ok](real.png)";
    let heading_idx = crate::markdown::parse(heading_doc, &mut cache);
    let heading_md = heading_idx.formats(heading_doc, 0..heading_doc.len(), usize::MAX, None);
    assert_eq!(heading_md.images.len(), 1);
    assert_eq!(heading_md.images[0].src, "real.png");

    let table_doc =
        "| ![<a href=\"https://evil.example\">card](logo.png) |\n| --- |\n\n![ok](real.png)";
    let table_idx = crate::markdown::parse(table_doc, &mut cache);
    let table_md = table_idx.formats(table_doc, 0..table_doc.len(), usize::MAX, None);
    assert_eq!(table_md.images.len(), 1);
    assert_eq!(table_md.images[0].src, "real.png");
    assert!(
        table_md.links.is_empty(),
        "anchor inside excluded table image description must not leak to later images"
    );

    // 2. Trailing lone `\r` at EOF keeps the image row and Ctrl-End / Home
    //    caret consistent on the second line instead of falling back to row 0.
    let dir = tempfile::tempdir().unwrap();
    image::RgbaImage::from_pixel(40, 20, image::Rgba([20, 120, 200, 255]))
        .save(dir.path().join("photo.png"))
        .unwrap();
    let source = "first\n![x](photo.png)\r";
    let mut editor = crate::Editor::new(
        vec![Tab::new(
            dir.path().join("note.md"),
            Document::new(source.into()),
        )],
        true,
    );
    editor.images = crate::images::ImageStore::synchronous();
    let now = Instant::now();
    editor.send(
        Event::Key(KeyEvent::new(KeyCode::End, KeyModifiers::CONTROL)),
        80,
        10,
        now,
    );
    assert_eq!(editor.tabs[0].selection.cursor, source.len());
    editor.send(
        Event::Key(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE)),
        80,
        10,
        now,
    );
    assert_eq!(
        editor.tabs[0].selection.cursor,
        "first\n".len(),
        "Home after Ctrl-End on trailing lone CR must land at the start of line 2, not line 1"
    );
}

#[test]
fn unedited_failed_decode_shows_error_fallback_and_combining_mark_search_reveals_inline_image() {
    let dir = tempfile::tempdir().unwrap();

    // 1. A truncated PNG with valid IHDR (100x200 -> 10 loading rows) starts as
    //    Pending while cursor sits on line 0; once the unedited initial decode
    //    fails, the editor must show the compact error fallback instead of
    //    retaining 10 empty loading rows.
    let mut trunc_png = b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR".to_vec();
    trunc_png.extend_from_slice(&100u32.to_be_bytes());
    trunc_png.extend_from_slice(&200u32.to_be_bytes());
    trunc_png.extend_from_slice(&[8, 6, 0, 0, 0, 0, 0, 0, 0]);
    std::fs::write(dir.path().join("trunc.png"), &trunc_png).unwrap();

    let mut editor = crate::Editor::new(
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
    };
    // Frame 1: async decode queued -> establishes Pending stable_image_preview.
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
            base_dir: Some(dir.path()),
            cell: editor.cell,
            revealed_inline: None,
            stable_preview: tab.stable_image_preview.as_ref(),
            kitty_graphics: true,
        };
        let mut page = view.page_with_images(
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
        let index = tab.document.preview(&mut editor.syntax);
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

    // 2. Searching for a combining mark immediately following an inline image
    //    (`![a](ok.png)\u{0301}`) reveals the inline image so the match inside
    //    that final grapheme is visible.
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
fn queued_events_drain_before_failed_image_collapses_and_combining_end_keeps_inline_reveal() {
    use crossterm::event::Event;
    use crossterm::event::KeyEvent;
    use crossterm::event::MouseButton;
    use crossterm::event::MouseEvent;
    use crossterm::event::MouseEventKind;

    let dir = tempfile::tempdir().unwrap();

    // 1. Multiple queued input events (such as Esc followed by a mouse click)
    //    must drain before a failed background decode collapses a tall image,
    //    so the click targets the row shown on screen.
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
    let mut editor = crate::Editor::new(vec![tab], true);
    let now = Instant::now();
    let term_size = ratatui::layout::Size::new(80, 20);

    // Frame 0 queues the background decode and records which screen row
    // renders "Target" below the tall pending image.
    let mut target_row = None;
    let initial = std::cell::RefCell::new(std::collections::VecDeque::from([Event::Key(
        KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
    )]));
    let _ = crate::step_editor(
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

    // Wait briefly so the tiny corrupt JPEG finishes failing on the background
    // thread and is waiting in the worker response channel.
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
        let _ = crate::step_editor(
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
    let _ = crate::step_editor(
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
    let _ = crate::step_editor(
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

    // 2. Clicking an inline image followed by a combining mark, pressing End,
    //    and clicking inside the revealed source keeps the reveal active and
    //    places the caret cleanly instead of collapsing and selecting 4..8.
    write_test_png(&dir.path().join("i.png"), 20, 20, [10, 120, 200, 255]);
    let inline_note = dir.path().join("combining_end.md");
    let inline_src = "See ![icon](i.png)\u{0301}";
    let mut inline_editor = crate::Editor::new(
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

    // Click column 8 inside the revealed source; the image must stay revealed
    // and place the caret at byte 8 rather than selecting 4..8.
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
    use crossterm::event::Event;
    use crossterm::event::KeyEvent;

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
    let mut editor = crate::Editor::new(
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

    // 1b. Image-open errors arriving while Save As is open also stay deferred
    //     until Save As closes.
    let mut untitled = crate::Editor::new(vec![Tab::from_stdin(Document::untitled())], true);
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

    // 2. Character references like `--&gt;` in text or image alt text must not
    //    prematurely close an open cross-block HTML comment.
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
    let srcs: Vec<&str> = md.images.iter().map(|img| img.src.as_str()).collect();
    assert_eq!(srcs, vec!["shown.png"]);
}

#[test]
fn save_failure_beats_deferred_open_error_queued_input_freezes_fs_and_multiline_collapse_anchors() {
    use crossterm::event::Event;
    use crossterm::event::KeyEvent;
    use crossterm::event::MouseButton;
    use crossterm::event::MouseEvent;
    use crossterm::event::MouseEventKind;

    let dir = tempfile::tempdir().unwrap();
    let now = Instant::now();
    let term_size = ratatui::layout::Size::new(80, 20);

    // 1. If a background image-open error is pending during a save conflict and
    //    Ctrl-O fails to save, the save failure message must be displayed first
    //    rather than immediately overwritten by the deferred open error.
    let corrupt_jpg = dir.path().join("corrupt.jpg");
    let mut bad_jpeg = Vec::new();
    bad_jpeg.extend_from_slice(&[0xFF, 0xD8, 0xFF, 0xC0, 0x00, 0x0B, 0x08]);
    bad_jpeg.extend_from_slice(&16u16.to_be_bytes());
    bad_jpeg.extend_from_slice(&16u16.to_be_bytes());
    bad_jpeg.extend_from_slice(&[0x01, 0x01, 0x11, 0x00, 0xFF, 0xDA, 0x00, 0x02]);
    std::fs::write(&corrupt_jpg, &bad_jpeg).unwrap();

    let note = dir.path().join("save_fail.md");
    std::fs::write(&note, "original").unwrap();
    let mut save_editor = crate::Editor::new(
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

    // Replace the note path with a directory so overwriting with Ctrl-O fails.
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

    // Next step_editor frame must display the save failure instead of replacing
    // it with the deferred open error.
    let mut observed_status = String::new();
    let esc_queue = std::cell::RefCell::new(std::collections::VecDeque::from([Event::Key(
        KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
    )]));
    let _ = crate::step_editor(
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
        "deferred open error must not overwrite foreground save failure (got: {observed_status})"
    );
    // After the user presses Esc (clearing the save error), the deferred open
    // error is surfaced on the next update.
    save_editor.apply_pending_open_error();
    assert!(save_editor.status().contains("Cannot open image:"));

    // 2. Creating a previously missing image between drawing it and draining
    //    queued [Esc, MouseDown, MouseUp] must not expand the image before the
    //    queued click resolves.
    let fs_note = dir.path().join("fs_freeze.md");
    let fs_src = "![soon](soon.png)\nBelow\nMore";
    let below_offset = fs_src.find("Below").unwrap();
    let mut fs_tab = Tab::new(fs_note, Document::new(fs_src.into()));
    fs_tab.selection = Selection::at(fs_src.len());
    let mut fs_editor = crate::Editor::new(vec![fs_tab], true);

    let mut below_row = None;
    let init_ev = std::cell::RefCell::new(std::collections::VecDeque::from([Event::Key(
        KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
    )]));
    let _ = crate::step_editor(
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
        let _ = crate::step_editor(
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

    // Once input has drained, the next idle frame unfreezes and probes soon.png
    // so the newly created image expands above Below.
    let mut expanded_row = below_row;
    let _ = crate::step_editor(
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

    // 3. Moving Down off a revealed 6-line HTML image in a 4-row body viewport
    //    maps an interior anchor onto the collapsed image group rather than
    //    jumping past it so only the following line is visible.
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
    let mut html_editor = crate::Editor::new(vec![html_tab], true);
    html_editor.images = crate::images::ImageStore::synchronous();

    // Move Down through the 6 revealed source lines in a 4-row body viewport
    // (height 5 = 4 body rows + 1 status row) so `tab.top` advances onto an
    // interior line of the HTML image.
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

    // Moving Down onto "After" collapses the multiline image on the next frame;
    // the interior anchor must map onto the collapsed image group (offset 0)
    // instead of jumping past it to "After".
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

    // Measure resolved top row before and after ScrollDown to ensure scrolling
    // down never moves the viewport upward.
    let resolve_top = |ed: &mut crate::Editor| {
        let view = crate::layout::View {
            width: 80,
            height: 4,
            kitty: true,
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
    use crossterm::event::Event;
    use crossterm::event::KeyEvent;
    use crossterm::event::MouseButton;
    use crossterm::event::MouseEvent;
    use crossterm::event::MouseEventKind;

    let dir = tempfile::tempdir().unwrap();
    let now = Instant::now();

    // 1. Linking to another local image (`<a href="..."><img ...></a>`) routes
    //    through the image opener instead of `tabs::follow` (UTF-8 Markdown
    //    reader), while document links, anchors, and remote URLs keep normal
    //    link handling.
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
    // Use a corrupt JPEG as the linked local image so `request_open` validates
    // it asynchronously and fails cleanly without spawning an external viewer.
    let corrupt_jpg = dir.path().join("big.jpg");
    let mut bad_jpeg = Vec::new();
    bad_jpeg.extend_from_slice(&[0xFF, 0xD8, 0xFF, 0xC0, 0x00, 0x0B, 0x08]);
    bad_jpeg.extend_from_slice(&16u16.to_be_bytes());
    bad_jpeg.extend_from_slice(&16u16.to_be_bytes());
    bad_jpeg.extend_from_slice(&[0x01, 0x01, 0x11, 0x00, 0xFF, 0xDA, 0x00, 0x02]);
    std::fs::write(&corrupt_jpg, &bad_jpeg).unwrap();

    let link_note = dir.path().join("linked_img.md");
    let link_src = "See <a href=\"big.jpg\"><img src=\"thumb.png\"></a> end";
    let mut link_editor = crate::Editor::new(
        vec![Tab::new(link_note, Document::new(link_src.into()))],
        true,
    );
    link_editor.images = crate::images::ImageStore::synchronous();
    // Ctrl-click the rendered inline thumbnail after `See <a href="big.jpg">`.
    let thumb_col = "See <a href=\"big.jpg\">".len() as u16;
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
    //    MouseMoved) must preserve pending image retry deadlines so the event
    //    loop still wakes to retry transient errors.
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
        let mut retry_editor = crate::Editor::new(vec![retry_tab], true);
        let term_size = ratatui::layout::Size::new(80, 10);

        // Initial frame probes locked.png and schedules a retry deadline
        // (unless running as root where mode 000 is still readable).
        let first_ev = std::cell::RefCell::new(std::collections::VecDeque::from([Event::Key(
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
        )]));
        let _ = crate::step_editor(
            &mut retry_editor,
            term_size,
            |_ed, _page, _top, _w, _h, _bar| Ok(()),
            |_timeout| Ok(!first_ev.borrow().is_empty()),
            || Ok(first_ev.borrow_mut().pop_front().expect("esc")),
            || now,
        )
        .unwrap();
        if let Some(initial_deadline) = retry_editor.images.next_retry_at() {
            // Queue a MouseMoved (ignored) event followed by no other events:
            // `step_editor` freezes geometry on entry, discards MouseMoved, and
            // must preserve the retry deadline.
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
            let _ = crate::step_editor(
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
    let mut list_editor = crate::Editor::new(vec![list_tab], true);
    list_editor.images = crate::images::ImageStore::synchronous();

    // Render once so `stable_image_preview` is established for the list image.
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
        "4-space indented list item image must retain stable preview when closing ')' is deleted"
    );
    assert!(page.rows.iter().any(|r| matches!(
        r.block_image,
        Some(crate::layout::BlockImageRow::Slice { stale: true, .. })
    )));

    // 4. Collapsing a multiline inline image after moving Down from its last
    //    revealed source line maps an interior scroll anchor onto the collapsed
    //    inline image row instead of jumping past it to the following line.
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
    let mut inline_editor = crate::Editor::new(vec![inline_tab], true);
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

    // Viewport height 4 => 3 body rows + 1 status row. Move Down through the
    // 5 revealed source lines so `tab.top` moves onto an interior line.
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

    // Move Down onto "After" and trigger redraw so the multiline inline image
    // collapses.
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
        "collapsing a multiline inline image must keep its row visible instead of jumping to After"
    );
}

#[test]
fn editing_to_truncated_image_keeps_stable_preview_and_retry_wakes_during_pending_work() {
    use crossterm::event::Event;
    use crossterm::event::KeyEvent;

    let dir = tempfile::tempdir().unwrap();
    let now = Instant::now();

    // 1. Editing a working tall image path (`a.png`, 10-row preview) to point
    //    to a differently sized file with a valid header but invalid pixel data
    //    (`ab.png`, 1-row header) keeps `a.png`'s exact preview row count BOTH
    //    while `ab.png` is loading AND after `ab.png` fails to decode.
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
    let mut editor = crate::Editor::new(vec![tab], true);

    // Let `a.png` decode asynchronously and establish `stable_image_preview`.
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
    assert_eq!(stable_before.source_src, "a.png");
    assert!(stable_before.rows >= 5);

    // Insert 'b' so the path becomes `ab.png` (1-row valid header, truncated
    // pixels).
    editor.send(
        Event::Key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::NONE)),
        80,
        20,
        now,
    );
    assert_eq!(editor.tabs[0].document.source(), "![pic](ab.png)");

    // Build layout while `ab.png` is still Pending and verify the displayed
    // slice row count stays at `stable_before.rows` instead of shrinking to 1.
    let view = crate::layout::View {
        width: 80,
        height: 19,
        kitty: true,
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
                .map(|s| s.source_src.as_str()),
            Some("a.png"),
            "pending replacement must not overwrite the previous working stable preview"
        );
    }

    while editor.images.has_pending() {
        assert!(Instant::now() < deadline, "ab.png failure timed out");
        editor.poll_async_image_updates();
        std::thread::sleep(Duration::from_millis(5));
    }

    // After `ab.png` fails to decode, layout must still retain `a.png`'s exact
    // working preview row count instead of jumping or collapsing.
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
        "failed replacement decode after editing path must keep previous working preview row count"
    );
}

#[test]
fn html_indented_closing_anchor_and_cross_block_cdata_boundaries() {
    use crop::Rope;

    use crate::markdown::Preview;
    use crate::markdown::SyntaxCache;
    use crate::markdown::Target;
    use crate::markdown::parse;

    // 1. An indented `</a>` after a blank line inside an HTML block (emitted by
    //    pulldown-cmark as an indented code block) must close the open wrapping
    //    anchor so later images do not inherit `first.md`.
    for src in [
        "<div>\n    <a href='first.md'><img src='first.png'>\n\n    \
         </a>\n</div>\n\n![other](second.png)",
        "<div>\n    <a href='first.md'>\n    <img src='first.png'>\n\n    \
         </a>\n</div>\n\n![other](second.png)",
        "> <div>\n>     <a href='first.md'><img src='first.png'>\n>\n>     </a>\n> </div>\n>\n> \
         ![other](second.png)",
    ] {
        let idx = parse(src, &mut SyntaxCache::default());
        let md = idx.formats(src, 0..src.len(), usize::MAX, None);
        let srcs: Vec<&str> = md.images.iter().map(|i| i.src.as_str()).collect();
        assert_eq!(srcs, vec!["first.png", "second.png"], "src: {src:?}");
        assert_eq!(
            md.links.len(),
            1,
            "only first.png should be linked: {src:?}"
        );
        assert_eq!(md.links[0].range, md.images[0].range);
        assert_eq!(md.links[0].target, Target::Url("first.md".into()));
    }

    // Indented code blocks must NOT open new links or collect images, and a
    // commented-out `</a>` inside an indented block must NOT close an open
    // anchor early.
    let code_src = "    <a href='code.md'><img src='code.png'>\n\n![real](real.png)";
    let code_idx = parse(code_src, &mut SyntaxCache::default());
    let code_md = code_idx.formats(code_src, 0..code_src.len(), usize::MAX, None);
    assert_eq!(
        code_md
            .images
            .iter()
            .map(|i| i.src.as_str())
            .collect::<Vec<_>>(),
        vec!["real.png"]
    );
    assert!(code_md.links.is_empty());

    let commented_close =
        "<div>\n    <a href='still.md'>\n\n    <!-- </a> -->\n\n![kept](kept.png)\n</a>\n</div>";
    let commented_idx = parse(commented_close, &mut SyntaxCache::default());
    let commented_md =
        commented_idx.formats(commented_close, 0..commented_close.len(), usize::MAX, None);
    assert_eq!(commented_md.images.len(), 1);
    assert_eq!(commented_md.links.len(), 1);
    assert_eq!(commented_md.links[0].target, Target::Url("still.md".into()));

    // 2. Cross-block CDATA sections inside HTML blocks must suppress images
    //    across blank lines, re-enable images after `]]>`, ignore HTML entity
    //    escapes like `]]&gt;`, and mark `has_cross_block_html`.
    let cdata_src = "<svg>\n<![CDATA[\n\n<img \
                     src='hide.png'>\n\n]]&gt;\n\n![also_hidden](hide2.png)\n\n]]>\n</svg>\n\n!\
                     [other](second.png)";
    let cdata_idx = parse(cdata_src, &mut SyntaxCache::default());
    let cdata_md = cdata_idx.formats(cdata_src, 0..cdata_src.len(), usize::MAX, None);
    assert_eq!(
        cdata_md
            .images
            .iter()
            .map(|i| i.src.as_str())
            .collect::<Vec<_>>(),
        vec!["second.png"],
        "images inside a cross-block CDATA section must be ignored"
    );
    assert!(
        cdata_idx.has_cross_block_html,
        "cross-block CDATA must disable unsafe local incremental reparsing"
    );

    // Incremental `Preview::update` must decline local reparsing when
    // cross-block CDATA is present, and a full reparse after editing the
    // trailing paragraph keeps `hide.png` suppressed.
    let mut syntax = SyntaxCache::default();
    let mut preview = Preview::new(cdata_src, &mut syntax);
    let before = Rope::from(cdata_src);
    let edit_pos = cdata_src.find("second.png").unwrap();
    let mut after = before.clone();
    after.replace(edit_pos..edit_pos + "second.png".len(), "third.png");
    assert!(
        !preview.update(
            &before,
            &after,
            edit_pos..edit_pos + "second.png".len(),
            "third.png".len(),
        ),
        "cross-block CDATA must fall back to full reparse on edit"
    );
    let updated_src = after.to_string();
    let updated_idx = parse(&updated_src, &mut syntax);
    let updated_md = updated_idx.formats(&updated_src, 0..updated_src.len(), usize::MAX, None);
    assert_eq!(
        updated_md
            .images
            .iter()
            .map(|i| i.src.as_str())
            .collect::<Vec<_>>(),
        vec!["third.png"]
    );

    // 3. Closing HTML comment/CDATA/raw-text delimiters inside suppressed
    //    Markdown image or link destinations/titles must close the active
    //    suppression so following images still render, while entity-escaped
    //    `--&gt;` does not close early and new wrappers inside suppressed
    //    syntax are not opened.
    for src in [
        "<div>\n<!--\n\n![x](-->)\n\n![ok](ok.png)",
        "<div>\n<!--\n\n![x](x.png \"-->\")\n\n![ok](ok.png)",
        "<div>\n<!--\n\n![x](x.png \"-->\") ![ok](ok.png)",
        "<div>\n<!--\n\n[x](x.md \"-->\")\n\n![ok](ok.png)",
        "<svg>\n<![CDATA[\n\n![x](x.png \"]]>\")\n\n![ok](ok.png)",
        "<script>\n\n![x](x.png \"</script>\")\n\n![ok](ok.png)",
    ] {
        let idx = parse(src, &mut syntax);
        let md = idx.formats(src, 0..src.len(), usize::MAX, None);
        assert_eq!(
            md.images.iter().map(|i| i.src.as_str()).collect::<Vec<_>>(),
            vec!["ok.png"],
            "closing delimiter in suppressed element must re-enable ok.png: {src:?}"
        );
    }

    let escaped_title = "<div>\n<!--\n\n![x](x.png \"--&gt;\")\n\n![hidden](hidden.png)";
    let escaped_idx = parse(escaped_title, &mut syntax);
    let escaped_md = escaped_idx.formats(escaped_title, 0..escaped_title.len(), usize::MAX, None);
    assert!(
        escaped_md.images.is_empty(),
        "entity-escaped --&gt; in suppressed image title must not close HTML comment"
    );
}

#[test]
fn visible_replacement_slices_prioritize_without_caption_and_label_updates_break_highlight() {
    use crop::Rope;

    let dir = tempfile::tempdir().unwrap();

    // 1. Editing an image path in a short viewport where the retained preview
    //    slices are visible while the caption row is scrolled below the screen
    //    must still prioritize decoding the replacement ahead of offscreen
    //    thumbnails, without blanking the retained image slices prematurely.
    write_test_png(&dir.path().join("orig.png"), 80, 160, [20, 120, 220, 255]);
    write_test_png(&dir.path().join("repl.png"), 40, 40, [220, 80, 20, 255]);
    write_test_png(&dir.path().join("off0.png"), 20, 20, [10, 200, 10, 255]);
    write_test_png(&dir.path().join("off1.png"), 20, 20, [200, 200, 10, 255]);

    // Cache budget of 2 images: orig.png + repl.png can fit, but if the 2
    // offscreen thumbnails ahead of repl.png were admitted first, repl.png
    // would be deferred indefinitely.
    let mut store = crate::images::ImageStore::with_limits(2, 16 * 1024 * 1024);
    let mut cache = crate::markdown::SyntaxCache::default();
    let short_view = crate::layout::View {
        width: 60,
        height: 4,
        kitty: true,
    };

    // First decode orig.png so we have a working retained preview with 8 rows
    // (taller than the 4-row viewport, pushing the caption row offscreen).
    let orig_doc = "![t0](off0.png)\n\n![t1](off1.png)\n\n![edit](orig.png)\n";
    let edit_pos = orig_doc.find("![edit]").unwrap();
    let orig_preview = crate::markdown::Preview::new(orig_doc, &mut cache);
    let orig_rope = Rope::from(orig_doc);
    let orig_win = short_view.window(&orig_rope, &orig_preview, edit_pos);
    let orig_stable;
    let top_at_edit;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        assert!(Instant::now() < deadline, "orig.png decode timed out");
        let mut ctx = crate::layout::ImageContext {
            store: &mut store,
            base_dir: Some(dir.path()),
            cell: crate::images::CellSize::default(),
            revealed_inline: None,
            stable_preview: None,
            kitty_graphics: true,
        };
        let mut page = short_view.page_with_images(
            &orig_win,
            &orig_preview,
            Selection::at(edit_pos),
            crate::find::Highlights::default(),
            Some(&mut ctx),
        );
        let top = page.caret.0;
        page.prepare_visible_images(&mut store, top, short_view.height);
        if let Some(stable) = page
            .active_block_preview
            .filter(|s| s.image_id.is_some() && s.rows >= short_view.height)
        {
            orig_stable = stable;
            top_at_edit = top;
            break;
        }
        let _ = store.poll_finished();
        std::thread::sleep(Duration::from_millis(5));
    }

    // Now edit `orig.png` -> `repl.png` with cursor on the same line, keeping
    // the viewport at `top_at_edit` so the source line + top retained slices
    // are visible while the caption row is strictly offscreen below row 4.
    let repl_doc = "![t0](off0.png)\n\n![t1](off1.png)\n\n![edit](repl.png)\n";
    let repl_preview = crate::markdown::Preview::new(repl_doc, &mut cache);
    let repl_rope = Rope::from(repl_doc);
    let repl_win =
        short_view.window_with_stable(&repl_rope, &repl_preview, edit_pos, Some(&orig_stable));
    let mut ctx = crate::layout::ImageContext {
        store: &mut store,
        base_dir: Some(dir.path()),
        cell: crate::images::CellSize::default(),
        revealed_inline: None,
        stable_preview: Some(&orig_stable),
        kitty_graphics: true,
    };
    let mut repl_page = short_view.page_with_images(
        &repl_win,
        &repl_preview,
        Selection::at(edit_pos),
        crate::find::Highlights::default(),
        Some(&mut ctx),
    );
    let repl_top = repl_page.caret.0;
    assert_eq!(repl_top, top_at_edit);
    // Confirm the caption row is genuinely offscreen in this 4-row viewport.
    let visible_has_label = repl_page
        .visible(repl_top, short_view.height)
        .any(|(_, _, row)| {
            matches!(
                row.block_image,
                Some(crate::layout::BlockImageRow::Label { .. })
            )
        });
    assert!(
        !visible_has_label,
        "caption row must be offscreen for this regression test"
    );

    repl_page.prepare_visible_images(&mut store, repl_top, short_view.height);

    // The visible retained slices must still show orig.png's cached pixels
    // while repl.png is decoding.
    let retained_ids: Vec<Option<u32>> = repl_page
        .visible(repl_top, short_view.height)
        .filter_map(|(_, _, row)| match row.block_image {
            Some(crate::layout::BlockImageRow::Slice { image_id, .. }) => Some(image_id),
            _ => None,
        })
        .collect();
    assert!(!retained_ids.is_empty());
    assert!(
        retained_ids.iter().all(|id| *id == orig_stable.image_id),
        "retained replacement slices must keep orig.png pixels while repl.png loads"
    );

    // Despite the 2-image cache budget and 2 preceding offscreen thumbnails,
    // repl.png must be queued/loading instead of Deferred.
    let repl_label_kind = repl_page
        .rows
        .iter()
        .rev()
        .find_map(|row| match &row.block_image {
            Some(crate::layout::BlockImageRow::Label { kind, .. }) => Some(*kind),
            _ => None,
        })
        .expect("replacement label row");
    assert_eq!(
        repl_label_kind,
        crate::layout::ImageLabelKind::Loading,
        "visible retained replacement must be prioritized ahead of offscreen thumbnails"
    );

    // 2. When a deferred block image label widens during
    //    `prepare_visible_images` while its trailing newline is selected,
    //    `break_highlight` moves to the updated row width instead of staying
    //    covered at the old caption width.
    let mut sel_store = crate::images::ImageStore::with_limits(1, 16 * 1024 * 1024);
    let sel_view = crate::layout::View {
        width: 60,
        height: 20,
        kitty: true,
    };
    let b_only = "![b](off1.png)\n";
    let b_prev = crate::markdown::Preview::new(b_only, &mut cache);
    let b_rope = Rope::from(b_only);
    let b_win = sel_view.window(&b_rope, &b_prev, 0);
    {
        let mut ctx = crate::layout::ImageContext {
            store: &mut sel_store,
            base_dir: Some(dir.path()),
            cell: crate::images::CellSize::default(),
            revealed_inline: None,
            stable_preview: None,
            kitty_graphics: true,
        };
        let mut page = sel_view.page_with_images(
            &b_win,
            &b_prev,
            Selection::at(b_only.len()),
            crate::find::Highlights::default(),
            Some(&mut ctx),
        );
        page.prepare_visible_images(&mut sel_store, 0, sel_view.height);
    }
    while sel_store.has_pending() {
        let _ = sel_store.poll_finished();
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
    }

    let both_doc = "![a](off0.png)\n\n![b](off1.png)\n";
    let b_start = both_doc.find("![b]").unwrap();
    let both_prev = crate::markdown::Preview::new(both_doc, &mut cache);
    let both_rope = Rope::from(both_doc);
    let both_win = sel_view.window(&both_rope, &both_prev, 0);
    let mut ctx = crate::layout::ImageContext {
        store: &mut sel_store,
        base_dir: Some(dir.path()),
        cell: crate::images::CellSize::default(),
        revealed_inline: None,
        stable_preview: None,
        kitty_graphics: true,
    };
    let mut sel_page = sel_view.page_with_images(
        &both_win,
        &both_prev,
        Selection {
            anchor: b_start,
            ..Selection::at(both_doc.len())
        },
        crate::find::Highlights::default(),
        Some(&mut ctx),
    );
    sel_page.prepare_visible_images(&mut sel_store, 0, sel_view.height);

    let (label_row, label_text) = sel_page
        .rows
        .iter()
        .enumerate()
        .find_map(|(i, row)| match &row.block_image {
            Some(crate::layout::BlockImageRow::Label {
                text,
                kind: crate::layout::ImageLabelKind::Plain,
                ..
            }) => Some((i, text.as_str())),
            _ => None,
        })
        .expect("deferred plain label row for b");
    assert_eq!(label_text, "[Image: b]");
    assert_eq!(
        sel_page.rows[label_row].break_highlight.map(|(x, _)| x),
        Some(sel_page.rows[label_row].width),
        "selected newline highlight must track updated label width"
    );
    assert_eq!(sel_page.rows[label_row].width, 10);
}

#[test]
fn kitty_capability_probe_parsing_and_sizing_only_rendering() {
    use crossterm::event::Event;

    // Kitty graphics probe response parsing recognizes only a matching `i=31`
    // `OK` reply, and `vtparse::VTParser` + `CapabilityProbeActor` decodes
    // split APC + CPR replies independently.
    assert!(crate::is_kitty_graphics_probe_ok(b"Gi=31;OK"));
    assert!(crate::is_kitty_graphics_probe_ok(b"Gi=31,p=0;OK"));
    assert!(!crate::is_kitty_graphics_probe_ok(b"Gi=31;ENOTSUP"));
    assert!(!crate::is_kitty_graphics_probe_ok(b"Gi=99;OK"));
    assert!(!crate::is_kitty_graphics_probe_ok(b"not_kitty"));

    let mut vt = vtparse::VTParser::new();
    let mut actor = crate::CapabilityProbeActor::default();
    for chunk in [
        &b"ignored"[..],
        &b"\x1b"[..],
        &b"_Gi="[..],
        &b"31;OK\x1b"[..],
        &b"\\\x1b[1;3R"[..],
    ] {
        vt.parse(chunk, &mut actor);
    }
    assert!(actor.saw_cpr);
    assert!(actor.sizing);
    assert!(actor.graphics);
    assert!(vt.is_ground());

    let mut vt_plain = vtparse::VTParser::new();
    let mut actor_plain = crate::CapabilityProbeActor::default();
    vt_plain.parse(b"\x1b_Gi=31;ENOTSUP\x1b\\\x1b[1;2R", &mut actor_plain);
    assert!(actor_plain.saw_cpr);
    assert!(!actor_plain.sizing);
    assert!(!actor_plain.graphics);
    assert!(vt_plain.is_ground());

    let mut vt_gfx_only = vtparse::VTParser::new();
    let mut actor_gfx_only = crate::CapabilityProbeActor::default();
    vt_gfx_only.parse(b"\x1b_Gi=31;OK\x9c\x1b[1;2R", &mut actor_gfx_only);
    assert!(actor_gfx_only.saw_cpr);
    assert!(!actor_gfx_only.sizing);
    assert!(actor_gfx_only.graphics);
    assert!(vt_gfx_only.is_ground());

    // A terminal with text sizing only (no Kitty graphics) keeps scaled H1
    // headings while rendering images as placeholders with zero Kitty graphics
    // escapes.
    let dir = tempfile::tempdir().unwrap();
    write_test_png(&dir.path().join("demo.png"), 40, 40, [40, 120, 200, 255]);
    let note = dir.path().join("sizing_only.md");
    let src = "# Title\n\n![Demo](demo.png)\n";
    let mut ed = crate::Editor::with_capabilities(
        vec![Tab::new(note, Document::new(src.into()))],
        crate::TerminalCapabilities {
            sizing: true,
            graphics: false,
        },
    );
    ed.images = crate::images::ImageStore::synchronous();
    let mut rendered_out = Vec::new();
    let backend = ratatui::backend::CrosstermBackend::new(Vec::<u8>::new());
    let mut terminal = ratatui::Terminal::with_options(
        backend,
        ratatui::TerminalOptions {
            viewport: ratatui::Viewport::Fixed(ratatui::layout::Rect::new(0, 0, 60, 12)),
        },
    )
    .unwrap();
    let mut saw_placeholder = false;
    let mut saw_scaled_heading = false;
    let _ = crate::step_editor(
        &mut ed,
        ratatui::layout::Size::new(60, 12),
        |editor, page, top, _w, height, bar| {
            saw_scaled_heading = page.rows.iter().any(|r| r.scale > 1);
            saw_placeholder = page.rows.iter().any(|r| {
                matches!(
                    &r.block_image,
                    Some(crate::layout::BlockImageRow::Label {
                        text,
                        kind: crate::layout::ImageLabelKind::Plain,
                        ..
                    }) if text == "[Image: Demo]"
                )
            });
            let status = editor.status();
            let kitty_graphics = editor.kitty_graphics;
            let images = kitty_graphics.then_some(&mut editor.images);
            crate::render::draw_frame(
                &mut terminal,
                &mut rendered_out,
                page,
                top,
                height,
                crate::render::Footer::Status(&status),
                bar,
                kitty_graphics,
                images,
            )
        },
        |_timeout| Ok(true),
        || {
            Ok(Event::Key(crossterm::event::KeyEvent::new(
                KeyCode::Esc,
                KeyModifiers::NONE,
            )))
        },
        Instant::now,
    )
    .unwrap();
    assert!(
        saw_scaled_heading,
        "sizing-only terminal must keep scaled headings"
    );
    assert!(
        saw_placeholder,
        "sizing-only terminal must render image placeholders instead of blank Kitty boxes"
    );
    let out_str = String::from_utf8_lossy(&rendered_out);
    assert!(
        !out_str.contains("\x1b_G"),
        "sizing-only terminal must not emit Kitty graphics escape sequences"
    );
}

#[test]
fn html_closing_delimiters_in_reference_defs_inline_code_and_raw_text() {
    // HTML closing delimiters inside source ranges consumed by pulldown-cmark
    // without emitting events (such as link reference definitions
    // `[hidden]:\n-->`, `</textarea>`, or `</a>`) must still close active HTML
    // state.
    let mut syntax = crate::markdown::SyntaxCache::default();
    for doc in [
        "<div>\n<!--\n\n[hidden]:\n-->\n\n![ok](ok.png)",
        "<div>\n<textarea>\n\n[hidden]:\n</textarea>\n</div>\n\n![ok](ok.png)",
        "<svg>\n<![CDATA[\n\n[hidden]:\n]]>\n</svg>\n\n![ok](ok.png)",
    ] {
        let idx = crate::markdown::parse(doc, &mut syntax);
        let md = idx.formats(doc, 0..doc.len(), usize::MAX, None);
        assert_eq!(
            md.images.iter().map(|i| i.src.as_str()).collect::<Vec<_>>(),
            vec!["ok.png"],
            "closing delimiter in consumed reference definition must re-enable ok.png: {doc:?}"
        );
    }

    let ref_anchor = "<div>\n<a href='first.md'><img \
                      src='first.png'>\n\n[hidden]:\n</a>\n</div>\n\n![ok](ok.png)";
    let ref_idx = crate::markdown::parse(ref_anchor, &mut syntax);
    let ref_md = ref_idx.formats(ref_anchor, 0..ref_anchor.len(), usize::MAX, None);
    assert_eq!(ref_md.images.len(), 2);
    assert_eq!(ref_md.links.len(), 1);
    assert_eq!(ref_md.links[0].range, ref_md.images[0].range);

    // Raw-text closing tag inside an inline HTML comment event must end
    // raw-text suppression, process trailing HTML state, and propagate any
    // images discovered in the remainder with accurate source offsets.
    let inline_raw_close = "Use <textarea><!--</textarea> <!-- comment -->\n\n![pic](pic.png)";
    let irc_idx = crate::markdown::parse(inline_raw_close, &mut syntax);
    let irc_md = irc_idx.formats(
        inline_raw_close,
        0..inline_raw_close.len(),
        usize::MAX,
        None,
    );
    assert_eq!(
        irc_md
            .images
            .iter()
            .map(|i| i.src.as_str())
            .collect::<Vec<_>>(),
        vec!["pic.png"],
        "closing </textarea> inside inline HTML comment event must re-enable later images"
    );

    let inline_raw_then_close_anchor =
        "<a href='leak.md'><textarea><!--</textarea></a><!-- ok -->\n\n![pic](pic.png)";
    let irto_idx = crate::markdown::parse(inline_raw_then_close_anchor, &mut syntax);
    let irto_md = irto_idx.formats(
        inline_raw_then_close_anchor,
        0..inline_raw_then_close_anchor.len(),
        usize::MAX,
        None,
    );
    assert_eq!(
        irto_md
            .images
            .iter()
            .map(|i| i.src.as_str())
            .collect::<Vec<_>>(),
        vec!["pic.png"]
    );
    assert!(
        irto_md.links.is_empty(),
        "closing </a> after </textarea> in the same inline HTML event must close the open anchor"
    );

    let inline_raw_with_img = "text <textarea><!--</textarea> <img src=\"b.png\"> -->";
    let irwi_idx = crate::markdown::parse(inline_raw_with_img, &mut syntax);
    let irwi_md = irwi_idx.formats(
        inline_raw_with_img,
        0..inline_raw_with_img.len(),
        usize::MAX,
        None,
    );
    assert_eq!(irwi_md.images.len(), 1);
    assert_eq!(irwi_md.images[0].src, "b.png");
    assert_eq!(
        &inline_raw_with_img[irwi_md.images[0].range.clone()],
        "<img src=\"b.png\">"
    );

    let quoted_raw_with_img = "> text <textarea><!--</textarea>\n> <img src=\"b.png\"> -->";
    let qrwi_idx = crate::markdown::parse(quoted_raw_with_img, &mut syntax);
    let qrwi_md = qrwi_idx.formats(
        quoted_raw_with_img,
        0..quoted_raw_with_img.len(),
        usize::MAX,
        None,
    );
    assert_eq!(qrwi_md.images.len(), 1);
    assert_eq!(qrwi_md.images[0].src, "b.png");
    assert_eq!(
        &quoted_raw_with_img[qrwi_md.images[0].range.clone()],
        "<img src=\"b.png\">"
    );

    // Raw-text closing tag inside a Markdown inline code event closes the
    // active raw-text wrapper so subsequent images render normally, while
    // inline code `</a>` without active suppression does not close `<a>`.
    let code_closes_raw = "Example <textarea>`syntax</textarea> and `other`\n\n![ok](ok.png)";
    let ccr_idx = crate::markdown::parse(code_closes_raw, &mut syntax);
    let ccr_md = ccr_idx.formats(code_closes_raw, 0..code_closes_raw.len(), usize::MAX, None);
    assert_eq!(
        ccr_md
            .images
            .iter()
            .map(|i| i.src.as_str())
            .collect::<Vec<_>>(),
        vec!["ok.png"],
        "closing </textarea> inside a Markdown code event must re-enable later images"
    );

    let code_anchor_stays = "<a href='keep.md'>`</a>` <img src='pic.png'></a>";
    let cas_idx = crate::markdown::parse(code_anchor_stays, &mut syntax);
    let cas_md = cas_idx.formats(
        code_anchor_stays,
        0..code_anchor_stays.len(),
        usize::MAX,
        None,
    );
    assert_eq!(cas_md.images.len(), 1);
    assert_eq!(cas_md.links.len(), 1);

    // Unmatched `<!--` and `<![CDATA[` inside an indented code block under an
    // open anchor scan in linear time and still close the anchor on `</a>`.
    let many_comments = format!(
        "<a href='a.md'>\n\n    {}\n    </a>\n\n![ok](ok.png)",
        "<!-- ".repeat(4000)
    );
    let mc_idx = crate::markdown::parse(&many_comments, &mut syntax);
    let mc_md = mc_idx.formats(&many_comments, 0..many_comments.len(), usize::MAX, None);
    assert_eq!(mc_md.images.len(), 1);
    assert!(mc_md.links.is_empty());

    let many_cdata = format!(
        "<a href='a.md'>\n\n    {}\n    </a>\n\n![ok](ok.png)",
        "<![CDATA[ ".repeat(4000)
    );
    let mcd_idx = crate::markdown::parse(&many_cdata, &mut syntax);
    let mcd_md = mcd_idx.formats(&many_cdata, 0..many_cdata.len(), usize::MAX, None);
    assert_eq!(mcd_md.images.len(), 1);
    assert!(mcd_md.links.is_empty());
}

#[test]
fn double_clicking_image_preserves_selection_across_reveal_reflow() {
    use crossterm::event::Event;
    use crossterm::event::MouseButton;
    use crossterm::event::MouseEvent;
    use crossterm::event::MouseEventKind;

    // Double-clicking an image preserves its selection even when revealing the
    // image on the first click reflows the page so the original cell no longer
    // has a fresh row hit on the second click (e.g., two consecutive images
    // followed by a scaled H1 in a 32x9 terminal where the revealed source
    // wraps onto 3 rows).
    let dir = tempfile::tempdir().unwrap();
    write_test_png(&dir.path().join("demo.png"), 40, 40, [40, 120, 200, 255]);
    let reflow_note = dir.path().join("reflow_dbl.md");
    let first_img = "![first image with long wrapped description](demo.png)";
    let reflow_src = format!("{first_img}\n![second](demo.png)\n# Heading\n");
    let mut reflow_tab = Tab::new(reflow_note, Document::new(reflow_src.clone()));
    reflow_tab.selection = Selection::at(reflow_src.len());
    let mut reflow_ed = crate::Editor::new(vec![reflow_tab], true);
    reflow_ed.images = crate::images::ImageStore::synchronous();
    reflow_ed.follow = false;

    let now = Instant::now();
    // Click on the first image's rendered slice at (0, 1) twice within 400 ms.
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
        "double-clicking an image must select its full source range even if reveal reflow leaves \
         the cell without a hit"
    );

    // Also directly verify Selection::mouse_with_image when hit == None on the
    // second click at the same cell.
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
        sel.mouse_with_image(down, Some((0, 0)), Some(0..16), sample, &mut clicks, now),
        Some(0)
    );
    assert_eq!(
        sel.mouse_with_image(up, Some((0, 0)), Some(0..16), sample, &mut clicks, now),
        Some(0)
    );
    // Second click at the exact same cell, now with hit == None after reflow.
    let _ = sel.mouse_with_image(
        down,
        None,
        None,
        sample,
        &mut clicks,
        now + Duration::from_millis(100),
    );
    assert_eq!(sel.range(), 0..16);
}

#[test]
fn late_probe_filter_consumes_partial_and_delayed_replies() {
    use crossterm::event::Event;

    // LateProbeFilter discards a late `Gi=31;OK` reply after probe timeout
    // while preserving user typing that follows it.
    let late = crate::LateProbeFilter::new();
    let late_raw = std::cell::RefCell::new(std::collections::VecDeque::from([
        Event::Key(crossterm::event::KeyEvent::new(
            KeyCode::Char('_'),
            KeyModifiers::ALT,
        )),
        Event::Key(crossterm::event::KeyEvent::new(
            KeyCode::Char('G'),
            KeyModifiers::SHIFT,
        )),
        Event::Key(crossterm::event::KeyEvent::new(
            KeyCode::Char('i'),
            KeyModifiers::NONE,
        )),
        Event::Key(crossterm::event::KeyEvent::new(
            KeyCode::Char('='),
            KeyModifiers::NONE,
        )),
        Event::Key(crossterm::event::KeyEvent::new(
            KeyCode::Char('3'),
            KeyModifiers::NONE,
        )),
        Event::Key(crossterm::event::KeyEvent::new(
            KeyCode::Char('1'),
            KeyModifiers::NONE,
        )),
        Event::Key(crossterm::event::KeyEvent::new(
            KeyCode::Char(';'),
            KeyModifiers::NONE,
        )),
        Event::Key(crossterm::event::KeyEvent::new(
            KeyCode::Char('O'),
            KeyModifiers::SHIFT,
        )),
        Event::Key(crossterm::event::KeyEvent::new(
            KeyCode::Char('K'),
            KeyModifiers::SHIFT,
        )),
        Event::Key(crossterm::event::KeyEvent::new(
            KeyCode::Char('\\'),
            KeyModifiers::ALT,
        )),
        Event::Key(crossterm::event::KeyEvent::new(
            KeyCode::Char('x'),
            KeyModifiers::NONE,
        )),
    ]));
    let mut late_store = crate::images::ImageStore::default();
    let late_cell = std::cell::RefCell::new(late);
    let ev = crate::poll_next_input_or_image(
        &mut late_store,
        false,
        |timeout| {
            late_cell
                .borrow()
                .poll(timeout, |_| Ok(!late_raw.borrow().is_empty()))
        },
        || {
            late_cell.borrow_mut().read(
                |_| Ok(!late_raw.borrow().is_empty()),
                || Ok(late_raw.borrow_mut().pop_front().expect("late")),
            )
        },
    )
    .unwrap();
    assert_eq!(
        ev,
        Some(Event::Key(crossterm::event::KeyEvent::new(
            KeyCode::Char('x'),
            KeyModifiers::NONE,
        )))
    );
    assert!(!late_cell.borrow().active);

    // A reply split across the probe timeout (`\x1b_Gi=31;` parsed by vtparse,
    // `OK\x1b\\` arriving later via Crossterm) discards the trailing payload,
    // and split ST (`\x1b` before `\`) or split CSI (`\x1b[1;3` before `R`)
    // also discards only its trailing byte.
    let partial = std::cell::RefCell::new(crate::LateProbeFilter::from_partial_probe(
        b"\x1b_Gi=31;",
        true,
    ));
    let partial_raw = std::cell::RefCell::new(std::collections::VecDeque::from([
        Event::Key(crossterm::event::KeyEvent::new(
            KeyCode::Char('O'),
            KeyModifiers::SHIFT,
        )),
        Event::Key(crossterm::event::KeyEvent::new(
            KeyCode::Char('K'),
            KeyModifiers::SHIFT,
        )),
        Event::Key(crossterm::event::KeyEvent::new(
            KeyCode::Char('\\'),
            KeyModifiers::ALT,
        )),
        Event::Key(crossterm::event::KeyEvent::new(
            KeyCode::Char('y'),
            KeyModifiers::NONE,
        )),
    ]));
    let ev_partial = crate::poll_next_input_or_image(
        &mut late_store,
        false,
        |timeout| {
            partial
                .borrow()
                .poll(timeout, |_| Ok(!partial_raw.borrow().is_empty()))
        },
        || {
            partial.borrow_mut().read(
                |_| Ok(!partial_raw.borrow().is_empty()),
                || Ok(partial_raw.borrow_mut().pop_front().expect("partial")),
            )
        },
    )
    .unwrap();
    assert_eq!(
        ev_partial,
        Some(Event::Key(crossterm::event::KeyEvent::new(
            KeyCode::Char('y'),
            KeyModifiers::NONE,
        )))
    );
    assert!(!partial.borrow().active);

    // Split ST backslash after completed APC (`awaiting_apc = false`) and
    // split CSI final byte (`R`) are swallowed without leaking into the doc.
    for (tail, awaiting, leaked_byte) in [
        (&b"\x1b_Gi=31;OK\x1b"[..], false, '\\'),
        (&b"\x1b[1;3"[..], false, 'R'),
    ] {
        let f = std::cell::RefCell::new(crate::LateProbeFilter::from_partial_probe(tail, awaiting));
        let q = std::cell::RefCell::new(std::collections::VecDeque::from([
            Event::Key(crossterm::event::KeyEvent::new(
                KeyCode::Char(leaked_byte),
                KeyModifiers::NONE,
            )),
            Event::Key(crossterm::event::KeyEvent::new(
                KeyCode::Char('k'),
                KeyModifiers::NONE,
            )),
        ]));
        let got = crate::poll_next_input_or_image(
            &mut late_store,
            false,
            |t| f.borrow().poll(t, |_| Ok(!q.borrow().is_empty())),
            || {
                f.borrow_mut().read(
                    |_| Ok(!q.borrow().is_empty()),
                    || Ok(q.borrow_mut().pop_front().expect("tail")),
                )
            },
        )
        .unwrap();
        assert_eq!(
            got,
            Some(Event::Key(crossterm::event::KeyEvent::new(
                KeyCode::Char('k'),
                KeyModifiers::NONE,
            )))
        );
    }

    // `InConfirmedBody` exits after `OK` when a raw 0x9c C1 ST was dropped by
    // Crossterm.
    let c1_filter = std::cell::RefCell::new(crate::LateProbeFilter::from_partial_probe(
        b"\x1b_Gi=31;",
        true,
    ));
    let c1_raw = std::cell::RefCell::new(std::collections::VecDeque::from([
        Event::Key(crossterm::event::KeyEvent::new(
            KeyCode::Char('O'),
            KeyModifiers::SHIFT,
        )),
        Event::Key(crossterm::event::KeyEvent::new(
            KeyCode::Char('K'),
            KeyModifiers::SHIFT,
        )),
        Event::Key(crossterm::event::KeyEvent::new(
            KeyCode::Char('h'),
            KeyModifiers::NONE,
        )),
    ]));
    let ev_c1 = crate::poll_next_input_or_image(
        &mut late_store,
        false,
        |t| {
            c1_filter
                .borrow()
                .poll(t, |_| Ok(!c1_raw.borrow().is_empty()))
        },
        || {
            c1_filter.borrow_mut().read(
                |_| Ok(!c1_raw.borrow().is_empty()),
                || Ok(c1_raw.borrow_mut().pop_front().expect("c1")),
            )
        },
    )
    .unwrap();
    assert_eq!(
        ev_c1,
        Some(Event::Key(crossterm::event::KeyEvent::new(
            KeyCode::Char('h'),
            KeyModifiers::NONE,
        )))
    );

    // Partial ESC at probe timeout followed by `[1;3R` is swallowed even when
    // `awaiting_apc` is false (graphics reply already received).
    let partial_esc = std::cell::RefCell::new(crate::LateProbeFilter::from_partial_probe(
        b"\x1b_Gi=31;OK\x1b\\\x1b",
        false,
    ));
    let partial_csi_q = std::cell::RefCell::new(std::collections::VecDeque::from(
        "[1;3RQ"
            .chars()
            .map(|c| {
                Event::Key(crossterm::event::KeyEvent::new(
                    KeyCode::Char(c),
                    KeyModifiers::NONE,
                ))
            })
            .collect::<Vec<_>>(),
    ));
    let got_after_csi = crate::poll_next_input_or_image(
        &mut late_store,
        false,
        |t| {
            partial_esc
                .borrow()
                .poll(t, |_| Ok(!partial_csi_q.borrow().is_empty()))
        },
        || {
            partial_esc.borrow_mut().read(
                |_| Ok(!partial_csi_q.borrow().is_empty()),
                || Ok(partial_csi_q.borrow_mut().pop_front().expect("csi")),
            )
        },
    )
    .unwrap();
    assert_eq!(
        got_after_csi,
        Some(Event::Key(crossterm::event::KeyEvent::new(
            KeyCode::Char('Q'),
            KeyModifiers::NONE,
        )))
    );
}

#[test]
fn eof_scroll_clamp_prevents_upward_scroll_and_keeps_resize_clicks_fixed() {
    use crossterm::event::Event;
    use crossterm::event::MouseButton;
    use crossterm::event::MouseEvent;
    use crossterm::event::MouseEventKind;

    let dir = tempfile::tempdir().unwrap();

    // When `editor.follow` is false and an image near EOF collapses after a
    // failed decode, the resolved scroll position must clamp to the new
    // viewport bottom so a subsequent ScrollDown never moves upward.
    let trunc_path = dir.path().join("eof_trunc.png");
    write_test_png(&trunc_path, 200, 200, [10, 20, 30, 255]);
    let full = std::fs::read(&trunc_path).unwrap();
    std::fs::write(&trunc_path, &full[..full.len() / 2]).unwrap();
    let eof_note = dir.path().join("eof_scroll.md");
    let mut eof_src = String::new();
    for i in 1..=10 {
        eof_src.push_str(&format!("Line {i}\n"));
    }
    eof_src.push_str("![bad](eof_trunc.png)\n");
    let mut eof_ed = crate::Editor::new(vec![Tab::new(eof_note, Document::new(eof_src))], true);
    let term_size = ratatui::layout::Size::new(60, 7); // 6 body rows + 1 status bar
    // Frame 0 queues async decode (10 text lines + 4 loading rows = 14 rows).
    let scroll_events = std::cell::RefCell::new(std::collections::VecDeque::from([
        Event::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        }),
        Event::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        }),
        Event::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        }),
        Event::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        }),
    ]));
    for _ in 0..4 {
        let _ = crate::step_editor(
            &mut eof_ed,
            term_size,
            |_ed, _page, _top, _w, _h, _bar| Ok(()),
            |_| Ok(!scroll_events.borrow().is_empty()),
            || Ok(scroll_events.borrow_mut().pop_front().expect("scroll")),
            Instant::now,
        )
        .unwrap();
    }
    assert!(!eof_ed.follow);
    // Let the truncated PNG fail decode on the worker thread, then apply it.
    let deadline = Instant::now() + Duration::from_secs(5);
    while eof_ed.images.has_pending() {
        assert!(Instant::now() < deadline);
        eof_ed.images.poll_finished();
        std::thread::sleep(Duration::from_millis(5));
    }
    let mut top_after_collapse = 0usize;
    let mut top_after_scroll = 0usize;
    let one_scroll = std::cell::RefCell::new(std::collections::VecDeque::from([
        Event::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        }),
        Event::Key(crossterm::event::KeyEvent::new(
            KeyCode::Esc,
            KeyModifiers::NONE,
        )),
    ]));
    let _ = crate::step_editor(
        &mut eof_ed,
        term_size,
        |_ed, _page, top, _w, _h, _bar| {
            top_after_collapse = top;
            Ok(())
        },
        |_| Ok(!one_scroll.borrow().is_empty()),
        || Ok(one_scroll.borrow_mut().pop_front().expect("scroll")),
        Instant::now,
    )
    .unwrap();
    let _ = crate::step_editor(
        &mut eof_ed,
        term_size,
        |_ed, _page, top, _w, _h, _bar| {
            top_after_scroll = top;
            Ok(())
        },
        |_| Ok(!one_scroll.borrow().is_empty()),
        || Ok(one_scroll.borrow_mut().pop_front().expect("esc")),
        Instant::now,
    )
    .unwrap();
    assert!(
        top_after_scroll >= top_after_collapse,
        "ScrollDown after image collapse must not move viewport upward ({top_after_collapse} -> \
         {top_after_scroll})"
    );

    // Clicking after resizing a scrolled-to-EOF viewport must keep the viewport
    // fixed between MouseDown and MouseUp so the click lands on a single line
    // instead of selecting across rows.
    let click_note = dir.path().join("resize_click.md");
    let click_src = (0..10)
        .map(|i| format!("line{i}"))
        .collect::<Vec<_>>()
        .join("\n");
    let mut click_ed =
        crate::Editor::new(vec![Tab::new(click_note, Document::new(click_src))], false);
    // Start at Ctrl-End in a 5-row terminal (4 body rows), render so top
    // scrolls to line6, then resize to 12 rows.
    click_ed.send(
        Event::Key(crossterm::event::KeyEvent::new(
            KeyCode::End,
            KeyModifiers::CONTROL,
        )),
        60,
        5,
        Instant::now(),
    );
    click_ed.send(
        Event::Key(crossterm::event::KeyEvent::new(
            KeyCode::Esc,
            KeyModifiers::NONE,
        )),
        60,
        5,
        Instant::now(),
    );
    let click_seq = std::cell::RefCell::new(std::collections::VecDeque::from([
        Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 2,
            row: 0,
            modifiers: KeyModifiers::NONE,
        }),
        Event::Mouse(MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: 2,
            row: 0,
            modifiers: KeyModifiers::NONE,
        }),
        Event::Key(crossterm::event::KeyEvent::new(
            KeyCode::Char('X'),
            KeyModifiers::NONE,
        )),
    ]));
    let big_size = ratatui::layout::Size::new(60, 12);
    for _ in 0..3 {
        let _ = crate::step_editor(
            &mut click_ed,
            big_size,
            |_ed, _page, _top, _w, _h, _bar| Ok(()),
            |_| Ok(!click_seq.borrow().is_empty()),
            || Ok(click_seq.borrow_mut().pop_front().expect("click")),
            Instant::now,
        )
        .unwrap();
    }
    let after_click = click_ed.tabs[0].document.text.to_string();
    assert!(
        after_click.starts_with("line0\nline1\nline2\nline3\nline4\nline5\n"),
        "click after resize must not select and replace lines 0..6: {after_click:?}"
    );
    assert!(
        after_click.contains("liXne6"),
        "click at column 2 on displayed line6 must insert X into line6: {after_click:?}"
    );
}

#[test]
fn visible_image_slices_take_priority_over_caption_only_rows() {
    let dir = tempfile::tempdir().unwrap();
    let mut syntax = crate::markdown::SyntaxCache::default();

    // Visible image slices take priority over an offscreen image whose caption
    // happens to be at the top of the viewport.
    let img_a = dir.path().join("cap_first.png");
    let img_b = dir.path().join("vis_second.png");
    write_test_png(&img_a, 40, 40, [200, 30, 30, 255]);
    write_test_png(&img_b, 40, 40, [30, 200, 30, 255]);
    let cap_doc = "![First](cap_first.png)\n\n![Second](vis_second.png)\n";
    let mut cap_store = crate::images::ImageStore::with_limits(1, 32 * 1024 * 1024);
    let cap_preview = crate::markdown::Preview::new(cap_doc, &mut syntax);
    let cap_rope = crop::Rope::from(cap_doc);
    let cap_view = crate::layout::View {
        width: 60,
        height: 10,
        kitty: true,
    };
    let cap_win = cap_view.window(&cap_rope, &cap_preview, 0);
    // Frame 0 at top=0 decodes First so First has a Ready Caption row while
    // Second starts deferred under the 1-image cache budget.
    {
        let mut init_ctx = crate::layout::ImageContext {
            store: &mut cap_store,
            base_dir: Some(dir.path()),
            cell: crate::images::CellSize::default(),
            revealed_inline: None,
            stable_preview: None,
            kitty_graphics: true,
        };
        let mut init_page = cap_view.page_with_images(
            &cap_win,
            &cap_preview,
            Selection::at(cap_doc.len()),
            Default::default(),
            Some(&mut init_ctx),
        );
        init_page.prepare_visible_images(&mut cap_store, 0, 10);
    }
    let init_deadline = Instant::now() + Duration::from_secs(5);
    while cap_store.has_pending() {
        assert!(Instant::now() < init_deadline);
        cap_store.poll_finished();
        std::thread::sleep(Duration::from_millis(5));
    }
    let mut cap_ctx = crate::layout::ImageContext {
        store: &mut cap_store,
        base_dir: Some(dir.path()),
        cell: crate::images::CellSize::default(),
        revealed_inline: None,
        stable_preview: None,
        kitty_graphics: true,
    };
    let mut cap_page = cap_view.page_with_images(
        &cap_win,
        &cap_preview,
        Selection::at(cap_doc.len()),
        Default::default(),
        Some(&mut cap_ctx),
    );
    let first_caption_row = cap_page
        .rows
        .iter()
        .position(|r| {
            matches!(
                &r.block_image,
                Some(crate::layout::BlockImageRow::Label {
                    text,
                    kind: crate::layout::ImageLabelKind::Caption,
                    ..
                }) if text == "First"
            )
        })
        .expect("First caption row must exist");
    // Viewport starts right on First's caption row while Second's slices are
    // visible below it; with a 1-image cache budget, Second must win admission.
    cap_page.prepare_visible_images(&mut cap_store, first_caption_row, 10);
    let cap_deadline = Instant::now() + Duration::from_secs(5);
    while cap_store.has_pending() {
        assert!(Instant::now() < cap_deadline);
        cap_store.poll_finished();
        std::thread::sleep(Duration::from_millis(5));
    }
    let mut cap_ctx2 = crate::layout::ImageContext {
        store: &mut cap_store,
        base_dir: Some(dir.path()),
        cell: crate::images::CellSize::default(),
        revealed_inline: None,
        stable_preview: None,
        kitty_graphics: true,
    };
    let mut cap_page2 = cap_view.page_with_images(
        &cap_win,
        &cap_preview,
        Selection::at(cap_doc.len()),
        Default::default(),
        Some(&mut cap_ctx2),
    );
    cap_page2.prepare_visible_images(&mut cap_store, first_caption_row, 10);
    let second_is_ready = cap_page2.rows.iter().skip(first_caption_row).any(|r| {
        matches!(
            &r.block_image,
            Some(crate::layout::BlockImageRow::Slice {
                image_id: Some(_),
                ..
            })
        )
    });
    assert!(
        second_is_ready,
        "visible image slices must take decode priority over a caption-only row"
    );
}
