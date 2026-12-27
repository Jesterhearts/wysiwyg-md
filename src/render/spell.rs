use std::io;
use std::io::Write;

use crossterm::cursor::MoveTo;
use crossterm::queue;
use crossterm::style::Attribute;
use crossterm::style::SetAttribute;
use ratatui::Frame;
use ratatui::style::Color;
use ratatui::style::Modifier;
use ratatui::style::Style;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::layout::Page;
use crate::spell::MenuRect;
use crate::spell::SpellMenuRow;
use crate::spell::SpellMenuView;

/// Standard underline followed by curly underline (`SGR 4:3`) and red
/// underline color (`SGR 58:5:1`). Terminals that support extended underline
/// subparameters render a red curly underline; older terminals ignore colon
/// subparameters and keep a standard underline.
pub(crate) const CURLY_RED_UNDERLINE: &str = "\x1b[4m\x1b[4:3m\x1b[58:5:1m";
pub(crate) const RESET_UNDERLINE_COLOR: &str = "\x1b[59m";

pub(crate) fn draw_spell_menu(
    frame: &mut Frame,
    menu: &SpellMenuView,
) {
    let area = frame.area();
    let rect = menu.rect;
    if rect.width < 4 || rect.height < 3 || rect.x >= area.width || rect.y >= area.height {
        return;
    }
    let width = rect.width.min(area.width.saturating_sub(rect.x));
    let height = rect.height.min(area.height.saturating_sub(rect.y));
    if width < 4 || height < 3 {
        return;
    }

    let inner_width = usize::from(width - 2);
    let label_budget = inner_width.saturating_sub(2);
    let border_style = Style::new().fg(Color::Cyan).bg(Color::Reset);
    let base_style = Style::new().fg(Color::Reset).bg(Color::Reset);
    let selected_style = Style::new()
        .fg(Color::Reset)
        .bg(Color::Reset)
        .add_modifier(Modifier::REVERSED | Modifier::BOLD);
    let empty_style = Style::new()
        .fg(Color::Reset)
        .bg(Color::Reset)
        .add_modifier(Modifier::DIM | Modifier::ITALIC);

    let buf = frame.buffer_mut();
    clear_popup_region(buf, rect.x, rect.y, width, height, area.width);
    let top_border = if menu.scroll > 0 && inner_width >= 2 {
        format!("┌{}▲┐", "─".repeat(inner_width - 1))
    } else {
        format!("┌{}┐", "─".repeat(inner_width))
    };
    buf.set_stringn(
        rect.x,
        rect.y,
        &top_border,
        usize::from(width),
        border_style,
    );

    let visible_rows = usize::from(height - 2);
    for (idx, row) in menu.rows.iter().take(visible_rows).enumerate() {
        let y = rect.y + 1 + idx as u16;
        match row {
            SpellMenuRow::Separator => {
                let line = format!("├{}┤", "─".repeat(inner_width));
                buf.set_stringn(rect.x, y, &line, usize::from(width), border_style);
            }
            SpellMenuRow::Empty(label) => {
                let content = pad_label(label, label_budget);
                buf.set_string(rect.x, y, "│", border_style);
                buf.set_stringn(rect.x + 1, y, &content, inner_width, empty_style);
                buf.set_string(rect.x + width - 1, y, "│", border_style);
            }
            SpellMenuRow::Item { label, .. } => {
                let content = pad_label(label, label_budget);
                let style = if idx == menu.selected_row {
                    selected_style
                } else {
                    base_style
                };
                buf.set_string(rect.x, y, "│", border_style);
                buf.set_stringn(rect.x + 1, y, &content, inner_width, style);
                buf.set_string(rect.x + width - 1, y, "│", border_style);
            }
        }
    }

    let bottom_y = rect.y + height - 1;
    let has_more_below = menu.scroll.saturating_add(visible_rows) < menu.total_rows;
    let bottom_border = if has_more_below && inner_width >= 2 {
        format!("└{}▼┘", "─".repeat(inner_width - 1))
    } else {
        format!("└{}┘", "─".repeat(inner_width))
    };
    buf.set_stringn(
        rect.x,
        bottom_y,
        &bottom_border,
        usize::from(width),
        border_style,
    );
}

