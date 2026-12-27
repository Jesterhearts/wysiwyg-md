use std::io;
use std::io::Write;

use crossterm::cursor::MoveTo;
use crossterm::queue;
use crossterm::style::Attribute;
use crossterm::style::SetAttribute;
use crossterm::terminal::Clear;
use crossterm::terminal::ClearType;
use ratatui::Frame;
use ratatui::style::Color;
use ratatui::style::Modifier;
use ratatui::style::Style;
use unicode_width::UnicodeWidthStr;

use super::spell::CURLY_RED_UNDERLINE;
use super::spell::RESET_UNDERLINE_COLOR;
use crate::images::ImageStore;
use crate::images::KittyPlacement;
use crate::images::write_place_image;
use crate::images::write_transmit_rgba;
use crate::layout::BlockImageRow;
use crate::layout::ImageLabelKind;
use crate::layout::Page;
use crate::layout::Row;
use crate::spell::MenuRect;

pub(super) fn clear_screen_preserving_images(
    out: &mut impl Write,
    rows: u16,
) -> io::Result<()> {
    queue!(out, SetAttribute(Attribute::Reset))?;
    for y in 0..rows {
        queue!(out, MoveTo(0, y), Clear(ClearType::CurrentLine))?;
    }
    Ok(())
}

#[cfg(test)]
pub(crate) fn collect_kitty_placements(
    page: &Page,
    top: usize,
    height: u16,
    y_offset: u16,
) -> Vec<KittyPlacement> {
    collect_kitty_placements_excluding(page, top, height, y_offset, None)
}

pub(crate) fn collect_kitty_placements_excluding(
    page: &Page,
    top: usize,
    height: u16,
    y_offset: u16,
    excluded: Option<MenuRect>,
) -> Vec<KittyPlacement> {
    struct ActiveRun {
        instance: usize,
        image_id: u32,
        first_slice: u16,
        last_slice: u16,
        total_rows: u16,
        cols: u16,
        px_w: u32,
        px_h: u32,
        first_screen_y: u16,
        last_screen_y: u16,
    }

    let mut placements = Vec::new();
    let mut next_pid = 1u32;
    let mut active: Option<ActiveRun> = None;

    let flush = |active: &mut Option<ActiveRun>,
                 placements: &mut Vec<KittyPlacement>,
                 next_pid: &mut u32| {
        let Some(run) = active.take() else {
            return;
        };
        let total = u32::from(run.total_rows.max(1));
        let src_y = (run.px_h * u32::from(run.first_slice)) / total;
        let src_end = (run.px_h * u32::from(run.last_slice + 1)) / total;
        let src_h = src_end.saturating_sub(src_y).max(1);
        let rows = run.last_slice - run.first_slice + 1;
        placements.push(KittyPlacement {
            image_id: run.image_id,
            placement_id: *next_pid,
            screen_x: 0,
            screen_y: run.first_screen_y,
            src_y,
            src_w: run.px_w.max(1),
            src_h,
            cols: run.cols,
            rows,
            z: 0,
        });
        *next_pid = next_pid.saturating_add(1);
    };

    for (_, y, row) in page.visible(top, height) {
        let screen_y = y + y_offset;
        if let Some(BlockImageRow::Slice {
            image_id: Some(image_id),
            instance,
            slice_row,
            total_rows,
            cols,
            px_w,
            px_h,
            ..
        }) = &row.block_image
        {
            let extends = active.as_ref().is_some_and(|run| {
                run.instance == *instance
                    && run.image_id == *image_id
                    && *slice_row == run.last_slice + 1
                    && screen_y == run.last_screen_y + 1
            });
            if extends {
                let run = active.as_mut().expect("active run");
                run.last_slice = *slice_row;
                run.last_screen_y = screen_y;
            } else {
                flush(&mut active, &mut placements, &mut next_pid);
                active = Some(ActiveRun {
                    instance: *instance,
                    image_id: *image_id,
                    first_slice: *slice_row,
                    last_slice: *slice_row,
                    total_rows: *total_rows,
                    cols: *cols,
                    px_w: *px_w,
                    px_h: *px_h,
                    first_screen_y: screen_y,
                    last_screen_y: screen_y,
                });
            }
            continue;
        }
        flush(&mut active, &mut placements, &mut next_pid);
        for inline in &row.inline_images {
            if let Some((image_id, px_w, px_h)) = inline.ready {
                placements.push(KittyPlacement {
                    image_id,
                    placement_id: next_pid,
                    screen_x: inline.x,
                    screen_y,
                    src_y: 0,
                    src_w: px_w.max(1),
                    src_h: px_h.max(1),
                    cols: inline.cols,
                    rows: 1,
                    // Render behind text glyphs when highlighted so selection
                    // and match markers remain visible over opaque images.
                    z: if inline.selected || inline.matched {
                        -1
                    } else {
                        0
                    },
                });
                next_pid = next_pid.saturating_add(1);
            }
        }
    }
    flush(&mut active, &mut placements, &mut next_pid);
    if let Some(rect) = excluded {
        placements.retain(|p| !rect.intersects(p.screen_x, p.screen_y, p.cols, p.rows));
    }
    placements
}

