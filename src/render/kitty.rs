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

use crate::images::ImageStore;
use crate::images::KittyPlacement;
use crate::images::write_place_image;
use crate::images::write_transmit_rgba;
use crate::layout::BlockImageRow;
use crate::layout::ImageLabelKind;
use crate::layout::Page;
use crate::layout::Row;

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

pub(crate) fn collect_kitty_placements(
    page: &Page,
    top: usize,
    height: u16,
    y_offset: u16,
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

pub(crate) fn scaled(
    out: &mut impl Write,
    row: &Row,
    y: u16,
) -> io::Result<()> {
    let fraction = match row.heading {
        Some(3) => ":n=7:d=8:v=2:h=2",
        Some(4) => ":n=3:d=4:v=2:h=2",
        Some(5) => ":n=5:d=8:v=2:h=2",
        Some(6) => ":n=4:d=7:v=2:h=2",
        _ => "",
    };
    let mut previous = None;
    for glyph in &row.glyphs {
        let style = (glyph.modifiers, glyph.selected, glyph.matched);
        if previous != Some(style) {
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
            previous = Some(style);
        }
        queue!(out, MoveTo(glyph.x, y))?;
        write!(
            out,
            "\x1b]66;s={}{};{}\x1b\\",
            row.scale, fraction, glyph.text
        )?;
    }
    queue!(out, SetAttribute(Attribute::Reset))
}
