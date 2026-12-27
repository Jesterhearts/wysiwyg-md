use std::io;
use std::io::Write;

use crossterm::SynchronizedUpdate;
use crossterm::cursor::MoveTo;
use crossterm::cursor::Show;
use crossterm::queue;
use ratatui::DefaultTerminal;
use ratatui::Frame;
use ratatui::Terminal;
use ratatui::prelude::*;

use crate::help::HelpView;
use crate::images::ImageStore;
use crate::images::write_delete_placements;
use crate::images::write_free_image;
use crate::layout::BreakHighlight;
use crate::layout::DetailsRow;
use crate::layout::Page;
use crate::spell::SpellMenuView;

mod bars;
mod help;
mod kitty;
mod spell;

pub(crate) use bars::FindBar;
pub(crate) use bars::Footer;
pub(crate) use bars::SaveBar;
pub(crate) use bars::TabBar;
use kitty::clear_screen_preserving_images;
#[cfg(test)]
pub(crate) use kitty::collect_kitty_placements;
use kitty::collect_kitty_placements_excluding;
use kitty::draw_block_image_row;
pub(crate) use kitty::emit_kitty_placements;
use kitty::image_label_style;
#[cfg(test)]
pub(crate) use kitty::scaled;
use kitty::scaled_excluding;

#[derive(Clone, Copy, Default)]
pub struct DrawOptions<'a> {
    pub kitty_graphics: bool,
    pub curly_underlines: bool,
    pub spell_menu: Option<&'a SpellMenuView>,
}

#[allow(clippy::too_many_arguments)]
pub fn draw_with_options(
    terminal: &mut DefaultTerminal,
    page: &Page,
    top: usize,
    height: u16,
    footer: Footer<'_>,
    bar: &TabBar,
    options: DrawOptions<'_>,
    images: Option<&mut ImageStore>,
) -> io::Result<()> {
    io::stdout().sync_update(|out| {
        draw_frame_with_options(
            terminal, out, page, top, height, footer, bar, options, images,
        )
    })?
}

pub fn draw_help(
    terminal: &mut DefaultTerminal,
    view: &HelpView,
    height: u16,
    kitty_graphics: bool,
    images: Option<&mut ImageStore>,
) -> io::Result<()> {
    io::stdout()
        .sync_update(|out| draw_help_frame(terminal, out, view, height, kitty_graphics, images))?
}

fn prepare_frame<B: Backend>(
    terminal: &mut Terminal<B>,
    out: &mut impl Write,
    min_clear_rows: u16,
    kitty_graphics: bool,
    images: Option<&mut ImageStore>,
) -> io::Result<Rect>
where
    B::Error: Into<io::Error>,
{
    if kitty_graphics {
        let clear_rows = terminal
            .current_buffer_mut()
            .area
            .height
            .max(min_clear_rows);
        if let Some(store) = images {
            for id in store.take_pending_deletes() {
                write_free_image(out, id)?;
            }
        }
        write_delete_placements(out)?;
        // Clear line-by-line (CSI 2K) instead of CSI 2J because Kitty's
        // ED(2) handler frees stored image data in terminal memory.
        clear_screen_preserving_images(out, clear_rows)?;
        out.flush()?;
    } else {
        // Discard the previous frame, including multi-cell OSC glyphs that
        // Ratatui cannot track. Terminal::clear would query the cursor on
        // every keystroke, even on terminals that do not answer.
        terminal.backend_mut().clear().map_err(Into::into)?;
    }
    let prev_area = terminal.current_buffer_mut().area;
    terminal.swap_buffers();
    Ok(prev_area)
}

