use std::io;
use std::io::Write;

use crossterm::SynchronizedUpdate;
use crossterm::cursor::Hide;
use crossterm::cursor::MoveTo;
use crossterm::cursor::Show;
use crossterm::queue;
use crossterm::terminal::Clear;
use crossterm::terminal::ClearType;

use crate::help::HelpView;
use crate::images::ImageStore;
use crate::images::write_delete_all;
use crate::images::write_delete_placements;
use crate::images::write_free_image;
use crate::layout::BreakHighlight;
use crate::layout::DetailsRow;
use crate::layout::Glyph;
use crate::layout::Page;
use crate::palette::PaletteView;
use crate::spell::SpellMenuView;
use crate::style::AnsiColor;
use crate::style::CURLY_SPELL_EFFECTS;
use crate::style::Effects;
use crate::style::MATCH_STYLE;
use crate::style::Reset;
use crate::style::SELECTION_STYLE;
use crate::style::Size;
use crate::style::Style;

mod bars;
mod help;
mod kitty;
mod palette;
mod screen;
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
use kitty::unscaled_osc66_excluding;
pub(crate) use screen::Line;
pub(crate) use screen::Screen;
pub(crate) use screen::Span;
use screen::flush_screen;
pub(crate) use screen::grapheme_cell_width;
pub(crate) use screen::text_cell_width;

#[derive(Clone, Copy, Default)]
pub struct DrawOptions<'a> {
    pub kitty_graphics: bool,
    pub clear_kitty_graphics: bool,
    pub curly_underlines: bool,
    pub spell_menu: Option<&'a SpellMenuView>,
    pub palette: Option<&'a PaletteView>,
}

#[allow(clippy::too_many_arguments)]
pub fn draw_with_options(
    screen: &mut Screen,
    size: Size,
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
            screen, out, size, page, top, height, footer, bar, options, images,
        )
    })?
}

pub fn draw_help(
    screen: &mut Screen,
    size: Size,
    view: &HelpView,
    kitty_graphics: bool,
    clear_kitty_graphics: bool,
    images: Option<&mut ImageStore>,
) -> io::Result<()> {
    io::stdout().sync_update(|out| {
        draw_help_frame(
            screen,
            out,
            size,
            view,
            kitty_graphics,
            clear_kitty_graphics,
            images,
        )
    })?
}