pub(crate) fn emit_kitty_placements(
    out: &mut impl Write,
    placements: &[KittyPlacement],
    store: &mut ImageStore,
) -> io::Result<()> {
    for &placement in placements {
        let needs_transmit = match store.image_data(placement.image_id) {
            Some((w, h, rgba, transmitted)) => {
                if !transmitted {
                    write_transmit_rgba(out, placement.image_id, w, h, rgba)?;
                    true
                } else {
                    false
                }
            }
            None => continue,
        };
        if needs_transmit {
            store.mark_transmitted(placement.image_id);
        }
        write_place_image(out, placement)?;
    }
    Ok(())
}

pub(super) fn image_label_style(
    kind: ImageLabelKind,
    selected: bool,
    matched: bool,
) -> Style {
    if selected {
        return Style::new().white().on_blue();
    }
    if matched {
        return Style::new().black().on_yellow();
    }
    match kind {
        ImageLabelKind::Caption => Style::new().add_modifier(Modifier::DIM | Modifier::ITALIC),
        ImageLabelKind::Loading => Style::new().add_modifier(Modifier::DIM),
        ImageLabelKind::Plain => Style::new().fg(Color::Cyan),
        ImageLabelKind::Remote => Style::new()
            .fg(Color::Cyan)
            .add_modifier(Modifier::UNDERLINED),
        ImageLabelKind::Missing | ImageLabelKind::Error => Style::new().fg(Color::Red),
    }
}

pub(super) fn draw_block_image_row(
    frame: &mut Frame,
    width: u16,
    y: u16,
    block: &BlockImageRow,
) {
    match block {
        BlockImageRow::Slice {
            image_id,
            slice_row,
            total_rows,
            cols,
            selected,
            ..
        } => {
            let visible_cols = (*cols).min(width);
            if image_id.is_none() {
                let style = if *selected {
                    Style::new().white().on_blue()
                } else {
                    Style::new().add_modifier(Modifier::DIM)
                };
                let line = placeholder_box_row(*slice_row, *total_rows, visible_cols);
                frame.buffer_mut().set_string(0, y, line, style);
            } else if *selected {
                // Highlight the cell right past the image edge so selection is
                // clearly visible even for opaque images.
                let marker_x = visible_cols.min(width.saturating_sub(1));
                frame
                    .buffer_mut()
                    .set_string(marker_x, y, " ", Style::new().bg(Color::Blue));
            }
        }
        BlockImageRow::Label {
            text,
            kind,
            selected,
            matched,
            ..
        } => {
            let style = image_label_style(*kind, *selected, *matched);
            frame
                .buffer_mut()
                .set_stringn(0, y, text, usize::from(width), style);
        }
        BlockImageRow::Blank => {}
    }
}