pub(crate) fn draw_help_frame<B: Backend>(
    terminal: &mut Terminal<B>,
    out: &mut impl Write,
    view: &HelpView,
    height: u16,
    kitty_graphics: bool,
    mut images: Option<&mut ImageStore>,
) -> io::Result<()>
where
    B::Error: Into<io::Error>,
{
    let prev_area = prepare_frame(terminal, out, height, kitty_graphics, images.as_deref_mut())?;
    terminal
        .draw(|frame| {
            help::draw_help_pane(frame, view);
        })
        .map_err(Into::into)?;
    let resized = terminal.current_buffer_mut().area != prev_area;
    if kitty_graphics
        && resized
        && let Some(store) = images
    {
        // Ratatui's fullscreen autoresize clears via CSI 2J, which frees
        // stored Kitty image data in terminal memory.
        store.invalidate_transmitted();
    }
    out.flush()
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_frame<B: Backend>(
    terminal: &mut Terminal<B>,
    out: &mut impl Write,
    page: &Page,
    top: usize,
    height: u16,
    footer: Footer<'_>,
    bar: &TabBar,
    kitty_graphics: bool,
    images: Option<&mut ImageStore>,
) -> io::Result<()>
where
    B::Error: Into<io::Error>,
{
    draw_frame_with_options(
        terminal,
        out,
        page,
        top,
        height,
        footer,
        bar,
        DrawOptions {
            kitty_graphics,
            curly_underlines: false,
            spell_menu: None,
        },
        images,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_frame_with_options<B: Backend>(
    terminal: &mut Terminal<B>,
    out: &mut impl Write,
    page: &Page,
    top: usize,
    height: u16,
    footer: Footer<'_>,
    bar: &TabBar,
    options: DrawOptions<'_>,
    mut images: Option<&mut ImageStore>,
) -> io::Result<()>
where
    B::Error: Into<io::Error>,
{
    let min_clear_rows = bar
        .height()
        .saturating_add(height)
        .saturating_add(footer.height());
    let prev_area = prepare_frame(
        terminal,
        out,
        min_clear_rows,
        options.kitty_graphics,
        images.as_deref_mut(),
    )?;
    let mut area_width = 0u16;
    let mut area_height = 0u16;
    terminal
        .draw(|frame| {
            area_width = frame.area().width;
            area_height = frame.area().height;
            body(frame, page, top, height, &footer, bar);
            if let Some(menu) = options.spell_menu {
                spell::draw_spell_menu(frame, menu);
            }
        })
        .map_err(Into::into)?;
    let resized = terminal.current_buffer_mut().area != prev_area;
    let excluded = options.spell_menu.map(|m| m.rect);
    let mut cursor = None;
    for (index, y, row) in page.visible(top, height) {
        let y = y + bar.height();
        if row.scale > 1 {
            scaled_excluding(out, row, y, excluded)?;
        }
        if page.contains_cursor && page.caret.0 == index {
            cursor = Some((page.caret.1, y));
        }
    }
    if options.curly_underlines {
        spell::emit_curly_underlines(out, page, top, height, bar.height(), area_width, excluded)?;
    }
    if options.kitty_graphics
        && let Some(store) = images
    {
        if resized {
            // Ratatui's fullscreen autoresize clears via CSI 2J, which frees
            // stored Kitty image data in terminal memory.
            store.invalidate_transmitted();
        }
        let placements =
            collect_kitty_placements_excluding(page, top, height, bar.height(), excluded);
        emit_kitty_placements(out, &placements, store)?;
    }
    let bottom = area_height.checked_sub(1);
    match footer {
        Footer::Find(find) => {
            let row = if find.replace_line.is_some() && !find.cursor_on_replace && area_height >= 2
            {
                Some(area_height - 2)
            } else {
                bottom
            };
            cursor = find.cursor_x.zip(row);
        }
        Footer::Save(save) => cursor = save.cursor_x.zip(bottom),
        Footer::Status(_) => {}
    }
    if options.spell_menu.is_none()
        && let Some((x, y)) = cursor
    {
        queue!(out, MoveTo(x, y), Show)?;
    }
    out.flush()
}

pub(crate) fn body(
    frame: &mut Frame,
    page: &Page,
    top: usize,
    height: u16,
    footer: &Footer<'_>,
    bar: &TabBar,
) {
    let area = frame.area();
    frame.render_widget(&bar.line, area.rows().next().unwrap_or_default());
    if let Some(x) = bar.right_arrow
        && x < area.width
        && area.height > 0
    {
        frame.render_widget(Span::raw(">").bold(), Rect::new(x, 0, 1, 1));
    }
    for (_, y, row) in page.visible(top, height) {
        let y = y + bar.height();
        if let Some((x, kind)) = row.break_highlight
            && x < area.width
            && y < area.height
        {
            let bg = match kind {
                BreakHighlight::Selected => Color::Blue,
                BreakHighlight::Matched => Color::Yellow,
            };
            frame
                .buffer_mut()
                .set_string(x, y, " ", Style::new().bg(bg));
        }
        if row.scale > 1 || y >= area.height {
            continue;
        }
        if let Some(block) = &row.block_image {
            draw_block_image_row(frame, area.width, y, block);
            continue;
        }
        if let Some(details) = &row.details_row {
            draw_details_row(frame, area.width, y, details);
            continue;
        }
        for glyph in &row.glyphs {
            if glyph.text.is_empty() {
                continue;
            }
            if glyph.x < area.width {
                let mut style = Style::new()
                    .fg(glyph.foreground)
                    .add_modifier(glyph.modifiers);
                if glyph.selected {
                    style = style.remove_modifier(Modifier::REVERSED).white().on_blue();
                } else if glyph.matched {
                    style = style
                        .remove_modifier(Modifier::REVERSED)
                        .black()
                        .on_yellow();
                }
                if glyph.misspelled {
                    style = style
                        .add_modifier(Modifier::UNDERLINED)
                        .underline_color(Color::Red);
                }
                frame.buffer_mut().set_string(glyph.x, y, glyph.text, style);
            }
        }
        for inline in &row.inline_images {
            if inline.x >= area.width {
                continue;
            }
            let avail = area.width.saturating_sub(inline.x);
            let style = image_label_style(inline.kind, inline.selected, inline.matched);
            if let Some(label) = &inline.label {
                frame.buffer_mut().set_stringn(
                    inline.x,
                    y,
                    label,
                    usize::from(inline.cols.min(avail)),
                    style,
                );
            } else if inline.selected || inline.matched {
                let vis = inline.cols.min(avail);
                let marker_style = Style::new()
                    .fg(if inline.selected {
                        Color::Blue
                    } else {
                        Color::Yellow
                    })
                    .add_modifier(Modifier::BOLD);
                if vis >= 1 {
                    frame
                        .buffer_mut()
                        .set_string(inline.x, y, "▌", marker_style);
                }
                if vis >= 2 {
                    frame
                        .buffer_mut()
                        .set_string(inline.x + vis - 1, y, "▐", marker_style);
                }
            }
        }
    }
    let bottom = area.rows().next_back().unwrap_or_default();
    match footer {
        Footer::Status(status) => {
            let safe: String = status.chars().filter(|c| !c.is_control()).collect();
            frame.render_widget(Line::from(safe).reversed(), bottom);
        }
        Footer::Find(find) => {
            if let Some(replace_line) = &find.replace_line {
                if area.height >= 2 {
                    let top_row = Rect::new(area.x, area.y + area.height - 2, area.width, 1);
                    frame.render_widget(&find.line, top_row);
                    frame.render_widget(replace_line, bottom);
                } else if find.cursor_on_replace {
                    frame.render_widget(replace_line, bottom);
                } else {
                    frame.render_widget(&find.line, bottom);
                }
            } else {
                frame.render_widget(&find.line, bottom);
            }
        }
        Footer::Save(save) => {
            frame.render_widget(&save.line, bottom);
        }
    }
}

fn draw_details_row(
    frame: &mut Frame,
    width: u16,
    y: u16,
    details: &DetailsRow,
) {
    if width == 0 {
        return;
    }
    match details {
        DetailsRow::Header {
            open,
            text,
            selected,
            matched,
            ..
        } => {
            let twisty = if *open { "\u{25BE} " } else { "\u{25B8} " };
            let (twisty_style, text_style) = if *selected {
                let s = Style::new().white().on_blue().add_modifier(Modifier::BOLD);
                (s, s)
            } else if *matched {
                let s = Style::new()
                    .black()
                    .on_yellow()
                    .add_modifier(Modifier::BOLD);
                (s, s)
            } else {
                (
                    Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD),
                    Style::new().add_modifier(Modifier::BOLD),
                )
            };
            frame
                .buffer_mut()
                .set_stringn(0, y, twisty, usize::from(width), twisty_style);
            if width > 2 && !text.is_empty() {
                frame
                    .buffer_mut()
                    .set_stringn(2, y, text, usize::from(width - 2), text_style);
            }
        }
        DetailsRow::Footer {
            selected, matched, ..
        } => {
            let style = if *selected {
                Style::new().white().on_blue()
            } else if *matched {
                Style::new().black().on_yellow()
            } else {
                Style::new().add_modifier(Modifier::DIM)
            };
            frame
                .buffer_mut()
                .set_stringn(0, y, "└───", usize::from(width), style);
        }
    }
}

#[cfg(test)]
mod tests {
    use ratatui::style::Modifier;

    use super::scaled;
    use crate::layout::test_selected_layout as selected_layout;
    use crate::selection::Selection;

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
            .draw(|frame| {
                crate::render::body(
                    frame,
                    &page,
                    0,
                    5,
                    &crate::render::Footer::Status(""),
                    &Default::default(),
                )
            })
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
            .draw(|frame| {
                crate::render::body(
                    frame,
                    &page,
                    0,
                    5,
                    &crate::render::Footer::Status(""),
                    &Default::default(),
                )
            })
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
}