fn clear_popup_region(
    buf: &mut ratatui::buffer::Buffer,
    rect_x: u16,
    rect_y: u16,
    width: u16,
    height: u16,
    area_width: u16,
) {
    let rect_right = rect_x.saturating_add(width);
    for y in rect_y..rect_y.saturating_add(height) {
        // Clear any wide glyph starting left of the popup whose trailing cells
        // cross into `rect_x`, otherwise Ratatui skips the popup's left border.
        if rect_x > 0 {
            let scan_start = rect_x.saturating_sub(7);
            for px in (scan_start..rect_x).rev() {
                let sym_w = buf[(px, y)].symbol().width() as u16;
                if sym_w > 1 && px.saturating_add(sym_w) > rect_x {
                    for cx in px..rect_x {
                        buf[(cx, y)].reset();
                    }
                    break;
                }
            }
        }
        // Clear any trailing cells of a wide glyph that started inside the
        // popup and extended past `rect_right`.
        if rect_right < area_width {
            let scan_start = rect_right.saturating_sub(7).max(rect_x);
            for px in (scan_start..rect_right).rev() {
                let sym_w = buf[(px, y)].symbol().width() as u16;
                let end = px.saturating_add(sym_w).min(area_width);
                if sym_w > 1 && end > rect_right {
                    for cx in rect_right..end {
                        buf[(cx, y)].reset();
                    }
                    break;
                }
            }
        }
        // Reset every cell inside the popup rectangle so underlying document
        // modifiers, underline colors, and backgrounds cannot bleed through.
        for x in rect_x..rect_right {
            buf[(x, y)].reset();
        }
    }
}

