use std::io;
use std::io::Write;

use super::Screen;
use super::glyph_style;
use super::screen::reset_style;
use super::screen::write_style_transition;
use crate::images::ImageStore;
use crate::images::KittyPlacement;
use crate::images::PlacementMode;
use crate::images::write_place_image;
use crate::images::write_transmit_rgba;
use crate::layout::BlockImageRow;
use crate::layout::ImageLabelKind;
use crate::layout::Page;
use crate::layout::Row;
use crate::markdown::Script;
use crate::style::Rect;
use crate::style::Reset;
use crate::style::Style;
use crate::terminal::write_clear_current_line;
use crate::terminal::write_move_to;
use crate::theme::Theme;
use crate::theme::fg_style;

pub(super) fn clear_screen_preserving_images(
    out: &mut impl Write,
    rows: u16,
) -> io::Result<()> {
    write!(out, "{Reset}")?;
    for y in 0..rows {
        write_move_to(out, 0, y)?;
        write_clear_current_line(out)?;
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
    collect_kitty_placements_excluding(page, top, height, y_offset, None, PlacementMode::FitCells)
}

pub(crate) fn collect_kitty_placements_excluding(
    page: &Page,
    top: usize,
    height: u16,
    y_offset: u16,
    excluded: Option<Rect>,
    placement_mode: PlacementMode,
) -> Vec<KittyPlacement> {
    struct ActiveRun {
        instance: usize,
        image_id: u32,
        screen_x: u16,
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
        let src_w = run.px_w.max(1);
        placements.push(KittyPlacement {
            image_id: run.image_id,
            placement_id: *next_pid,
            screen_x: run.screen_x,
            screen_y: run.first_screen_y,
            src_y,
            src_w,
            src_h,
            cols: run.cols,
            rows,
            z: 0,
            sizing: placement_mode.sizing_for(src_w, src_h, run.cols, rows),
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
                    && run.screen_x == row.x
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
                    screen_x: row.x,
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
                let src_w = px_w.max(1);
                let src_h = px_h.max(1);
                placements.push(KittyPlacement {
                    image_id,
                    placement_id: next_pid,
                    screen_x: inline.x,
                    screen_y,
                    src_y: 0,
                    src_w,
                    src_h,
                    cols: inline.cols,
                    rows: 1,
                    // Render behind text glyphs when highlighted so selection
                    // and match markers remain visible over opaque images.
                    z: if inline.selected || inline.matched {
                        -1
                    } else {
                        0
                    },
                    sizing: placement_mode.sizing_for(src_w, src_h, inline.cols, 1),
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
    theme: &Theme,
) -> Style {
    if selected {
        return theme.ui.selection.layer_over(theme.base_style());
    }
    if matched {
        return theme.ui.search_match.layer_over(theme.base_style());
    }
    let link_color = theme.markdown.link.or(theme.semantic.accent);
    match kind {
        ImageLabelKind::Caption => theme.on_canvas(theme.semantic.dim).italic(),
        ImageLabelKind::Loading => theme.on_canvas(theme.semantic.dim),
        ImageLabelKind::Plain => theme.on_canvas(fg_style(link_color)),
        ImageLabelKind::Remote => theme.on_canvas(fg_style(link_color)).underline(),
        ImageLabelKind::Missing | ImageLabelKind::Error => {
            theme.on_canvas(fg_style(theme.semantic.error))
        }
    }
}

pub(super) fn draw_block_image_row(
    screen: &mut Screen,
    width: u16,
    y: u16,
    x: u16,
    block: &BlockImageRow,
    theme: &Theme,
) {
    let avail = width.saturating_sub(x);
    if avail == 0 {
        return;
    }
    match block {
        BlockImageRow::Slice {
            image_id,
            slice_row,
            total_rows,
            cols,
            selected,
            ..
        } => {
            let visible_cols = (*cols).min(avail);
            if image_id.is_none() {
                let style = if *selected {
                    theme.ui.selection.layer_over(theme.base_style())
                } else {
                    theme.on_canvas(theme.semantic.dim)
                };
                let line = placeholder_box_row(*slice_row, *total_rows, visible_cols);
                screen.set_string(x, y, line, style);
            } else if *selected {
                // Highlight the cell right past the image edge so selection is
                // clearly visible even for opaque images.
                let marker_x = x.saturating_add(visible_cols).min(width.saturating_sub(1));
                screen.set_string(
                    marker_x,
                    y,
                    " ",
                    Style::new().bg_color(Some(theme.ui.selection_marker_fg())),
                );
            }
        }
        BlockImageRow::Label {
            text,
            kind,
            selected,
            matched,
            ..
        } => {
            let style = image_label_style(*kind, *selected, *matched, theme);
            screen.set_stringn(x, y, text, usize::from(avail), style);
        }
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
    scaled_excluding(out, row, y, u16::MAX, true, None, &Theme::default_ansi())
}

fn heading_fraction(
    heading: Option<usize>,
    script: Option<Script>,
) -> &'static str {
    match (heading, script) {
        (Some(3), None) => ":n=7:d=8:v=2:h=2",
        (Some(4), None) => ":n=3:d=4:v=2:h=2",
        (Some(5), None) => ":n=5:d=8:v=2:h=2",
        (Some(6), None) => ":n=4:d=7:v=2:h=2",
        (_, None) => "",
        (Some(3), Some(Script::Superscript)) => ":n=4:d=9:v=0:h=2",
        (Some(3), Some(Script::Subscript)) => ":n=4:d=9:v=1:h=2",
        (Some(4), Some(Script::Superscript)) => ":n=3:d=8:v=0:h=2",
        (Some(4), Some(Script::Subscript)) => ":n=3:d=8:v=1:h=2",
        (Some(5), Some(Script::Superscript)) => ":n=4:d=13:v=0:h=2",
        (Some(5), Some(Script::Subscript)) => ":n=4:d=13:v=1:h=2",
        (Some(6), Some(Script::Superscript)) => ":n=2:d=7:v=0:h=2",
        (Some(6), Some(Script::Subscript)) => ":n=2:d=7:v=1:h=2",
        (_, Some(Script::Superscript)) => ":n=1:d=2:v=0:h=2",
        (_, Some(Script::Subscript)) => ":n=1:d=2:v=1:h=2",
    }
}

fn unscaled_script_prefix(script: Script) -> &'static str {
    match script {
        Script::Superscript => "n=1:d=2:v=0:h=2",
        Script::Subscript => "n=1:d=2:v=1:h=2",
    }
}

pub(crate) fn unscaled_osc66_excluding(
    out: &mut impl Write,
    row: &Row,
    y: u16,
    area_width: u16,
    curly_underlines: bool,
    excluded: Option<Rect>,
    theme: &Theme,
) -> io::Result<()> {
    let mut current_style: Option<Style> = None;
    for glyph in &row.glyphs {
        if glyph.explicit_width.is_none() && glyph.script.is_none() {
            continue;
        }
        if glyph.text.is_empty() {
            continue;
        }
        let glyph_cols = glyph.width.max(1);
        if glyph.x >= area_width || glyph_cols > area_width - glyph.x {
            continue;
        }
        if excluded.is_some_and(|rect| rect.intersects(glyph.x, y, glyph_cols, 1)) {
            continue;
        }
        let style = glyph_style(glyph, curly_underlines, false, theme);
        if current_style != Some(style) {
            write_style_transition(out, current_style.unwrap_or_default(), style)?;
            current_style = Some(style);
        }
        write_move_to(out, glyph.x, y)?;
        match (glyph.script, glyph.explicit_width) {
            (Some(script), Some(explicit)) => write!(
                out,
                "\x1b]66;{}:w={};{}\x1b\\",
                unscaled_script_prefix(script),
                explicit,
                glyph.text
            )?,
            (Some(script), None) => write!(
                out,
                "\x1b]66;{};{}\x1b\\",
                unscaled_script_prefix(script),
                glyph.text
            )?,
            (None, Some(explicit)) => write!(out, "\x1b]66;w={explicit};{}\x1b\\", glyph.text)?,
            (None, None) => unreachable!(),
        }
    }
    if let Some(style) = current_style {
        reset_style(out, style)?;
    }
    Ok(())
}

pub(crate) fn scaled_excluding(
    out: &mut impl Write,
    row: &Row,
    y: u16,
    area_width: u16,
    curly_underlines: bool,
    excluded: Option<Rect>,
    theme: &Theme,
) -> io::Result<()> {
    let mut current_style: Option<Style> = None;
    for glyph in &row.glyphs {
        if glyph.text.is_empty() {
            continue;
        }
        let glyph_cols = glyph.width.max(1);
        if glyph.x >= area_width || glyph_cols > area_width - glyph.x {
            continue;
        }
        if excluded.is_some_and(|rect| rect.intersects(glyph.x, y, glyph_cols, row.scale)) {
            continue;
        }
        let style = glyph_style(glyph, curly_underlines, true, theme);
        if current_style != Some(style) {
            write_style_transition(out, current_style.unwrap_or_default(), style)?;
            current_style = Some(style);
        }
        let fraction = heading_fraction(row.heading, glyph.script);
        write_move_to(out, glyph.x, y)?;
        if let Some(explicit) = glyph.explicit_width {
            write!(
                out,
                "\x1b]66;s={}{}:w={};{}\x1b\\",
                row.scale, fraction, explicit, glyph.text
            )?;
        } else {
            write!(
                out,
                "\x1b]66;s={}{};{}\x1b\\",
                row.scale, fraction, glyph.text
            )?;
        }
    }
    if let Some(style) = current_style {
        reset_style(out, style)?;
    }
    Ok(())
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

        let mut buf = crate::render::Screen::new(40, 5);
        let bar = crate::render::TabBar::default();
        crate::render::body(
            &mut buf,
            &page,
            0,
            4,
            &crate::render::Footer::Status(""),
            &bar,
        );
        assert_eq!(buf[(2, 0)].symbol(), "▌");
        assert_eq!(
            buf[(2, 0)].style.get_fg_color(),
            Some(crate::style::AnsiColor::Blue.into())
        );
        assert_eq!(buf[(5, 0)].symbol(), "▐");
        assert_eq!(
            buf[(5, 0)].style.get_fg_color(),
            Some(crate::style::AnsiColor::Blue.into())
        );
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
        let bar = crate::render::TabBar::default();
        let size = crate::style::Size::new(40, 10);

        let mut frame1_buf = Vec::new();
        crate::render::draw_frame(
            &mut frame1_buf,
            size,
            &page,
            0,
            9,
            crate::render::Footer::Status("ready"),
            &bar,
            true,
            Some(&mut store),
        )
        .unwrap();
        let frame1 = String::from_utf8(frame1_buf).unwrap();
        assert!(!frame1.contains("\x1b[2J"));
        assert!(frame1.contains("\x1b[2K"));
        assert!(frame1.contains("\x1b_Ga=d,d=a,q=2\x1b\\"));
        assert_eq!(frame1.matches("a=t,").count(), 1);
        assert_eq!(frame1.matches("a=p,").count(), 1);

        let mut frame2_buf = Vec::new();
        crate::render::draw_frame(
            &mut frame2_buf,
            size,
            &page,
            0,
            9,
            crate::render::Footer::Status("ready"),
            &bar,
            true,
            Some(&mut store),
        )
        .unwrap();
        let frame2 = String::from_utf8(frame2_buf).unwrap();
        assert!(!frame2.contains("\x1b[2J"));
        assert!(frame2.contains("\x1b[2K"));
        assert!(frame2.contains("\x1b_Ga=d,d=a,q=2\x1b\\"));
        assert_eq!(frame2.matches("a=t,").count(), 0);
        assert_eq!(frame2.matches("a=p,").count(), 1);
    }

    #[test]
    fn resize_draw_preserves_kitty_images_without_csi_2j() {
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
        let bar = crate::render::TabBar::default();

        let mut f1_buf = Vec::new();
        crate::render::draw_frame(
            &mut f1_buf,
            crate::style::Size::new(40, 10),
            &page,
            0,
            9,
            crate::render::Footer::Status("ok"),
            &bar,
            true,
            Some(&mut store),
        )
        .unwrap();
        let f1 = String::from_utf8(f1_buf).unwrap();
        assert!(!f1.contains("\x1b[2J"));
        assert_eq!(f1.matches("a=t,").count(), 1);

        // Resizing clears line-by-line (CSI 2K) without CSI 2J, so Kitty keeps
        // transmitted image data and frame 2 re-places without retransmitting.
        let mut f2_buf = Vec::new();
        crate::render::draw_frame(
            &mut f2_buf,
            crate::style::Size::new(50, 12),
            &page,
            0,
            11,
            crate::render::Footer::Status("ok"),
            &bar,
            true,
            Some(&mut store),
        )
        .unwrap();
        let f2 = String::from_utf8(f2_buf).unwrap();
        assert!(!f2.contains("\x1b[2J"));
        assert!(f2.contains("\x1b[2K"));
        assert_eq!(f2.matches("a=t,").count(), 0);
        assert_eq!(f2.matches("a=p,").count(), 1);
    }

    #[test]
    fn plain_inline_image_label_width_matches_screen_cell_width() {
        use std::path::PathBuf;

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

            let mut buf = crate::render::Screen::new(40, 4);
            crate::render::body(
                &mut buf,
                &page,
                0,
                3,
                &crate::render::Footer::Status(""),
                &bar,
            );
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
        use crate::terminal::event::Event;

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
            explicit_width: true,
            prose: crate::layout::ProseMode::FullWidth,
        };
        let index = editor.tabs[0].document.tree();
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
        let page = view.page_with_images(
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

        // Receiving Event::Resize must not clear transmitted flags because
        // Kitty draws clear line-by-line (CSI 2K) instead of CSI 2J.
        editor.send(Event::resize(60, 12), 60, 12, now);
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

        let bar = crate::render::TabBar::default();
        let size = crate::style::Size::new(60, 14);

        // Draw document frame: transmits image and emits scaled heading.
        let mut doc_buf = Vec::new();
        crate::render::draw_frame(
            &mut doc_buf,
            size,
            &page,
            0,
            13,
            crate::render::Footer::Status("ready"),
            &bar,
            true,
            Some(&mut store),
        )
        .unwrap();
        let doc_frame = String::from_utf8(doc_buf).unwrap();
        assert_eq!(doc_frame.matches("a=t,").count(), 1);
        assert_eq!(doc_frame.matches("a=p,").count(), 1);
        assert!(doc_frame.contains("\x1b]66;"));

        // Draw help frame: deletes active placements with CSI 2K, never CSI 2J,
        // emits no scaled headings or image placements.
        let mut pane = crate::help::HelpPane::default();
        pane.open();
        let help_view = pane.view(60, 14);
        let mut help_buf = Vec::new();
        let mut help_screen = crate::render::Screen::new(0, 0);
        crate::render::draw_help_frame(
            &mut help_screen,
            &mut help_buf,
            size,
            &help_view,
            true,
            false,
            Some(&mut store),
            &crate::theme::Theme::default_ansi(),
        )
        .unwrap();
        let help_frame = String::from_utf8(help_buf).unwrap();
        assert!(!help_frame.contains("\x1b[2J"));
        assert!(help_frame.contains("\x1b[2K"));
        assert!(help_frame.contains("\x1b_Ga=d,d=a,q=2\x1b\\"));
        assert_eq!(help_frame.matches("a=t,").count(), 0);
        assert_eq!(help_frame.matches("a=p,").count(), 0);
        assert!(!help_frame.contains("\x1b]66;"));

        // Closing help and redrawing the document places the cached image
        // without retransmitting it.
        let mut after_buf = Vec::new();
        crate::render::draw_frame(
            &mut after_buf,
            size,
            &page,
            0,
            13,
            crate::render::Footer::Status("ready"),
            &bar,
            true,
            Some(&mut store),
        )
        .unwrap();
        let after_help = String::from_utf8(after_buf).unwrap();
        assert_eq!(after_help.matches("a=t,").count(), 0);
        assert_eq!(after_help.matches("a=p,").count(), 1);
    }

    #[test]
    fn explicit_width_checkbox_toggles_on_both_cells_moves_cursor_cleanly_and_emits_osc66() {
        use std::time::Duration;

        use crate::terminal::event::Event;
        use crate::terminal::event::KeyCode;
        use crate::terminal::event::KeyEvent;
        use crate::terminal::event::KeyModifiers;
        use crate::terminal::event::MouseButton;
        use crate::terminal::event::MouseEvent;
        use crate::terminal::event::MouseEventKind;

        let text = "- [ ] Todo\n- [x] Done\n";
        let caps = crate::terminal::TerminalCapabilities {
            sizing: false,
            explicit_width: true,
            graphics: false,
            curly_underlines: true,
            theme: crate::terminal::TerminalTheme::Dark,
        };
        let mut editor = crate::editor::Editor::with_capabilities(
            vec![Tab::new("tasks.md".into(), Document::new(text.into()))],
            caps,
        );
        // Start with cursor on 'T' (byte 6) so the checkbox is collapsed.
        let t_offset = text.find('T').unwrap();
        let space_offset = t_offset - 1;
        editor.tabs[0].selection = Selection::at(t_offset);

        let view = crate::layout::View {
            width: 40,
            height: 6,
            kitty: false,
            explicit_width: true,
            prose: crate::layout::ProseMode::FullWidth,
        };
        type GlyphSnapshot = (u16, u16, Option<u8>, String);
        let layout_now = |ed: &mut crate::editor::Editor| -> (Vec<GlyphSnapshot>, (usize, u16)) {
            let tab = &mut ed.tabs[0];
            let index = tab.document.tree();
            let window = view.window(&tab.document.text, index, tab.selection.cursor);
            let page = view.page(&window, index, tab.selection, Default::default());
            let row0 = page.rows[0]
                .glyphs
                .iter()
                .map(|g| (g.x, g.width, g.explicit_width, g.text.as_str().to_owned()))
                .collect();
            (row0, page.caret)
        };

        // Row 0 layout: bullet at 0 (w=1), space at 1 (w=1), ballot box at 2
        // (w=2, explicit=Some(2)), visible space at 4 (w=1), 'T' at 5 (w=1).
        let (row0, caret_on_t) = layout_now(&mut editor);
        assert_eq!(row0[0], (0, 1, None, "\u{2022}".into()));
        assert_eq!(row0[1], (1, 1, None, " ".into()));
        assert_eq!(row0[2], (2, 2, Some(2), "\u{2610}".into()));
        assert_eq!(row0[3], (4, 1, None, " ".into()));
        assert_eq!(row0[4], (5, 1, None, "T".into()));
        assert_eq!(caret_on_t, (0, 5));

        let now = Instant::now();
        // First Left from 'T' moves onto the visible space at column 4 while
        // keeping the checkbox collapsed.
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE)),
            40,
            7,
            now,
        );
        assert_eq!(editor.tabs[0].selection, Selection::at(space_offset));
        let (row0_space, caret_on_space) = layout_now(&mut editor);
        assert_eq!(caret_on_space, (0, 4));
        assert_eq!(row0_space[2].3, "\u{2610}");

        // Second Left enters the checkbox range and reveals "[ ]".
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE)),
            40,
            7,
            now,
        );
        assert_eq!(editor.tabs[0].selection, Selection::at(space_offset - 1));
        let (row0_revealed, _) = layout_now(&mut editor);
        let revealed_text: String = row0_revealed.iter().map(|g| g.3.as_str()).collect();
        assert_eq!(revealed_text, "\u{2022} [ ] Todo");

        // Move back to 'T' so the checkbox collapses again.
        editor.tabs[0].selection = Selection::at(t_offset);

        // Clicking column 3 (the SECOND half of the 2-cell checkbox) toggles it
        // on without revealing raw brackets.
        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
        ] {
            editor.send(
                Event::Mouse(MouseEvent {
                    kind,
                    column: 3,
                    row: 0,
                    modifiers: KeyModifiers::NONE,
                }),
                40,
                7,
                now,
            );
        }
        assert_eq!(editor.tabs[0].document.source(), "- [x] Todo\n- [x] Done\n");

        // Clicking column 2 (the FIRST half) toggles it back off.
        let t2 = now + Duration::from_secs(1);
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
                t2,
            );
        }
        assert_eq!(editor.tabs[0].document.source(), "- [ ] Todo\n- [x] Done\n");

        // Clicking column 4 (the visible space after the checkbox) places the
        // cursor on the space without toggling the checkbox.
        let t3 = t2 + Duration::from_secs(1);
        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
        ] {
            editor.send(
                Event::Mouse(MouseEvent {
                    kind,
                    column: 4,
                    row: 0,
                    modifiers: KeyModifiers::NONE,
                }),
                40,
                7,
                t3,
            );
        }
        assert_eq!(editor.tabs[0].document.source(), "- [ ] Todo\n- [x] Done\n");
        assert_eq!(editor.tabs[0].selection, Selection::at(space_offset));

        // Alt-clicking column 3 (second half of checkbox) reveals "[ ]".
        let t4 = t3 + Duration::from_secs(1);
        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
        ] {
            editor.send(
                Event::Mouse(MouseEvent {
                    kind,
                    column: 3,
                    row: 0,
                    modifiers: KeyModifiers::ALT,
                }),
                40,
                7,
                t4,
            );
        }
        let (row0_shift, _) = layout_now(&mut editor);
        let shift_text: String = row0_shift.iter().map(|g| g.3.as_str()).collect();
        assert_eq!(shift_text, "\u{2022} [ ] Todo");

        // Rendering emits OSC 66 `w=2` with checkbox foreground color and
        // leaves Screen cells blank where OSC 66 draws.
        editor.tabs[0].selection = Selection::at(t_offset);
        let tab = &mut editor.tabs[0];
        let index = tab.document.tree();
        let window = view.window(&tab.document.text, index, tab.selection.cursor);
        let page = view.page(&window, index, tab.selection, Default::default());
        let bar = crate::render::TabBar::default();
        let mut screen = crate::render::Screen::new(40, 7);
        crate::render::body(
            &mut screen,
            &page,
            0,
            6,
            &crate::render::Footer::Status(""),
            &bar,
        );
        assert_eq!(screen[(2, 0)].symbol(), " ");
        assert_eq!(screen[(3, 0)].symbol(), " ");
        assert_eq!(screen[(4, 0)].symbol(), " ");
        assert_eq!(screen[(5, 0)].symbol(), "T");

        let mut wire_buf = Vec::new();
        crate::render::draw_frame(
            &mut wire_buf,
            crate::style::Size::new(40, 7),
            &page,
            0,
            6,
            crate::render::Footer::Status(""),
            &bar,
            false,
            None,
        )
        .unwrap();
        let wire = String::from_utf8(wire_buf).unwrap();
        assert!(wire.contains("\x1b]66;w=2;\u{2610}\x1b\\"));
        assert!(wire.contains("\x1b]66;w=2;\u{2611}\x1b\\"));
        assert!(
            !wire.contains("\x1b]66;s="),
            "foot-like mode must not emit s= scaling"
        );
        let cyan = crate::style::AnsiColor::Cyan
            .on_default()
            .render()
            .to_string();
        assert!(wire.contains(&cyan));

        // Plain mode emits zero OSC 66 escapes and lays out the checkbox at 1
        // cell.
        let plain_page = crate::layout::test_layout_with_caps(text, t_offset, 40, 6, false, false);
        let mut plain_buf = Vec::new();
        crate::render::draw_frame(
            &mut plain_buf,
            crate::style::Size::new(40, 7),
            &plain_page,
            0,
            6,
            crate::render::Footer::Status(""),
            &bar,
            false,
            None,
        )
        .unwrap();
        let plain_wire = String::from_utf8(plain_buf).unwrap();
        assert!(!plain_wire.contains("\x1b]66;"));
        assert_eq!(plain_page.rows[0].glyphs[2].width, 1);
    }

    #[test]
    fn osc66_combines_scale_and_explicit_width_and_respects_popup_exclusion() {
        // H1 (scale 3) and H3 (fractional scale 2) with explicit-width glyphs.
        let text = "# a\u{2014}b\n### \u{2600}\na\u{2014}b\n";
        let page = crate::layout::test_layout_with_caps(text, text.len(), 60, 12, true, true);

        // Row 0: H1 "a" (x=0, w=3), em-dash (x=3, w=6, explicit=Some(2)), "b"
        // (x=9, w=3).
        let h1 = &page.rows[0];
        assert_eq!(h1.scale, 3);
        assert_eq!(
            (
                h1.glyphs[1].x,
                h1.glyphs[1].width,
                h1.glyphs[1].explicit_width
            ),
            (3, 6, Some(2))
        );
        let mut h1_out = Vec::new();
        scaled(&mut h1_out, h1, 0).unwrap();
        let h1_wire = String::from_utf8(h1_out).unwrap();
        assert!(h1_wire.contains("\x1b]66;s=3;a\x1b\\"));
        assert!(h1_wire.contains("\x1b]66;s=3:w=2;\u{2014}\x1b\\"));
        assert!(h1_wire.contains("\x1b]66;s=3;b\x1b\\"));

        // Popup overlapping right half of scaled em-dash (cols 3..9) excludes
        // it, while popup starting at col 9 preserves it.
        let mut h1_excluded = Vec::new();
        let default_theme = crate::theme::Theme::default_ansi();
        super::scaled_excluding(
            &mut h1_excluded,
            h1,
            0,
            u16::MAX,
            true,
            Some(crate::context_menu::MenuRect {
                x: 7,
                y: 0,
                width: 4,
                height: 3,
            }),
            &default_theme,
        )
        .unwrap();
        let h1_ex_wire = String::from_utf8(h1_excluded).unwrap();
        assert!(!h1_ex_wire.contains("\u{2014}"));
        assert!(h1_ex_wire.contains("\x1b]66;s=3;a\x1b\\"));

        // Row 1: H3 fractional heading with sun symbol ->
        // s=2:n=7:d=8:v=2:h=2:w=2.
        let h3 = &page.rows[1];
        let mut h3_out = Vec::new();
        scaled(&mut h3_out, h3, 3).unwrap();
        let h3_wire = String::from_utf8(h3_out).unwrap();
        assert!(h3_wire.contains("\x1b]66;s=2:n=7:d=8:v=2:h=2:w=2;\u{2600}\x1b\\"));

        // Row 2: scale=1 body "a\u{2014}b" (em-dash at cols 1..3). Popup
        // overlapping col 2 (right half of em-dash) must exclude the OSC 66
        // emission; popup starting at col 3 must keep it.
        let body_row = &page.rows[2];
        let mut body_excluded = Vec::new();
        super::unscaled_osc66_excluding(
            &mut body_excluded,
            body_row,
            5,
            60,
            true,
            Some(crate::context_menu::MenuRect {
                x: 2,
                y: 5,
                width: 5,
                height: 3,
            }),
            &default_theme,
        )
        .unwrap();
        assert!(body_excluded.is_empty());

        let mut body_kept = Vec::new();
        super::unscaled_osc66_excluding(
            &mut body_kept,
            body_row,
            5,
            60,
            true,
            Some(crate::context_menu::MenuRect {
                x: 3,
                y: 5,
                width: 5,
                height: 3,
            }),
            &default_theme,
        )
        .unwrap();
        let body_wire = String::from_utf8(body_kept).unwrap();
        assert!(body_wire.contains("\x1b]66;w=2;\u{2014}\x1b\\"));
    }

    #[test]
    fn superscript_and_subscript_emit_osc66_in_kitty_mode_and_stay_plain_otherwise() {
        let text = "2^10^ and H~2~O and x^a\u{2600}b^\n# A^b^ C~d~\n### E^f^ G~h~\n| 2^3^ | H~2~O \
                    |\n| --- | --- |\n";
        let page = crate::layout::test_layout_with_caps(text, text.len(), 60, 20, true, true);

        // Row 0: body line hides `^` and `~` in Kitty mode and marks script
        // glyphs for OSC 66 fractional sizing.
        let body = &page.rows[0];
        let body_text: String = body.glyphs.iter().map(|g| g.text).collect();
        assert_eq!(body_text, "210 and H2O and xa\u{2600}b");
        let default_theme = crate::theme::Theme::default_ansi();
        let mut wire_buf = Vec::new();
        super::unscaled_osc66_excluding(&mut wire_buf, body, 0, 60, true, None, &default_theme)
            .unwrap();
        let wire = String::from_utf8(wire_buf).unwrap();
        assert!(wire.contains("\x1b]66;n=1:d=2:v=0:h=2;1\x1b\\"));
        assert!(wire.contains("\x1b]66;n=1:d=2:v=0:h=2;0\x1b\\"));
        assert!(wire.contains("\x1b]66;n=1:d=2:v=1:h=2;2\x1b\\"));
        assert!(wire.contains("\x1b]66;n=1:d=2:v=0:h=2:w=2;\u{2600}\x1b\\"));

        // Popup overlapping the superscript `1` excludes it without affecting
        // other script glyphs on the row.
        let mut pop_buf = Vec::new();
        super::unscaled_osc66_excluding(
            &mut pop_buf,
            body,
            0,
            60,
            true,
            Some(crate::context_menu::MenuRect {
                x: 1,
                y: 0,
                width: 1,
                height: 1,
            }),
            &default_theme,
        )
        .unwrap();
        let pop_wire = String::from_utf8(pop_buf).unwrap();
        assert!(!pop_wire.contains("\x1b]66;n=1:d=2:v=0:h=2;1\x1b\\"));
        assert!(pop_wire.contains("\x1b]66;n=1:d=2:v=0:h=2;0\x1b\\"));

        // Row 1: H1 scaled heading combines integer scale with script fraction.
        let mut h1_buf = Vec::new();
        scaled(&mut h1_buf, &page.rows[1], 1).unwrap();
        let h1_wire = String::from_utf8(h1_buf).unwrap();
        assert!(h1_wire.contains("\x1b]66;s=3;A\x1b\\"));
        assert!(h1_wire.contains("\x1b]66;s=3:n=1:d=2:v=0:h=2;b\x1b\\"));
        assert!(h1_wire.contains("\x1b]66;s=3:n=1:d=2:v=1:h=2;d\x1b\\"));

        // Row 2: H3 fractional heading scales script text further down.
        let mut h3_buf = Vec::new();
        scaled(&mut h3_buf, &page.rows[2], 4).unwrap();
        let h3_wire = String::from_utf8(h3_buf).unwrap();
        assert!(h3_wire.contains("\x1b]66;s=2:n=7:d=8:v=2:h=2;E\x1b\\"));
        assert!(h3_wire.contains("\x1b]66;s=2:n=4:d=9:v=0:h=2;f\x1b\\"));
        assert!(h3_wire.contains("\x1b]66;s=2:n=4:d=9:v=1:h=2;h\x1b\\"));

        // Row 3: table header row also emits OSC 66 for script cells.
        let mut tbl_buf = Vec::new();
        super::unscaled_osc66_excluding(
            &mut tbl_buf,
            &page.rows[3],
            6,
            60,
            true,
            None,
            &default_theme,
        )
        .unwrap();
        let tbl_wire = String::from_utf8(tbl_buf).unwrap();
        assert!(tbl_wire.contains("\x1b]66;n=1:d=2:v=0:h=2;3\x1b\\"));
        assert!(tbl_wire.contains("\x1b]66;n=1:d=2:v=1:h=2;2\x1b\\"));

        // Cursor inside `^10^` reveals `^` at normal size while keeping `10`
        // styled as superscript.
        let inside = crate::layout::test_layout_with_caps(text, 2, 60, 20, true, true);
        let inside_body = &inside.rows[0];
        let inside_text: String = inside_body.glyphs.iter().map(|g| g.text).collect();
        assert_eq!(inside_text, "2^10^ and H2O and xa\u{2600}b");
        assert_eq!(inside_body.glyphs[1].text, "^");
        assert_eq!(inside_body.glyphs[1].script, None);
        assert_eq!(
            inside_body.glyphs[2].script,
            Some(crate::markdown::Script::Superscript)
        );

        // Nested script spans keep their inner delimiters visible and retain
        // the outer script level so `x^a~b~c^` is not flattened to baseline
        // subscript.
        let nested = "x^a~b~c^";
        let nested_page =
            crate::layout::test_layout_with_caps(nested, nested.len(), 60, 20, true, true);
        let nested_row = &nested_page.rows[0];
        let nested_text: String = nested_row.glyphs.iter().map(|g| g.text).collect();
        assert_eq!(nested_text, "xa~b~c");
        assert_eq!(nested_row.glyphs[0].script, None);
        for glyph in &nested_row.glyphs[1..] {
            assert_eq!(
                glyph.script,
                Some(crate::markdown::Script::Superscript),
                "nested glyph {:?} must keep outer superscript",
                glyph.text
            );
        }

        // Script spans containing inline math or image previews keep their
        // delimiters visible because image placements cannot use OSC 66 script
        // positioning.
        for with_preview in ["x ^$2$^", "x ^![dot](a.png)^"] {
            let preview_page = crate::layout::test_layout_with_caps(
                with_preview,
                with_preview.len(),
                60,
                20,
                true,
                true,
            );
            let row_text: String = preview_page.rows[0].glyphs.iter().map(|g| g.text).collect();
            assert_eq!(row_text.matches('^').count(), 2, "{with_preview}");
            assert!(
                preview_page.rows[0]
                    .glyphs
                    .iter()
                    .all(|g| g.script.is_none()),
                "{with_preview}"
            );
        }

        // Multiline scripts inside blockquotes and lists keep continuation
        // prefixes unscaled at baseline height while styling the script text.
        let quoted = "> > x^a\n> > b^\n\n- x^a\n  b^";
        let quoted_page =
            crate::layout::test_layout_with_caps(quoted, quoted.len(), 60, 20, true, true);
        let row2 = &quoted_page.rows[1];
        assert_eq!(row2.glyphs[0].text, "\u{2502}");
        assert_eq!(row2.glyphs[0].script, None);
        assert_eq!(row2.glyphs[1].text, " ");
        assert_eq!(row2.glyphs[1].script, None);
        assert_eq!(row2.glyphs[2].text, "\u{2502}");
        assert_eq!(row2.glyphs[2].script, None);
        assert_eq!(row2.glyphs[3].text, " ");
        assert_eq!(row2.glyphs[3].script, None);
        assert_eq!(row2.glyphs[4].text, "b");
        assert_eq!(
            row2.glyphs[4].script,
            Some(crate::markdown::Script::Superscript)
        );
        let list_cont = &quoted_page.rows[4];
        assert_eq!(list_cont.glyphs[0].text, " ");
        assert_eq!(list_cont.glyphs[0].script, None);
        assert_eq!(list_cont.glyphs[1].text, " ");
        assert_eq!(list_cont.glyphs[1].script, None);
        assert_eq!(list_cont.glyphs[2].text, "b");
        assert_eq!(
            list_cont.glyphs[2].script,
            Some(crate::markdown::Script::Superscript)
        );

        // Windowed multiline scripts preserve preview fallback and combining-
        // mark delimiter decisions even when the trigger lies outside the
        // layout window.
        let multi_preview = "x ^$2$\nline 1\nline 2\nend^";
        let tail_start = multi_preview.find("end^").unwrap();
        let preview_tree = crate::markdown::test_tree(multi_preview);
        let tail_md = crate::markdown::viewport_markdown(
            &preview_tree,
            &multi_preview[tail_start..],
            tail_start..multi_preview.len(),
            usize::MAX,
            usize::MAX,
            None,
            true,
            None,
            &crate::theme::DEFAULT_THEME,
        );
        assert!(!tail_md.formats[multi_preview.len() - 1].is_hidden());
        assert_eq!(tail_md.formats[tail_start].script, None);

        let multi_comb = "x^line 1\nline 2\nend^\u{301}z";
        let head_end = multi_comb.find('\n').unwrap();
        let comb_tree = crate::markdown::test_tree(multi_comb);
        let head_md = crate::markdown::viewport_markdown(
            &comb_tree,
            &multi_comb[..head_end],
            0..head_end,
            usize::MAX,
            usize::MAX,
            None,
            true,
            None,
            &crate::theme::DEFAULT_THEME,
        );
        assert!(!head_md.formats[1].is_hidden());
        assert_eq!(
            head_md.formats[2].script,
            Some(crate::markdown::Script::Superscript)
        );

        // Combining marks attached to a script delimiter keep delimiters
        // visible so the combining mark is never dropped.
        let combining = "x^a^\u{301}z";
        let comb_page =
            crate::layout::test_layout_with_caps(combining, combining.len(), 60, 20, true, true);
        let comb_text: String = comb_page.rows[0].glyphs.iter().map(|g| g.text).collect();
        assert_eq!(comb_text, "x^a^\u{301}z");
        assert_eq!(
            comb_page.rows[0].glyphs[2].script,
            Some(crate::markdown::Script::Superscript)
        );

        // HTML `<sup>` and `<sub>` emit the same fractional OSC 66 sequences
        // in Kitty mode and stay literal in plain mode.
        let html_scripts = "2<sup>10</sup> and H<sub>2</sub>O";
        let html_kitty = crate::layout::test_layout_with_caps(
            html_scripts,
            html_scripts.len(),
            60,
            20,
            true,
            true,
        );
        let html_text: String = html_kitty.rows[0].glyphs.iter().map(|g| g.text).collect();
        assert_eq!(html_text, "210 and H2O");
        let mut html_buf = Vec::new();
        super::unscaled_osc66_excluding(
            &mut html_buf,
            &html_kitty.rows[0],
            0,
            60,
            true,
            None,
            &default_theme,
        )
        .unwrap();
        let html_wire = String::from_utf8(html_buf).unwrap();
        assert!(html_wire.contains("\x1b]66;n=1:d=2:v=0:h=2;1\x1b\\"));
        assert!(html_wire.contains("\x1b]66;n=1:d=2:v=0:h=2;0\x1b\\"));
        assert!(html_wire.contains("\x1b]66;n=1:d=2:v=1:h=2;2\x1b\\"));

        let html_plain = crate::layout::test_layout_with_caps(
            html_scripts,
            html_scripts.len(),
            60,
            20,
            false,
            true,
        );
        let html_plain_text: String = html_plain.rows[0].glyphs.iter().map(|g| g.text).collect();
        assert_eq!(html_plain_text, html_scripts);

        // Plain mode and foot-like explicit-width-only mode keep delimiters
        // visible and emit no fractional OSC 66 sizing.
        for explicit in [false, true] {
            let plain =
                crate::layout::test_layout_with_caps(text, text.len(), 60, 20, false, explicit);
            let plain_text: String = plain.rows[0].glyphs.iter().map(|g| g.text).collect();
            assert_eq!(plain_text, "2^10^ and H~2~O and x^a\u{2600}b^");
            let mut plain_buf = Vec::new();
            super::unscaled_osc66_excluding(
                &mut plain_buf,
                &plain.rows[0],
                0,
                60,
                true,
                None,
                &default_theme,
            )
            .unwrap();
            let plain_wire = String::from_utf8(plain_buf).unwrap();
            assert!(!plain_wire.contains("n=1:d=2"));
        }
    }

    #[test]
    fn pixel_exact_mode_omits_cell_scaling_except_when_narrowed() {
        let dir = tempfile::tempdir().unwrap();
        write_test_png(&dir.path().join("demo.png"), 818, 461, [40, 80, 120, 255]);
        write_test_png(&dir.path().join("badge.png"), 120, 20, [200, 100, 50, 255]);
        let cell = crate::images::CellSize {
            width: 10,
            height: 20,
        };
        let mode = crate::images::PlacementMode::PixelExact(cell);

        // Full and partially scrolled block image omits `c=` and `r=`.
        let block_text = "![Demo](demo.png)\nend";
        let mut store = crate::images::ImageStore::synchronous();
        let mut cache = crate::markdown::SyntaxCache::default();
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
            block_text,
            Selection::at(block_text.len()),
            Default::default(),
            100,
            40,
            true,
            &mut cache,
            Some(&mut ctx),
        );

        let full = super::collect_kitty_placements_excluding(&page, 0, 30, 0, None, mode);
        assert_eq!(full.len(), 1);
        assert_eq!(full[0].sizing, crate::images::PlacementSizing::PixelExact);

        let mut full_wire = Vec::new();
        let mut screen = crate::render::Screen::new(0, 0);
        crate::render::draw_frame_with_options(
            &mut screen,
            &mut full_wire,
            crate::style::Size::new(100, 32),
            &page,
            0,
            30,
            crate::render::Footer::Status(""),
            &crate::render::TabBar::default(),
            crate::render::DrawOptions {
                kitty_graphics: true,
                placement_mode: mode,
                ..crate::render::DrawOptions::default()
            },
            Some(&mut store),
        )
        .unwrap();
        let full_wire = String::from_utf8(full_wire).unwrap();
        assert!(full_wire.contains("a=p,i=1,p=1,x=0,y=0,w=820,h=480,C=1,q=2\x1b\\"));
        assert!(!full_wire.contains(",c="));
        assert!(!full_wire.contains(",r="));

        let clipped = super::collect_kitty_placements_excluding(&page, 3, 10, 1, None, mode);
        assert_eq!(clipped.len(), 1);
        assert_eq!(clipped[0].src_y, 60);
        assert_eq!(clipped[0].src_h, 200);
        assert_eq!(
            clipped[0].sizing,
            crate::images::PlacementSizing::PixelExact
        );

        // Estimated cell dimensions (`FitCells`) keep explicit `c=`/`r=` on the
        // wire.
        let mut fit_wire = Vec::new();
        crate::render::draw_frame_with_options(
            &mut screen,
            &mut fit_wire,
            crate::style::Size::new(100, 32),
            &page,
            0,
            30,
            crate::render::Footer::Status(""),
            &crate::render::TabBar::default(),
            crate::render::DrawOptions {
                kitty_graphics: true,
                placement_mode: crate::images::PlacementMode::FitCells,
                ..crate::render::DrawOptions::default()
            },
            Some(&mut store),
        )
        .unwrap();
        let fit_wire = String::from_utf8(fit_wire).unwrap();
        assert!(fit_wire.contains("a=p,i=1,p=1,x=0,y=0,w=820,h=480,c=82,r=24,C=1,q=2\x1b\\"));

        // Inline image renders 1:1 when it fits the measured cell box, and
        // falls back to FitCells if the source pixels exceed the reserved box.
        let inline_text = "A ![badge](badge.png) B";
        let mut inline_store = crate::images::ImageStore::synchronous();
        let mut inline_ctx = crate::layout::ImageContext {
            store: &mut inline_store,
            base_dir: Some(dir.path()),
            cell,
            revealed_inline: None,
            stable_preview: None,
            kitty_graphics: true,
            theme: crate::terminal::TerminalTheme::Dark,
        };
        let inline_page = crate::layout::layout_with_images(
            inline_text,
            Selection::at(inline_text.len()),
            Default::default(),
            40,
            10,
            true,
            &mut cache,
            Some(&mut inline_ctx),
        );
        let inline_exact =
            super::collect_kitty_placements_excluding(&inline_page, 0, 10, 0, None, mode);
        assert_eq!(inline_exact.len(), 1);
        assert_eq!(
            inline_exact[0].sizing,
            crate::images::PlacementSizing::PixelExact
        );

        let smaller_mode = crate::images::PlacementMode::PixelExact(crate::images::CellSize {
            width: 8,
            height: 20,
        });
        let inline_narrowed =
            super::collect_kitty_placements_excluding(&inline_page, 0, 10, 0, None, smaller_mode);
        assert_eq!(inline_narrowed.len(), 1);
        assert_eq!(
            inline_narrowed[0].sizing,
            crate::images::PlacementSizing::FitCells
        );
    }
}