fn prepare_frame(
    out: &mut impl Write,
    size: Size,
    min_clear_rows: u16,
    kitty_graphics: bool,
    clear_kitty_graphics: bool,
    images: Option<&mut ImageStore>,
) -> io::Result<()> {
    queue!(out, Hide)?;
    if kitty_graphics {
        let clear_rows = size.height.max(min_clear_rows);
        if let Some(store) = images {
            for id in store.take_pending_deletes() {
                write_free_image(out, id)?;
            }
        }
        write_delete_placements(out)?;
        // Clear line-by-line (CSI 2K) instead of CSI 2J because Kitty's
        // ED(2) handler frees stored image data in terminal memory.
        clear_screen_preserving_images(out, clear_rows)?;
    } else {
        if clear_kitty_graphics {
            write_delete_all(out)?;
        }
        // Discard the previous frame, including multi-cell OSC glyphs.
        write!(out, "{Reset}")?;
        queue!(out, Clear(ClearType::All))?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_help_frame(
    screen: &mut Screen,
    out: &mut impl Write,
    size: Size,
    view: &HelpView,
    kitty_graphics: bool,
    clear_kitty_graphics: bool,
    images: Option<&mut ImageStore>,
) -> io::Result<()> {
    prepare_frame(
        out,
        size,
        size.height,
        kitty_graphics,
        clear_kitty_graphics,
        images,
    )?;
    screen.resize_and_clear(size.width, size.height);
    help::draw_help_pane(screen, view);
    flush_screen(screen, out)?;
    out.flush()
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_frame(
    out: &mut impl Write,
    size: Size,
    page: &Page,
    top: usize,
    height: u16,
    footer: Footer<'_>,
    bar: &TabBar,
    kitty_graphics: bool,
    images: Option<&mut ImageStore>,
) -> io::Result<()> {
    let mut screen = Screen::new(0, 0);
    draw_frame_with_options(
        &mut screen,
        out,
        size,
        page,
        top,
        height,
        footer,
        bar,
        DrawOptions {
            kitty_graphics,
            ..DrawOptions::default()
        },
        images,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_frame_with_options(
    screen: &mut Screen,
    out: &mut impl Write,
    size: Size,
    page: &Page,
    top: usize,
    height: u16,
    footer: Footer<'_>,
    bar: &TabBar,
    options: DrawOptions<'_>,
    mut images: Option<&mut ImageStore>,
) -> io::Result<()> {
    let min_clear_rows = bar
        .height()
        .saturating_add(height)
        .saturating_add(footer.height());
    prepare_frame(
        out,
        size,
        min_clear_rows,
        options.kitty_graphics,
        options.clear_kitty_graphics,
        images.as_deref_mut(),
    )?;
    screen.resize_and_clear(size.width, size.height);
    paint_body(
        screen,
        page,
        top,
        height,
        &footer,
        bar,
        options.curly_underlines,
    );
    if let Some(menu) = options.spell_menu {
        spell::draw_spell_menu(screen, menu);
    }
    let palette_cursor = options
        .palette
        .and_then(|view| palette::draw_palette(screen, view));
    flush_screen(screen, out)?;
    let excluded = options
        .palette
        .map(|p| p.rect)
        .or_else(|| options.spell_menu.map(|m| m.rect));
    let mut cursor = None;
    for (index, y, row) in page.visible(top, height) {
        let y = y + bar.height();
        if row.scale > 1 {
            scaled_excluding(out, row, y, options.curly_underlines, excluded)?;
        } else if y < size.height {
            unscaled_osc66_excluding(out, row, y, size.width, options.curly_underlines, excluded)?;
        }
        if page.contains_cursor && page.caret.0 == index {
            cursor = Some((page.caret.1, y));
        }
    }
    if options.kitty_graphics
        && let Some(store) = images
    {
        let placements =
            collect_kitty_placements_excluding(page, top, height, bar.height(), excluded);
        emit_kitty_placements(out, &placements, store)?;
    }
    let bottom = size.height.checked_sub(1);
    match footer {
        Footer::Find(find) => {
            let row = if find.replace_line.is_some() && !find.cursor_on_replace && size.height >= 2
            {
                Some(size.height - 2)
            } else {
                bottom
            };
            cursor = find.cursor_x.zip(row);
        }
        Footer::Save(save) => cursor = save.cursor_x.zip(bottom),
        Footer::Status(_) => {}
    }
    if options.palette.is_some() {
        if let Some((x, y)) = palette_cursor {
            queue!(out, MoveTo(x, y), Show)?;
        }
    } else if options.spell_menu.is_none()
        && let Some((x, y)) = cursor
    {
        queue!(out, MoveTo(x, y), Show)?;
    }
    out.flush()
}

pub(super) fn glyph_style(
    glyph: &Glyph<'_>,
    curly_underlines: bool,
    force_bold: bool,
    include_foreground: bool,
) -> Style {
    let mut effects = glyph.modifiers;
    if force_bold {
        effects = effects.insert(Effects::BOLD);
    }
    if glyph.selected || glyph.matched {
        effects = effects.remove(Effects::INVERT);
    }
    let mut style = Style::new().effects(effects);
    if glyph.selected {
        style = style
            .fg_color(SELECTION_STYLE.get_fg_color())
            .bg_color(SELECTION_STYLE.get_bg_color());
    } else if glyph.matched {
        style = style
            .fg_color(MATCH_STYLE.get_fg_color())
            .bg_color(MATCH_STYLE.get_bg_color());
    } else if include_foreground {
        style = style.fg_color(glyph.foreground);
    }
    if glyph.misspelled {
        let spell_effects = if curly_underlines {
            CURLY_SPELL_EFFECTS
        } else {
            Effects::UNDERLINE
        };
        style = style
            .effects(style.get_effects() | spell_effects)
            .underline_color(Some(AnsiColor::Red.into()));
    }
    style
}

#[cfg(test)]
pub(crate) fn body(
    screen: &mut Screen,
    page: &Page,
    top: usize,
    height: u16,
    footer: &Footer<'_>,
    bar: &TabBar,
) {
    paint_body(screen, page, top, height, footer, bar, false);
}

fn paint_body(
    screen: &mut Screen,
    page: &Page,
    top: usize,
    height: u16,
    footer: &Footer<'_>,
    bar: &TabBar,
    curly_underlines: bool,
) {
    let area_width = screen.width();
    let area_height = screen.height();
    if bar.height() > 0 && area_height > 0 {
        screen.set_line(0, 0, &bar.line, area_width);
    }
    if let Some(x) = bar.right_arrow
        && x < area_width
        && area_height > 0
    {
        screen.set_string(x, 0, ">", Style::new().bold());
    }
    for (_, y, row) in page.visible(top, height) {
        let y = y + bar.height();
        if let Some((x, kind)) = row.break_highlight
            && x < area_width
            && y < area_height
        {
            let bg = match kind {
                BreakHighlight::Selected => AnsiColor::Blue,
                BreakHighlight::Matched => AnsiColor::Yellow,
            };
            screen.set_string(x, y, " ", Style::new().bg_color(Some(bg.into())));
        }
        if row.scale > 1 || y >= area_height {
            continue;
        }
        if let Some(block) = &row.block_image {
            draw_block_image_row(screen, area_width, y, row.x, block);
            continue;
        }
        if let Some(details) = &row.details_row {
            draw_details_row(screen, area_width, y, row.x, row.width, details);
            continue;
        }
        for glyph in &row.glyphs {
            if glyph.text.is_empty() || glyph.explicit_width.is_some() || glyph.script.is_some() {
                continue;
            }
            if glyph.x < area_width {
                let style = glyph_style(glyph, curly_underlines, false, true);
                screen.set_string(glyph.x, y, glyph.text, style);
            }
        }
        for inline in &row.inline_images {
            if inline.x >= area_width {
                continue;
            }
            let avail = area_width.saturating_sub(inline.x);
            let style = image_label_style(inline.kind, inline.selected, inline.matched);
            if let Some(label) = &inline.label {
                screen.set_stringn(
                    inline.x,
                    y,
                    label,
                    usize::from(inline.cols.min(avail)),
                    style,
                );
            } else if inline.selected || inline.matched {
                let vis = inline.cols.min(avail);
                let marker_style = Style::new()
                    .fg_color(Some(
                        if inline.selected {
                            AnsiColor::Blue
                        } else {
                            AnsiColor::Yellow
                        }
                        .into(),
                    ))
                    .bold();
                if vis >= 1 {
                    screen.set_string(inline.x, y, "▌", marker_style);
                }
                if vis >= 2 {
                    screen.set_string(inline.x + vis - 1, y, "▐", marker_style);
                }
            }
        }
    }
    let Some(bottom_y) = area_height.checked_sub(1) else {
        return;
    };
    match footer {
        Footer::Status(status) => {
            let safe: String = status.chars().filter(|c| !c.is_control()).collect();
            let style = Style::new().invert();
            screen.fill_row(bottom_y, style);
            screen.set_stringn(0, bottom_y, &safe, usize::from(area_width), style);
        }
        Footer::Find(find) => {
            if let Some(replace_line) = &find.replace_line {
                if area_height >= 2 {
                    screen.set_line(0, area_height - 2, &find.line, area_width);
                    screen.set_line(0, bottom_y, replace_line, area_width);
                } else if find.cursor_on_replace {
                    screen.set_line(0, bottom_y, replace_line, area_width);
                } else {
                    screen.set_line(0, bottom_y, &find.line, area_width);
                }
            } else {
                screen.set_line(0, bottom_y, &find.line, area_width);
            }
        }
        Footer::Save(save) => {
            screen.set_line(0, bottom_y, &save.line, area_width);
        }
    }
}

fn draw_details_row(
    screen: &mut Screen,
    width: u16,
    y: u16,
    x: u16,
    row_width: u16,
    details: &DetailsRow,
) {
    let avail = width.saturating_sub(x).min(row_width);
    if avail == 0 {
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
                let s = SELECTION_STYLE.bold();
                (s, s)
            } else if *matched {
                let s = MATCH_STYLE.bold();
                (s, s)
            } else {
                (AnsiColor::Cyan.on_default().bold(), Style::new().bold())
            };
            screen.set_stringn(x, y, twisty, usize::from(avail), twisty_style);
            if avail > 2 && !text.is_empty() {
                screen.set_stringn(x + 2, y, text, usize::from(avail - 2), text_style);
            }
        }
        DetailsRow::Footer {
            selected, matched, ..
        } => {
            let style = if *selected {
                SELECTION_STYLE
            } else if *matched {
                MATCH_STYLE
            } else {
                Style::new().dimmed()
            };
            screen.set_stringn(x, y, "└───", usize::from(avail), style);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Screen;
    use super::scaled;
    use crate::layout::test_selected_layout as selected_layout;
    use crate::selection::Selection;
    use crate::style::AnsiColor;
    use crate::style::Effects;
    use crate::style::SELECTION_STYLE;

    #[test]
    fn fenced_code_uses_terminal_colors_and_selection_takes_priority() {
        let text = "```Rust example\nlet x = \"hi\"; // note\n```\nlet";
        let selection = Selection {
            anchor: text.find("hi").unwrap(),
            cursor: text.find("hi").unwrap() + 1,
            ..Selection::default()
        };
        let page = selected_layout(text, selection, 32, 5, true);
        let mut screen = Screen::new(32, 6);
        crate::render::body(
            &mut screen,
            &page,
            0,
            5,
            &crate::render::Footer::Status(""),
            &Default::default(),
        );
        assert_eq!(screen[(3, 0)].style.get_fg_color(), None);
        assert_eq!(
            screen[(0, 1)].style.get_fg_color(),
            Some(AnsiColor::Magenta.into())
        );
        assert_eq!(
            screen[(9, 1)].style.get_fg_color(),
            Some(AnsiColor::BrightWhite.into())
        );
        assert_eq!(
            screen[(9, 1)].style.get_bg_color(),
            Some(AnsiColor::Blue.into())
        );
        assert_eq!(
            screen[(10, 1)].style.get_fg_color(),
            Some(AnsiColor::Green.into())
        );
        assert_eq!(
            screen[(17, 1)].style.get_fg_color(),
            Some(AnsiColor::BrightBlack.into())
        );
        assert_eq!(screen[(0, 2)].style.get_fg_color(), None);
        assert_eq!(screen[(0, 3)].style.get_fg_color(), None);
    }

    #[test]
    fn selection_highlights_inline_code_line_breaks_and_scaled_headings() {
        let source = "# Hi\n`x`\nend";
        let selection = Selection {
            cursor: 9,
            ..Selection::default()
        };
        let page = selected_layout(source, selection, 20, 5, true);
        let mut screen = Screen::new(20, 6);
        crate::render::body(
            &mut screen,
            &page,
            0,
            5,
            &crate::render::Footer::Status(""),
            &Default::default(),
        );
        assert_eq!(
            screen[(0, 3)].style.get_bg_color(),
            Some(AnsiColor::Blue.into())
        );
        assert!(!screen[(0, 3)].style.get_effects().contains(Effects::INVERT));
        assert_eq!(
            screen[(1, 3)].style.get_bg_color(),
            Some(AnsiColor::Blue.into())
        );
        assert_eq!(screen[(0, 4)].style.get_bg_color(), None);
        // Status bar fills the full footer row with inverted styling even when
        // the message is empty or shorter than the viewport width.
        assert!(screen[(0, 5)].style.get_effects().contains(Effects::INVERT));
        assert!(
            screen[(19, 5)]
                .style
                .get_effects()
                .contains(Effects::INVERT)
        );
        let mut out = Vec::new();
        scaled(&mut out, &page.rows[0], 0).unwrap();
        let rendered = String::from_utf8(out).unwrap();
        let expected_sel = SELECTION_STYLE.bold().render().to_string();
        assert!(rendered.contains(&expected_sel));
    }
}