fn pad_label(
    label: &str,
    budget: usize,
) -> String {
    let mut clipped = String::new();
    let mut used = 0usize;
    for g in label.graphemes(true) {
        let w = g.width();
        if used + w > budget {
            break;
        }
        clipped.push_str(g);
        used += w;
    }
    let trailing = budget.saturating_sub(used);
    format!(" {clipped}{} ", " ".repeat(trailing))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn emit_curly_underlines(
    out: &mut impl Write,
    page: &Page,
    top: usize,
    height: u16,
    y_offset: u16,
    width: u16,
    excluded: Option<MenuRect>,
) -> io::Result<()> {
    let mut emitted = false;
    let mut previous = None;
    for (_, row_y, row) in page.visible(top, height) {
        if row.scale > 1 || row.block_image.is_some() || row.details_row.is_some() {
            continue;
        }
        let y = row_y.saturating_add(y_offset);
        for glyph in &row.glyphs {
            if !glyph.misspelled || glyph.text.is_empty() || glyph.x >= width {
                continue;
            }
            let glyph_width = (glyph.text.width() as u16).max(1);
            if excluded.is_some_and(|rect| rect.intersects(glyph.x, y, glyph_width, 1)) {
                continue;
            }
            let style = (
                glyph.foreground,
                glyph.modifiers,
                glyph.selected,
                glyph.matched,
            );
            if previous != Some(style) {
                queue!(out, SetAttribute(Attribute::Reset))?;
                for (flag, attribute) in [
                    (Modifier::BOLD, Attribute::Bold),
                    (Modifier::DIM, Attribute::Dim),
                    (Modifier::ITALIC, Attribute::Italic),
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
                } else {
                    write_ansi_fg(out, glyph.foreground)?;
                }
                write!(out, "{CURLY_RED_UNDERLINE}")?;
                previous = Some(style);
            }
            queue!(out, MoveTo(glyph.x, y))?;
            write!(out, "{}", glyph.text)?;
            emitted = true;
        }
    }
    if emitted {
        write!(out, "{RESET_UNDERLINE_COLOR}")?;
        queue!(out, SetAttribute(Attribute::Reset))?;
    }
    Ok(())
}

fn write_ansi_fg(
    out: &mut impl Write,
    color: Color,
) -> io::Result<()> {
    let code = match color {
        Color::Reset => return Ok(()),
        Color::Black => "30",
        Color::Red => "31",
        Color::Green => "32",
        Color::Yellow => "33",
        Color::Blue => "34",
        Color::Magenta => "35",
        Color::Cyan => "36",
        Color::Gray => "37",
        Color::DarkGray => "90",
        Color::LightRed => "91",
        Color::LightGreen => "92",
        Color::LightYellow => "93",
        Color::LightBlue => "94",
        Color::LightMagenta => "95",
        Color::LightCyan => "96",
        Color::White => "97",
        Color::Indexed(n) => return write!(out, "\x1b[38;5;{n}m"),
        Color::Rgb(r, g, b) => return write!(out, "\x1b[38;2;{r};{g};{b}m"),
    };
    write!(out, "\x1b[{code}m")
}

#[cfg(test)]
mod tests {
    use ratatui::Terminal;
    use ratatui::backend::CrosstermBackend;
    use ratatui::backend::TestBackend;
    use ratatui::style::Color;
    use ratatui::style::Modifier;

    use super::CURLY_RED_UNDERLINE;
    use super::RESET_UNDERLINE_COLOR;
    use crate::layout::View;
    use crate::markdown;
    use crate::render::DrawOptions;
    use crate::render::Footer;
    use crate::render::TabBar;
    use crate::render::draw_frame_with_options;
    use crate::selection::Selection;
    use crate::spell::SpellChecker;
    use crate::spell::SpellMenu;

    #[test]
    fn misspelled_words_render_red_underline_curly_escapes_and_popup_menu() {
        let text = "# Helo\nwrld ok";
        let mut syntax = markdown::SyntaxCache::default();
        let preview = markdown::Preview::new(text, &mut syntax);
        let rope = crop::Rope::from(text);
        let view = View {
            width: 50,
            height: 12,
            kitty: true,
        };
        let window = view.window(&rope, &preview, text.len());
        let mut checker = SpellChecker::with_test_words(["hello", "world", "ok"], None);
        let page = view.page_with_state(
            &window,
            &preview,
            Selection::at(text.len()),
            Default::default(),
            None,
            None,
            Some(&mut checker),
        );

        // Verify Ratatui buffer marks misspelled cells with red underline and
        // leaves valid words untouched.
        let mut test_term = Terminal::new(TestBackend::new(50, 13)).unwrap();
        let bar = TabBar::default();
        test_term
            .draw(|frame| {
                crate::render::body(frame, &page, 0, 12, &Footer::Status(""), &bar);
            })
            .unwrap();
        let buf = test_term.backend().buffer();
        // Row 3 is "wrld ok" (rows 0..3 are scaled H1 "# Helo").
        assert!(buf[(0, 3)].modifier.contains(Modifier::UNDERLINED));
        assert_eq!(buf[(0, 3)].underline_color, Color::Red);
        assert!(!buf[(5, 3)].modifier.contains(Modifier::UNDERLINED));

        // Verify draw_frame_with_options emits curly red underlines for both
        // scaled headings and normal text, and draws the popup menu cleanly.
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
        let backend = CrosstermBackend::new(shared.clone());
        let mut wire_term = Terminal::with_options(
            backend,
            ratatui::TerminalOptions {
                viewport: ratatui::Viewport::Fixed(ratatui::layout::Rect::new(0, 0, 50, 13)),
            },
        )
        .unwrap();
        let mut menu = SpellMenu::default();
        menu.open(7..11, "wrld".into(), vec!["world".into()], (0, 3));
        let menu_view = menu.view(50, 13).unwrap();

        // Verify popup menu renders cleanly into the Ratatui buffer.
        test_term
            .draw(|frame| {
                crate::render::body(frame, &page, 0, 12, &Footer::Status(""), &bar);
                super::draw_spell_menu(frame, &menu_view);
            })
            .unwrap();
        let menu_buf = test_term.backend().buffer();
        let menu_row_text = |y: u16| -> String {
            (menu_view.rect.x..menu_view.rect.x + menu_view.rect.width)
                .map(|x| menu_buf[(x, y)].symbol())
                .collect()
        };
        assert!(menu_row_text(menu_view.rect.y).starts_with('┌'));
        assert!(menu_row_text(menu_view.rect.y + 1).contains("world"));
        assert!(
            menu_buf[(menu_view.rect.x + 1, menu_view.rect.y + 1)]
                .modifier
                .contains(Modifier::REVERSED)
        );
        assert!(menu_row_text(menu_view.rect.y + 2).starts_with('├'));
        assert!(menu_row_text(menu_view.rect.y + 3).contains("Add to dictionary"));
        assert!(menu_row_text(menu_view.rect.y + 4).contains("Ignore in session"));
        assert!(menu_row_text(menu_view.rect.y + 5).starts_with('└'));

        draw_frame_with_options(
            &mut wire_term,
            &mut shared,
            &page,
            0,
            12,
            Footer::Status(""),
            &bar,
            DrawOptions {
                kitty_graphics: false,
                curly_underlines: true,
                spell_menu: Some(&menu_view),
            },
            None,
        )
        .unwrap();
        let wire = String::from_utf8(std::mem::take(&mut *shared.0.lock().unwrap())).unwrap();
        assert!(wire.contains(CURLY_RED_UNDERLINE));
        assert!(wire.contains(RESET_UNDERLINE_COLOR));
        assert!(wire.contains("world"));
        assert!(wire.contains("dictionary"));
        assert!(wire.contains("session"));
    }

    #[test]
    fn scaled_heading_exclusion_uses_full_double_width_glyph_span() {
        let text = "# 界a\nbody";
        let mut syntax = markdown::SyntaxCache::default();
        let preview = markdown::Preview::new(text, &mut syntax);
        let rope = crop::Rope::from(text);
        let view = View {
            width: 40,
            height: 10,
            kitty: true,
        };
        let window = view.window(&rope, &preview, text.len());
        let page = view.page_with_state(
            &window,
            &preview,
            Selection::at(text.len()),
            Default::default(),
            None,
            None,
            None,
        );
        // Scale 3 H1: '界' occupies columns 0..6 (width 2 * scale 3), 'a'
        // occupies 6..9.
        let right_half_overlap = crate::spell::MenuRect {
            x: 4,
            y: 0,
            width: 4,
            height: 3,
        };
        let mut out = Vec::new();
        crate::render::kitty::scaled_excluding(
            &mut out,
            &page.rows[0],
            0,
            Some(right_half_overlap),
        )
        .unwrap();
        let escaped = String::from_utf8(out).unwrap();
        assert!(
            !escaped.contains('界'),
            "double-width scaled glyph overlapping popup on its right half must be excluded: \
             {escaped:?}"
        );

        let strictly_after = crate::spell::MenuRect {
            x: 6,
            y: 0,
            width: 4,
            height: 3,
        };
        let mut out_after = Vec::new();
        crate::render::kitty::scaled_excluding(
            &mut out_after,
            &page.rows[0],
            0,
            Some(strictly_after),
        )
        .unwrap();
        let escaped_after = String::from_utf8(out_after).unwrap();
        assert!(escaped_after.contains('界'));
        assert!(!escaped_after.contains(";a\x1b\\"));
    }

    #[test]
    fn popup_menu_resets_underlying_document_modifiers_and_underline_colors() {
        let text = "line0\n~~wrdx~~ `code` wrdx";
        let mut syntax = markdown::SyntaxCache::default();
        let preview = markdown::Preview::new(text, &mut syntax);
        let rope = crop::Rope::from(text);
        let view = View {
            width: 40,
            height: 10,
            kitty: false,
        };
        let window = view.window(&rope, &preview, 0);
        let mut checker = SpellChecker::with_test_words(["line", "word"], None);
        let page = view.page_with_state(
            &window,
            &preview,
            Selection::at(0),
            Default::default(),
            None,
            None,
            Some(&mut checker),
        );
        let mut menu = SpellMenu::default();
        // Anchor at (0, 0) so the menu covers row 1 (which contains
        // strikethrough misspelled "wrdx" and reversed inline code "`code`").
        menu.open(0..4, "wrdx".into(), vec!["word".into()], (0, 0));
        let menu_view = menu.view(40, 10).unwrap();
        let bar = TabBar::default();
        let mut term = Terminal::new(TestBackend::new(40, 11)).unwrap();
        term.draw(|frame| {
            crate::render::body(frame, &page, 0, 10, &Footer::Status(""), &bar);
            super::draw_spell_menu(frame, &menu_view);
        })
        .unwrap();
        let buf = term.backend().buffer();
        for y in menu_view.rect.y..menu_view.rect.y + menu_view.rect.height {
            for x in menu_view.rect.x..menu_view.rect.x + menu_view.rect.width {
                let cell = &buf[(x, y)];
                assert!(
                    !cell.modifier.contains(Modifier::UNDERLINED),
                    "cell ({x}, {y}) leaked UNDERLINED"
                );
                assert!(
                    !cell.modifier.contains(Modifier::CROSSED_OUT),
                    "cell ({x}, {y}) leaked CROSSED_OUT"
                );
                assert_ne!(
                    cell.underline_color,
                    Color::Red,
                    "cell ({x}, {y}) leaked red underline color"
                );
            }
        }
    }

    #[test]
    fn popup_menu_clears_wide_glyph_crossing_left_edge_so_border_renders() {
        let text = "top\n界a";
        let mut syntax = markdown::SyntaxCache::default();
        let preview = markdown::Preview::new(text, &mut syntax);
        let rope = crop::Rope::from(text);
        let view = View {
            width: 30,
            height: 8,
            kitty: false,
        };
        let window = view.window(&rope, &preview, 0);
        let page = view.page_with_state(
            &window,
            &preview,
            Selection::at(0),
            Default::default(),
            None,
            None,
            None,
        );
        let mut menu = SpellMenu::default();
        // Anchor at (1, 0) so the popup starts at x=1, y=1 -- right on the
        // trailing cell of double-width '界' at (0, 1).
        menu.open(0..3, "top".into(), vec!["tap".into()], (1, 0));
        let menu_view = menu.view(30, 8).unwrap();
        assert_eq!(menu_view.rect.x, 1);
        assert_eq!(menu_view.rect.y, 1);

        let bar = TabBar::default();
        let mut term = Terminal::new(TestBackend::new(30, 9)).unwrap();
        term.draw(|frame| {
            crate::render::body(frame, &page, 0, 8, &Footer::Status(""), &bar);
            super::draw_spell_menu(frame, &menu_view);
        })
        .unwrap();
        let buf = term.backend().buffer();
        assert_eq!(buf[(0, 1)].symbol(), " ");
        assert_eq!(buf[(1, 1)].symbol(), "┌");
    }
}
