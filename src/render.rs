use std::io;
use std::io::Write;

use crossterm::SynchronizedUpdate;
use crossterm::cursor::MoveTo;
use crossterm::cursor::Show;
use crossterm::queue;
use crossterm::style::Attribute;
use crossterm::style::SetAttribute;
use ratatui::DefaultTerminal;
use ratatui::Frame;
use ratatui::prelude::*;

use crate::layout::Page;
use crate::layout::Row;

pub fn draw(
    terminal: &mut DefaultTerminal,
    page: &Page,
    top: usize,
    height: u16,
    status: &str,
) -> io::Result<()> {
    io::stdout().sync_update(|out| -> io::Result<()> {
        // Discard the previous frame, including multi-cell OSC glyphs that
        // Ratatui cannot track. Terminal::clear would query the cursor on
        // every keystroke, even on terminals that do not answer.
        terminal.backend_mut().clear()?;
        terminal.swap_buffers();
        terminal.draw(|frame| body(frame, page, top, height, status))?;
        let mut cursor = None;
        for (index, y, row) in page.visible(top, height) {
            if row.scale > 1 {
                scaled(out, row, y)?;
            }
            if page.contains_cursor && page.caret.0 == index {
                cursor = Some((page.caret.1, y));
            }
        }
        if let Some((x, y)) = cursor {
            queue!(out, MoveTo(x, y), Show)?;
        }
        Ok(())
    })?
}

pub(crate) fn body(
    frame: &mut Frame,
    page: &Page,
    top: usize,
    height: u16,
    status: &str,
) {
    let area = frame.area();
    for (_, y, row) in page.visible(top, height) {
        if let Some(x) = row.selected_break
            && x < area.width
            && y < area.height
        {
            frame
                .buffer_mut()
                .set_string(x, y, " ", Style::new().bg(Color::Blue));
        }
        if row.scale > 1 || y >= area.height {
            continue;
        }
        for glyph in &row.glyphs {
            if glyph.x < area.width {
                let mut style = Style::new()
                    .fg(glyph.foreground)
                    .add_modifier(glyph.modifiers);
                if glyph.selected {
                    style = style.remove_modifier(Modifier::REVERSED).white().on_blue();
                }
                frame.buffer_mut().set_string(glyph.x, y, glyph.text, style);
            }
        }
    }
    let safe: String = status.chars().filter(|c| !c.is_control()).collect();
    frame.render_widget(
        Line::from(safe).reversed(),
        area.rows().next_back().unwrap_or_default(),
    );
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
        let style = (glyph.modifiers, glyph.selected);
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
                if glyph.modifiers.contains(flag) && !(glyph.selected && flag == Modifier::REVERSED)
                {
                    queue!(out, SetAttribute(attribute))?;
                }
            }
            if glyph.selected {
                write!(out, "\x1b[97;44m")?;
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