fn placeholder_box_row(
    slice_row: u16,
    total_rows: u16,
    cols: u16,
) -> String {
    let cols = usize::from(cols);
    if cols == 0 {
        return String::new();
    }
    if cols == 1 {
        return "│".into();
    }
    let inner = cols - 2;
    if total_rows <= 1 || slice_row == 0 {
        format!("┌{}┐", "─".repeat(inner))
    } else if slice_row + 1 == total_rows {
        format!("└{}┘", "─".repeat(inner))
    } else {
        format!("│{}│", " ".repeat(inner))
    }
}

#[cfg(test)]
pub(crate) fn scaled(
    out: &mut impl Write,
    row: &Row,
    y: u16,
) -> io::Result<()> {
    scaled_excluding(out, row, y, None)
}

pub(crate) fn scaled_excluding(
    out: &mut impl Write,
    row: &Row,
    y: u16,
    excluded: Option<MenuRect>,
) -> io::Result<()> {
    let fraction = match row.heading {
        Some(3) => ":n=7:d=8:v=2:h=2",
        Some(4) => ":n=3:d=4:v=2:h=2",
        Some(5) => ":n=5:d=8:v=2:h=2",
        Some(6) => ":n=4:d=7:v=2:h=2",
        _ => "",
    };
    let mut previous = None;
    let mut emitted_misspelled = false;
    for glyph in &row.glyphs {
        let glyph_cols = (glyph.text.width() as u16).max(1).saturating_mul(row.scale);
        if excluded.is_some_and(|rect| rect.intersects(glyph.x, y, glyph_cols, row.scale)) {
            continue;
        }
        let style = (
            glyph.modifiers,
            glyph.selected,
            glyph.matched,
            glyph.misspelled,
        );
        if previous != Some(style) {
            if emitted_misspelled {
                write!(out, "{RESET_UNDERLINE_COLOR}")?;
            }
            queue!(
                out,
                SetAttribute(Attribute::Reset),
                SetAttribute(Attribute::Bold)
            )?;
            for (flag, attribute) in [
                (Modifier::ITALIC, Attribute::Italic),
                (Modifier::UNDERLINED, Attribute::Underlined),
                (Modifier::REVERSED, Attribute::Reverse),
                (Modifier::CROSSED_OUT, Attribute::CrossedOut),
            ] {
                if glyph.modifiers.contains(flag)
                    && !((glyph.selected || glyph.matched) && flag == Modifier::REVERSED)
                {
                    queue!(out, SetAttribute(attribute))?;
                }
            }
            if glyph.selected {
                write!(out, "\x1b[97;44m")?;
            } else if glyph.matched {
                write!(out, "\x1b[30;43m")?;
            }
            if glyph.misspelled {
                write!(out, "{CURLY_RED_UNDERLINE}")?;
                emitted_misspelled = true;
            }
            previous = Some(style);
        }
        queue!(out, MoveTo(glyph.x, y))?;
        write!(
            out,
            "\x1b]66;s={}{};{}\x1b\\",
            row.scale, fraction, glyph.text
        )?;
    }
    if emitted_misspelled {
        write!(out, "{RESET_UNDERLINE_COLOR}")?;
    }
    queue!(out, SetAttribute(Attribute::Reset))
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use crate::document::Document;
    use crate::images::write_test_png;
    use crate::selection::Selection;
    use crate::tabs::Tab;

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
            theme: crate::terminal::TerminalTheme::Dark,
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
            theme: crate::terminal::TerminalTheme::Dark,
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
            theme: crate::terminal::TerminalTheme::Dark,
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
            theme: crate::terminal::TerminalTheme::Dark,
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

        // Resize fullscreen backend: autoresize emits CSI 2J, so draw_frame
        // must invalidate transmitted flags and retransmit the image on frame
        // 2.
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
                theme: crate::terminal::TerminalTheme::Dark,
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
                    crate::render::body(
                        frame,
                        &page,
                        0,
                        3,
                        &crate::render::Footer::Status(""),
                        &bar,
                    );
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
    fn resize_event_without_grid_clear_preserves_transmitted_image_state() {
        use crossterm::event::Event;

        let dir = tempfile::tempdir().unwrap();
        let img = image::RgbaImage::from_pixel(80, 60, image::Rgba([90, 40, 130, 255]));
        img.save(dir.path().join("pic.png")).unwrap();

        let mut editor = crate::editor::Editor::new(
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
            theme: crate::terminal::TerminalTheme::Dark,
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

        // Receiving Event::Resize alone (without Ratatui clearing the
        // fullscreen grid via CSI 2J) must not clear transmitted flags.
        editor.send(Event::Resize(60, 12), 60, 12, now);
        assert!(editor.images.image_data(id).unwrap().3);
    }

    use super::scaled;
    use crate::layout::test_layout as layout;
    use crate::layout::test_preview as preview;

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
    fn help_frame_clears_kitty_placements_without_evicting_transmitted_images() {
        let dir = tempfile::tempdir().unwrap();
        write_test_png(&dir.path().join("pic.png"), 100, 60, [20, 120, 220, 255]);
        let text = "# Heading\n![Pic](pic.png)\nend";
        let mut store = crate::images::ImageStore::synchronous();
        let mut cache = crate::markdown::SyntaxCache::default();
        let mut ctx = crate::layout::ImageContext {
            store: &mut store,
            base_dir: Some(dir.path()),
            cell: crate::images::CellSize::default(),
            revealed_inline: None,
            stable_preview: None,
            kitty_graphics: true,
            theme: crate::terminal::TerminalTheme::Dark,
        };
        let page = crate::layout::layout_with_images(
            text,
            Selection::at(text.len()),
            Default::default(),
            60,
            14,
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
                viewport: ratatui::Viewport::Fixed(ratatui::layout::Rect::new(0, 0, 60, 14)),
            },
        )
        .unwrap();

        // Draw document frame: transmits image and emits scaled heading.
        crate::render::draw_frame(
            &mut terminal,
            &mut shared,
            &page,
            0,
            13,
            crate::render::Footer::Status("ready"),
            &bar,
            true,
            Some(&mut store),
        )
        .unwrap();
        let doc_frame = String::from_utf8(std::mem::take(&mut *shared.0.lock().unwrap())).unwrap();
        assert_eq!(doc_frame.matches("a=t,").count(), 1);
        assert_eq!(doc_frame.matches("a=p,").count(), 1);
        assert!(doc_frame.contains("\x1b]66;"));

        // Draw help frame: deletes active placements with CSI 2K, never CSI 2J,
        // emits no scaled headings or image placements.
        let mut pane = crate::help::HelpPane::default();
        pane.open();
        let help_view = pane.view(60, 14);
        crate::render::draw_help_frame(
            &mut terminal,
            &mut shared,
            &help_view,
            14,
            true,
            Some(&mut store),
        )
        .unwrap();
        let help_frame = String::from_utf8(std::mem::take(&mut *shared.0.lock().unwrap())).unwrap();
        assert!(!help_frame.contains("\x1b[2J"));
        assert!(help_frame.contains("\x1b[2K"));
        assert!(help_frame.contains("\x1b_Ga=d,d=a,q=2\x1b\\"));
        assert_eq!(help_frame.matches("a=t,").count(), 0);
        assert_eq!(help_frame.matches("a=p,").count(), 0);
        assert!(!help_frame.contains("\x1b]66;"));

        // Closing help and redrawing the document places the cached image
        // without retransmitting it.
        crate::render::draw_frame(
            &mut terminal,
            &mut shared,
            &page,
            0,
            13,
            crate::render::Footer::Status("ready"),
            &bar,
            true,
            Some(&mut store),
        )
        .unwrap();
        let after_help = String::from_utf8(std::mem::take(&mut *shared.0.lock().unwrap())).unwrap();
        assert_eq!(after_help.matches("a=t,").count(), 0);
        assert_eq!(after_help.matches("a=p,").count(), 1);
    }
}
