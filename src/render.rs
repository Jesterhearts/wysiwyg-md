use std::io;
use std::io::Write;

use crate::cache::RecoveryDialogView;
use crate::context_menu::ContextMenuView;
use crate::help::HelpView;
use crate::images::ImageStore;
use crate::images::PlacementMode;
use crate::images::write_delete_all;
use crate::images::write_delete_placements;
use crate::images::write_free_image;
use crate::layout::BreakHighlight;
use crate::layout::DetailsRow;
use crate::layout::Glyph;
use crate::layout::Page;
use crate::merge::MergePreviewChrome;
use crate::merge::MergeView;
use crate::palette::PaletteView;
use crate::scrollbar::ScrollbarView;
use crate::sidebar::SidebarView;
use crate::style::CURLY_SPELL_EFFECTS;
use crate::style::Effects;
use crate::style::Reset;
use crate::style::Size;
use crate::style::Style;
use crate::terminal::write_clear_all;
use crate::terminal::write_hide_cursor;
use crate::terminal::write_move_to;
use crate::terminal::write_show_cursor;
use crate::terminal::write_sync_update;
use crate::theme::DEFAULT_THEME;
use crate::theme::Theme;
use crate::theme::ThemeColor;
use crate::theme::UNDERLINE_EFFECTS;
use crate::theme::has_underline_effect;

mod bars;
mod context_menu;
mod help;
mod kitty;
mod merge;
mod palette;
mod popup;
mod recovery;
mod screen;
mod scrollbar;
mod sidebar;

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

#[derive(Clone, Copy)]
pub struct DrawOptions<'a> {
    pub kitty_graphics: bool,
    pub clear_kitty_graphics: bool,
    pub curly_underlines: bool,
    pub placement_mode: PlacementMode,
    pub context_menu: Option<&'a ContextMenuView>,
    pub palette: Option<&'a PaletteView>,
    pub recovery: Option<&'a RecoveryDialogView>,
    pub sidebar: Option<&'a SidebarView>,
    pub scrollbar: Option<&'a ScrollbarView>,
    pub theme: &'a Theme,
}

impl Default for DrawOptions<'_> {
    fn default() -> Self {
        Self {
            kitty_graphics: false,
            clear_kitty_graphics: false,
            curly_underlines: false,
            placement_mode: PlacementMode::FitCells,
            context_menu: None,
            palette: None,
            recovery: None,
            sidebar: None,
            scrollbar: None,
            theme: &DEFAULT_THEME,
        }
    }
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
    write_sync_update(&mut io::stdout(), |out| {
        draw_frame_with_options(
            screen, out, size, page, top, height, footer, bar, options, images,
        )
    })
}

#[allow(clippy::too_many_arguments)]
pub fn draw_help(
    screen: &mut Screen,
    size: Size,
    view: &HelpView,
    kitty_graphics: bool,
    clear_kitty_graphics: bool,
    images: Option<&mut ImageStore>,
    theme: &Theme,
) -> io::Result<()> {
    write_sync_update(&mut io::stdout(), |out| {
        draw_help_frame(
            screen,
            out,
            size,
            view,
            kitty_graphics,
            clear_kitty_graphics,
            images,
            theme,
        )
    })
}

#[allow(clippy::too_many_arguments)]
pub fn draw_merge_diff(
    screen: &mut Screen,
    size: Size,
    view: &MergeView<'_>,
    context_menu: Option<&ContextMenuView>,
    kitty_graphics: bool,
    clear_kitty_graphics: bool,
    images: Option<&mut ImageStore>,
    theme: &Theme,
) -> io::Result<()> {
    write_sync_update(&mut io::stdout(), |out| {
        draw_merge_diff_frame(
            screen,
            out,
            size,
            view,
            context_menu,
            kitty_graphics,
            clear_kitty_graphics,
            images,
            theme,
        )
    })
}

#[allow(clippy::too_many_arguments)]
pub fn draw_merge_preview(
    screen: &mut Screen,
    size: Size,
    page: &Page,
    top: usize,
    height: u16,
    chrome: &MergePreviewChrome<'_>,
    options: DrawOptions<'_>,
    images: Option<&mut ImageStore>,
) -> io::Result<()> {
    write_sync_update(&mut io::stdout(), |out| {
        draw_merge_preview_frame(
            screen, out, size, page, top, height, chrome, options, images,
        )
    })
}

fn prepare_frame(
    out: &mut impl Write,
    size: Size,
    min_clear_rows: u16,
    kitty_graphics: bool,
    clear_kitty_graphics: bool,
    images: Option<&mut ImageStore>,
) -> io::Result<()> {
    write_hide_cursor(out)?;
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
        write_clear_all(out)?;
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
    theme: &Theme,
) -> io::Result<()> {
    prepare_frame(
        out,
        size,
        size.height,
        kitty_graphics,
        clear_kitty_graphics,
        images,
    )?;
    screen.resize_and_clear_with_style(size.width, size.height, theme.base_style());
    help::draw_help_pane(screen, view, theme);
    flush_screen(screen, out)?;
    out.flush()
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_merge_diff_frame(
    screen: &mut Screen,
    out: &mut impl Write,
    size: Size,
    view: &MergeView<'_>,
    context_menu: Option<&ContextMenuView>,
    kitty_graphics: bool,
    clear_kitty_graphics: bool,
    images: Option<&mut ImageStore>,
    theme: &Theme,
) -> io::Result<()> {
    prepare_frame(
        out,
        size,
        size.height,
        kitty_graphics,
        clear_kitty_graphics,
        images,
    )?;
    screen.resize_and_clear_with_style(size.width, size.height, theme.base_style());
    merge::draw_merge_pane(screen, view, theme);
    if let Some(menu) = context_menu {
        context_menu::draw_context_menu(screen, menu, theme);
    }
    flush_screen(screen, out)?;
    out.flush()
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_merge_preview_frame(
    screen: &mut Screen,
    out: &mut impl Write,
    size: Size,
    page: &Page,
    top: usize,
    height: u16,
    chrome: &MergePreviewChrome<'_>,
    options: DrawOptions<'_>,
    mut images: Option<&mut ImageStore>,
) -> io::Result<()> {
    let header_rows: u16 = if size.height >= 2 { 1 } else { 0 };
    let footer_rows: u16 = if size.height >= 1 { 1 } else { 0 };
    let min_clear_rows = header_rows
        .saturating_add(height)
        .saturating_add(footer_rows);
    let theme = options.theme;
    prepare_frame(
        out,
        size,
        min_clear_rows,
        options.kitty_graphics,
        options.clear_kitty_graphics,
        images.as_deref_mut(),
    )?;
    screen.resize_and_clear_with_style(size.width, size.height, theme.base_style());
    if header_rows > 0 && size.width > 0 {
        merge::draw_preview_header(screen, 0, size.width, chrome, theme);
    }
    let body_width = size
        .width
        .saturating_sub(options.scrollbar.map_or(0, |s| s.layout.width()));
    if height > 0 {
        paint_page_body(
            screen,
            page,
            top,
            height,
            header_rows,
            options.sidebar,
            options.scrollbar,
            options.curly_underlines,
            theme,
        );
    }
    if let Some(bottom_y) = size.height.checked_sub(1)
        && size.width > 0
    {
        merge::draw_preview_footer(screen, bottom_y, size.width, chrome, theme);
    }
    flush_screen(screen, out)?;
    if height > 0 {
        for (_, y, row) in page.visible(top, height) {
            let y = y + header_rows;
            if row.scale > 1 {
                scaled_excluding(
                    out,
                    row,
                    y,
                    body_width,
                    options.curly_underlines,
                    None,
                    theme,
                )?;
            } else if y < size.height {
                unscaled_osc66_excluding(
                    out,
                    row,
                    y,
                    body_width,
                    options.curly_underlines,
                    None,
                    theme,
                )?;
            }
        }
        if options.kitty_graphics
            && let Some(store) = images
        {
            let placements = collect_kitty_placements_excluding(
                page,
                top,
                height,
                header_rows,
                None,
                options.placement_mode,
            );
            emit_kitty_placements(out, &placements, store)?;
        }
    }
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
    let theme = options.theme;
    prepare_frame(
        out,
        size,
        min_clear_rows,
        options.kitty_graphics,
        options.clear_kitty_graphics,
        images.as_deref_mut(),
    )?;
    screen.resize_and_clear_with_style(size.width, size.height, theme.base_style());
    paint_body(
        screen,
        page,
        top,
        height,
        &footer,
        bar,
        options.sidebar,
        options.scrollbar,
        options.curly_underlines,
        theme,
    );
    if let Some(menu) = options.context_menu {
        context_menu::draw_context_menu(screen, menu, theme);
    }
    let palette_cursor = options
        .palette
        .and_then(|view| palette::draw_palette(screen, view, theme));
    if let Some(dialog) = options.recovery {
        recovery::draw_recovery_dialog(screen, dialog, theme);
    }
    flush_screen(screen, out)?;
    let body_width = size
        .width
        .saturating_sub(options.scrollbar.map_or(0, |s| s.layout.width()));
    let excluded = options
        .recovery
        .map(|d| d.rect)
        .or_else(|| options.palette.map(|p| p.rect))
        .or_else(|| options.context_menu.map(|m| m.rect));
    let mut cursor = None;
    for (index, y, row) in page.visible(top, height) {
        let y = y + bar.height();
        if row.scale > 1 {
            scaled_excluding(
                out,
                row,
                y,
                body_width,
                options.curly_underlines,
                excluded,
                theme,
            )?;
        } else if y < size.height {
            unscaled_osc66_excluding(
                out,
                row,
                y,
                body_width,
                options.curly_underlines,
                excluded,
                theme,
            )?;
        }
        if page.contains_cursor && page.caret.0 == index {
            cursor = Some((page.caret.1, y));
        }
    }
    if options.kitty_graphics
        && let Some(store) = images
    {
        let placements = collect_kitty_placements_excluding(
            page,
            top,
            height,
            bar.height(),
            excluded,
            options.placement_mode,
        );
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
    if options.recovery.is_some() {
        // Hide the editor cursor while the modal recovery dialog is active.
    } else if options.palette.is_some() {
        if let Some((x, y)) = palette_cursor {
            write_move_to(out, x, y)?;
            write_show_cursor(out)?;
        }
    } else if options.context_menu.is_none()
        && let Some((x, y)) = cursor
    {
        write_move_to(out, x, y)?;
        write_show_cursor(out)?;
    }
    out.flush()
}

/// Resolves the terminal style for a single laid-out glyph.
///
/// Authored Helix selection and search-match styles are layered directly over
/// the glyph without contrast or collision-avoidance rewrites (see module
/// policy in `crate::theme`).
pub(super) fn glyph_style(
    glyph: &Glyph<'_>,
    curly_underlines: bool,
    force_bold: bool,
    theme: &Theme,
) -> Style {
    let base = theme.base_style();
    let mut effects = glyph.modifiers;
    if force_bold {
        effects = effects.insert(Effects::BOLD);
    }
    let glyph_fg = glyph.foreground.resolve(base.get_fg_color());
    let glyph_bg = glyph.background.resolve(base.get_bg_color());
    let glyph_ul = glyph.underline_color.resolve(None);
    let overlay = if glyph.selected {
        Some(theme.ui.selection)
    } else if glyph.matched {
        Some(theme.ui.search_match)
    } else {
        None
    };
    let mut style = match overlay {
        Some(hl) => {
            let mut base_effects = if has_underline_effect(hl.effects) {
                effects.remove(UNDERLINE_EFFECTS)
            } else {
                effects
            };
            if hl.fg != ThemeColor::Inherit || hl.bg != ThemeColor::Inherit {
                base_effects = base_effects.remove(Effects::INVERT);
            }
            Style::new()
                .effects(base_effects | hl.effects)
                .fg_color(hl.fg.resolve(glyph_fg))
                .bg_color(hl.bg.resolve(glyph_bg))
                .underline_color(hl.underline_color.resolve(glyph_ul))
        }
        None => Style::new()
            .effects(effects)
            .fg_color(glyph_fg)
            .bg_color(glyph_bg)
            .underline_color(glyph_ul),
    };
    if glyph.misspelled {
        let spell_effects = if curly_underlines {
            CURLY_SPELL_EFFECTS
        } else {
            Effects::UNDERLINE
        };
        style = style
            .effects(style.get_effects().remove(UNDERLINE_EFFECTS) | spell_effects)
            .underline_color(theme.markdown.spell_underline.resolve(None));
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
    paint_body(
        screen,
        page,
        top,
        height,
        footer,
        bar,
        None,
        None,
        false,
        &DEFAULT_THEME,
    );
}

#[allow(clippy::too_many_arguments)]
fn paint_body(
    screen: &mut Screen,
    page: &Page,
    top: usize,
    height: u16,
    footer: &Footer<'_>,
    bar: &TabBar,
    sidebar_view: Option<&SidebarView>,
    scrollbar_view: Option<&ScrollbarView>,
    curly_underlines: bool,
    theme: &Theme,
) {
    let area_width = screen.width();
    let area_height = screen.height();
    let base = theme.base_style();
    if bar.height() > 0 && area_height > 0 {
        let tab_style = theme.tab_bar_style();
        if tab_style != base {
            screen.fill_row(0, tab_style);
        }
        screen.set_line(0, 0, &bar.line, area_width);
    }
    if let Some(x) = bar.right_arrow
        && x < area_width
        && area_height > 0
    {
        screen.set_string(x, 0, ">", theme.tab_bar_style().bold());
    }
    paint_page_body(
        screen,
        page,
        top,
        height,
        bar.height(),
        sidebar_view,
        scrollbar_view,
        curly_underlines,
        theme,
    );
    let Some(bottom_y) = area_height.checked_sub(1) else {
        return;
    };
    match footer {
        Footer::Status(status) => {
            let safe: String = status.chars().filter(|c| !c.is_control()).collect();
            let style = theme.status_bar_style();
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

#[allow(clippy::too_many_arguments)]
fn paint_page_body(
    screen: &mut Screen,
    page: &Page,
    top: usize,
    height: u16,
    top_offset: u16,
    sidebar_view: Option<&SidebarView>,
    scrollbar_view: Option<&ScrollbarView>,
    curly_underlines: bool,
    theme: &Theme,
) {
    let scrollbar_width = scrollbar_view.map_or(0, |s| s.layout.width());
    let area_width = screen.width().saturating_sub(scrollbar_width);
    let area_height = screen.height();
    let base = theme.base_style();
    if let Some(sidebar_view) = sidebar_view {
        sidebar::draw_sidebar(screen, top_offset, height, sidebar_view, theme);
    }
    if let Some(scrollbar_view) = scrollbar_view {
        scrollbar::draw_scrollbar(screen, top_offset, height, scrollbar_view, theme);
    }
    for (_, y, row) in page.visible(top, height) {
        let y = y + top_offset;
        if let Some((x, kind)) = row.break_highlight
            && x < area_width
            && y < area_height
        {
            let bg = match kind {
                BreakHighlight::Selected => theme.ui.selection_marker_fg(),
                BreakHighlight::Matched => theme.ui.match_marker_fg(),
            };
            screen.set_string(x, y, " ", Style::new().bg_color(Some(bg)));
        }
        if row.scale > 1 || y >= area_height {
            continue;
        }
        if let Some(block) = &row.block_image {
            draw_block_image_row(screen, area_width, y, row.x, block, theme);
            continue;
        }
        if let Some(details) = &row.details_row {
            draw_details_row(screen, area_width, y, row.x, row.width, details, theme);
            continue;
        }
        if let Some(separator) = &row.table_separator {
            if row.x < area_width {
                let avail = usize::from(area_width.saturating_sub(row.x));
                screen.set_stringn(row.x, y, separator, avail, base);
            }
            continue;
        }
        for glyph in &row.glyphs {
            if glyph.text.is_empty() || glyph.explicit_width.is_some() || glyph.script.is_some() {
                continue;
            }
            if glyph.x < area_width {
                let style = glyph_style(glyph, curly_underlines, false, theme);
                screen.set_string(glyph.x, y, glyph.text, style);
            }
        }
        for inline in &row.inline_images {
            if inline.x >= area_width {
                continue;
            }
            let avail = area_width.saturating_sub(inline.x);
            let style = image_label_style(inline.kind, inline.selected, inline.matched, theme);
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
                    .fg_color(Some(if inline.selected {
                        theme.ui.selection_marker_fg()
                    } else {
                        theme.ui.match_marker_fg()
                    }))
                    .bg_color(base.get_bg_color())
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
}

fn draw_details_row(
    screen: &mut Screen,
    width: u16,
    y: u16,
    x: u16,
    row_width: u16,
    details: &DetailsRow,
    theme: &Theme,
) {
    let avail = width.saturating_sub(x).min(row_width);
    if avail == 0 {
        return;
    }
    let base = theme.base_style();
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
                let s = theme.ui.selection.layer_over(base).bold();
                (s, s)
            } else if *matched {
                let s = theme.ui.search_match.layer_over(base).bold();
                (s, s)
            } else {
                (theme.on_canvas(theme.ui.heading), base.bold())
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
                theme.ui.selection.layer_over(base)
            } else if *matched {
                theme.ui.search_match.layer_over(base)
            } else {
                theme.on_canvas(theme.semantic.dim)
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

    #[test]
    fn helix_theme_renders_canvas_background_markdown_syntax_popups_and_transparent_mode() {
        use crate::document::Document;
        use crate::layout::ProseMode;
        use crate::layout::View;
        use crate::markdown;
        use crate::render::DrawOptions;
        use crate::render::Footer;
        use crate::render::TabBar;
        use crate::render::draw_frame_with_options;
        use crate::style::Color;
        use crate::style::RgbColor;
        use crate::style::Size;
        use crate::tabs::Tab;
        use crate::theme::parse_helix_theme;

        let toml = r##"
            "ui.background" = { bg = "base" }
            "ui.text" = "text"
            "ui.selection" = { bg = "surface1" }
            "ui.statusline" = { fg = "text", bg = "mantle" }
            "ui.popup" = { fg = "text", bg = "surface0" }
            "markup.heading.1" = { fg = "red", modifiers = ["bold"] }
            "markup.raw.inline" = { fg = "green", bg = "surface0" }
            "markup.link.text" = "blue"
            "keyword" = "mauve"

            [palette]
            base = "#1e1e2e"
            mantle = "#181825"
            surface0 = "#313244"
            surface1 = "#45475a"
            text = "#cdd6f4"
            red = "#f38ba8"
            green = "#a6e3a1"
            blue = "#89b4fa"
            mauve = "#cba6f7"
        "##;
        let mut theme = parse_helix_theme("catppuccin_mocha", toml).unwrap();

        let src = "# Title\n`code` [link](https://example.com)\n```rs\nlet x = 1;\n```\n";
        let cache = markdown::SyntaxCache::default();
        let tree = markdown::test_tree(src);
        let rope = crop::Rope::from(src);
        let view = View {
            width: 40,
            height: 10,
            kitty: false,
            explicit_width: false,
            prose: ProseMode::FullWidth,
        };
        let window = view.window(&rope, &tree, src.len());
        let page = view.page_with_theme(
            &window,
            &tree,
            Some(&cache),
            Selection::at(src.len()),
            Default::default(),
            None,
            None,
            None,
            &theme,
        );
        let tabs = vec![Tab::new("doc.md".into(), Document::new(src.into()))];
        let bar = TabBar::new_with_theme(&tabs, 0, None, 40, 11, &theme);

        // With theme_background = true, blank cells carry the canvas background
        // and RGB colors appear in the wire output.
        let mut screen = Screen::new(0, 0);
        let mut wire = Vec::new();
        draw_frame_with_options(
            &mut screen,
            &mut wire,
            Size::new(40, 11),
            &page,
            0,
            10,
            Footer::Status("ready"),
            &bar,
            DrawOptions {
                theme: &theme,
                ..DrawOptions::default()
            },
            None,
        )
        .unwrap();
        assert_eq!(
            screen[(0, 0)].style.get_fg_color(),
            Some(Color::Rgb(RgbColor(0xf3, 0x8b, 0xa8)))
        );
        assert_eq!(
            screen[(0, 0)].style.get_bg_color(),
            Some(Color::Rgb(RgbColor(0x1e, 0x1e, 0x2e)))
        );
        assert_eq!(
            screen[(0, 1)].style.get_fg_color(),
            Some(Color::Rgb(RgbColor(0xa6, 0xe3, 0xa1)))
        );
        assert_eq!(
            screen[(0, 1)].style.get_bg_color(),
            Some(Color::Rgb(RgbColor(0x31, 0x32, 0x44)))
        );
        assert_eq!(
            screen[(5, 1)].style.get_fg_color(),
            Some(Color::Rgb(RgbColor(0x89, 0xb4, 0xfa)))
        );
        // Keyword `let` on row 3 gets mauve from Helix theme using shared
        // SyntaxCache.
        assert_eq!(
            screen[(0, 3)].style.get_fg_color(),
            Some(Color::Rgb(RgbColor(0xcb, 0xa6, 0xf7)))
        );
        // Blank cell on the right carries canvas background.
        assert_eq!(
            screen[(39, 8)].style.get_bg_color(),
            Some(Color::Rgb(RgbColor(0x1e, 0x1e, 0x2e)))
        );
        let wire_str = String::from_utf8(wire).unwrap();
        assert!(wire_str.contains("48;2;30;30;46"));

        // With theme_background = false, canvas background is stripped while
        // foreground and syntax colors remain active.
        theme.set_background(false);
        let mut transparent_wire = Vec::new();
        draw_frame_with_options(
            &mut screen,
            &mut transparent_wire,
            Size::new(40, 11),
            &page,
            0,
            10,
            Footer::Status("ready"),
            &bar,
            DrawOptions {
                theme: &theme,
                ..DrawOptions::default()
            },
            None,
        )
        .unwrap();
        assert_eq!(screen[(39, 8)].style.get_bg_color(), None);
        assert_eq!(
            screen[(0, 0)].style.get_fg_color(),
            Some(Color::Rgb(RgbColor(0xf3, 0x8b, 0xa8)))
        );
        let transparent_str = String::from_utf8(transparent_wire).unwrap();
        assert!(!transparent_str.contains("48;2;30;30;46"));

        // Reusing the same `SyntaxCache` with the built-in default theme
        // immediately restores default ANSI keyword colors without reparsing.
        let default_theme = crate::theme::Theme::default_ansi();
        let default_page = view.page_with_theme(
            &window,
            &tree,
            Some(&cache),
            Selection::at(src.len()),
            Default::default(),
            None,
            None,
            None,
            &default_theme,
        );
        let mut default_screen = Screen::new(40, 11);
        crate::render::body(
            &mut default_screen,
            &default_page,
            0,
            10,
            &Footer::Status("ready"),
            &TabBar::default(),
        );
        assert_eq!(
            default_screen[(0, 3)].style.get_fg_color(),
            Some(AnsiColor::Magenta.into())
        );
    }

    #[test]
    fn palette_theme_and_theme_background_commands_update_editor_state() {
        use std::time::Instant;

        use crate::document::Document;
        use crate::editor::Editor;
        use crate::tabs::Tab;
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyCode;
        use crate::terminal::event::KeyEvent;
        use crate::terminal::event::KeyModifiers;

        let mut editor = Editor::new(
            vec![Tab::new("note.md".into(), Document::new("hello".into()))],
            false,
        );
        let now = Instant::now();

        // Open Ctrl-P palette, filter for Theme Background, and toggle it off.
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL)),
            80,
            24,
            now,
        );
        editor.send(Event::Paste("theme background".into()), 80, 24, now);
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            80,
            24,
            now,
        );
        assert!(!editor.palette.is_open());
        assert!(!editor.color_theme.use_background());

        // Open Ctrl-P palette, select Config: Theme, and submit a missing theme
        // first (keeps palette open with inline error), then submit default.
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL)),
            80,
            24,
            now,
        );
        editor.send(Event::Paste("config: theme".into()), 80, 24, now);
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            80,
            24,
            now,
        );
        editor.send(
            Event::Paste("nonexistent_helix_theme_xyz".into()),
            80,
            24,
            now,
        );
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            80,
            24,
            now,
        );
        assert!(editor.palette.is_open());
        assert_eq!(editor.color_theme.name, "default");

        // Clearing the prompt submits built-in `default` while keeping the
        // current `theme_background` setting.
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL)),
            80,
            24,
            now,
        );
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE)),
            80,
            24,
            now,
        );
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            80,
            24,
            now,
        );
        assert!(!editor.palette.is_open());
        assert_eq!(editor.color_theme.name, "default");
        assert!(!editor.color_theme.use_background());
    }

    #[test]
    fn glyph_style_preserves_authored_highlight_underline_color() {
        let theme = crate::theme::parse_helix_theme(
            "ul_match",
            r##"
            "ui.cursor.match" = { underline = { color = "#ffaa00", style = "line" } }
            "##,
        )
        .unwrap();
        let src = "hello";
        let cache = crate::markdown::SyntaxCache::default();
        let tree = crate::markdown::test_tree(src);
        let rope = crop::Rope::from(src);
        let view = crate::layout::View {
            width: 20,
            height: 5,
            kitty: false,
            explicit_width: false,
            prose: crate::layout::ProseMode::FullWidth,
        };
        let window = view.window(&rope, &tree, src.len());
        let match_range = 0..5;
        let highlights = crate::find::Highlights {
            matches: std::slice::from_ref(&match_range),
            active: None,
        };
        let page = view.page_with_theme(
            &window,
            &tree,
            Some(&cache),
            Selection::at(5),
            highlights,
            None,
            None,
            None,
            &theme,
        );
        let glyph = page
            .rows
            .first()
            .unwrap()
            .glyphs
            .iter()
            .find(|g| g.text == "h")
            .unwrap();
        let style = super::glyph_style(glyph, false, false, &theme);
        assert_eq!(
            style.get_underline_color(),
            Some(crate::style::Color::Rgb(crate::style::RgbColor(
                0xff, 0xaa, 0x00
            )))
        );
        assert!(style.get_effects().contains(Effects::UNDERLINE));
    }

    #[test]
    fn inline_code_preserves_default_resets_underline_color_and_bg_under_partial_highlights() {
        let reset_theme = crate::theme::parse_helix_theme(
            "inline_reset",
            r##"
            "ui.background" = { fg = "#cdd6f4", bg = "#101020" }
            "markup.raw.inline" = { fg = "default", bg = "default", underline = { color = "#ff3344", style = "curl" } }
            "##,
        )
        .unwrap();
        let src = "`code` <code>html</code>";
        let cache = crate::markdown::SyntaxCache::default();
        let tree = crate::markdown::test_tree(src);
        let rope = crop::Rope::from(src);
        let view = crate::layout::View {
            width: 40,
            height: 5,
            kitty: false,
            explicit_width: false,
            prose: crate::layout::ProseMode::FullWidth,
        };
        let window = view.window(&rope, &tree, src.len());
        let page = view.page_with_theme(
            &window,
            &tree,
            Some(&cache),
            Selection::at(src.len()),
            Default::default(),
            None,
            None,
            None,
            &reset_theme,
        );
        for target in ["c", "h"] {
            let glyph = page
                .rows
                .first()
                .unwrap()
                .glyphs
                .iter()
                .find(|g| g.text == target)
                .unwrap();
            let style = super::glyph_style(glyph, false, false, &reset_theme);
            assert_eq!(style.get_fg_color(), None);
            assert_eq!(style.get_bg_color(), None);
            assert_eq!(
                style.get_underline_color(),
                Some(crate::style::Color::Rgb(crate::style::RgbColor(
                    0xff, 0x33, 0x44
                )))
            );
            assert!(style.get_effects().contains(Effects::CURLY_UNDERLINE));
        }

        // A partial highlight (foreground-only selection) preserves inline
        // code's authored background color.
        let partial_theme = crate::theme::parse_helix_theme(
            "partial_hl",
            r##"
            "ui.background" = { fg = "#cdd6f4", bg = "#101020" }
            "markup.raw.inline" = { fg = "#a6e3a1", bg = "#313244" }
            "ui.selection" = { fg = "#f38ba8" }
            "##,
        )
        .unwrap();
        let mut sel = Selection::at(1);
        sel.cursor = 5;
        let sel_page = view.page_with_theme(
            &window,
            &tree,
            Some(&cache),
            sel,
            Default::default(),
            None,
            None,
            None,
            &partial_theme,
        );
        let sel_glyph = sel_page
            .rows
            .first()
            .unwrap()
            .glyphs
            .iter()
            .find(|g| g.text == "c" && g.selected)
            .unwrap();
        let sel_style = super::glyph_style(sel_glyph, false, false, &partial_theme);
        assert_eq!(
            sel_style.get_fg_color(),
            Some(crate::style::Color::Rgb(crate::style::RgbColor(
                0xf3, 0x8b, 0xa8
            )))
        );
        assert_eq!(
            sel_style.get_bg_color(),
            Some(crate::style::Color::Rgb(crate::style::RgbColor(
                0x31, 0x32, 0x44
            )))
        );
    }

    #[test]
    fn explicit_default_resets_reach_rendered_syntax_headings_links_and_underline_overlays() {
        let theme = crate::theme::parse_helix_theme(
            "resets_and_ul",
            r##"
            "ui.text" = "#cdd6f4"
            "ui.background" = { bg = "#101020" }
            "markup.heading" = "#89b4fa"
            "markup.heading.1" = "default"
            "markup.link" = "default"
            "markup.quote" = "default"
            "markup.list" = "default"
            "keyword" = "default"
            "comment" = { fg = "#6c7086", modifiers = ["italic"] }
            "markup.raw.inline" = { underline = { color = "#ff3344", style = "curl" } }
            "ui.cursor.match" = { underline = { color = "default", style = "line" } }
            "##,
        )
        .unwrap();
        let src = "# Heading\n[link](https://a) `code`\n> quote\n- item\n```rs\n// note\nlet x = \
                   1;\n```\n";
        let cache = crate::markdown::SyntaxCache::default();
        let tree = crate::markdown::test_tree(src);
        let rope = crop::Rope::from(src);
        let view = crate::layout::View {
            width: 60,
            height: 12,
            kitty: false,
            explicit_width: false,
            prose: crate::layout::ProseMode::FullWidth,
        };
        let window = view.window(&rope, &tree, src.len());
        let code_pos = src.find("code").unwrap();
        let match_range = code_pos..code_pos + 4;
        let highlights = crate::find::Highlights {
            matches: std::slice::from_ref(&match_range),
            active: None,
        };
        let page = view.page_with_theme(
            &window,
            &tree,
            Some(&cache),
            Selection::at(src.len()),
            highlights,
            None,
            None,
            None,
            &theme,
        );

        // H1, link, quote bar, list bullet, and `let` keyword all reset
        // foreground to terminal default (`None`) instead of inheriting
        // `ui.text` (`#cdd6f4`) or built-in ANSI marker colors.
        let h1_glyph = page.rows[0].glyphs.iter().find(|g| g.text == "H").unwrap();
        assert_eq!(
            super::glyph_style(h1_glyph, false, false, &theme).get_fg_color(),
            None
        );
        let link_glyph = page.rows[1].glyphs.iter().find(|g| g.text == "l").unwrap();
        assert_eq!(
            super::glyph_style(link_glyph, false, false, &theme).get_fg_color(),
            None
        );
        let quote_glyph = page.rows[2].glyphs.first().unwrap();
        assert_eq!(
            super::glyph_style(quote_glyph, false, false, &theme).get_fg_color(),
            None
        );
        let bullet_glyph = page.rows[3].glyphs.first().unwrap();
        assert_eq!(
            super::glyph_style(bullet_glyph, false, false, &theme).get_fg_color(),
            None
        );
        // Fenced-code comment retains both authored foreground and italic
        // modifier.
        let comment_glyph = page.rows[5].glyphs.iter().find(|g| g.text == "n").unwrap();
        let comment_style = super::glyph_style(comment_glyph, false, false, &theme);
        assert_eq!(
            comment_style.get_fg_color(),
            Some(crate::style::Color::Rgb(crate::style::RgbColor(
                0x6c, 0x70, 0x86
            )))
        );
        assert!(comment_style.get_effects().contains(Effects::ITALIC));
        let kw_glyph = page.rows[6].glyphs.iter().find(|g| g.text == "l").unwrap();
        assert_eq!(
            super::glyph_style(kw_glyph, false, false, &theme).get_fg_color(),
            None
        );

        // Matched inline code replaces curly red underline with straight
        // terminal-default underline.
        let code_glyph = page.rows[1]
            .glyphs
            .iter()
            .find(|g| g.text == "c" && g.matched)
            .unwrap();
        let matched_style = super::glyph_style(code_glyph, false, false, &theme);
        assert!(matched_style.get_effects().contains(Effects::UNDERLINE));
        assert!(
            !matched_style
                .get_effects()
                .contains(Effects::CURLY_UNDERLINE)
        );
        assert_eq!(matched_style.get_underline_color(), None);

        // Underline-only search match preserves reversed inline code when no
        // foreground or background override is set on the highlight.
        let ul_only_theme = crate::theme::parse_helix_theme(
            "ul_only_match",
            r##""ui.cursor.match" = { underline = { color = "#ffaa00", style = "line" } }"##,
        )
        .unwrap();
        let ul_page = view.page_with_theme(
            &window,
            &tree,
            Some(&cache),
            Selection::at(src.len()),
            highlights,
            None,
            None,
            None,
            &ul_only_theme,
        );
        let ul_code_glyph = ul_page.rows[1]
            .glyphs
            .iter()
            .find(|g| g.text == "c" && g.matched)
            .unwrap();
        let ul_matched = super::glyph_style(ul_code_glyph, false, false, &ul_only_theme);
        assert!(ul_matched.get_effects().contains(Effects::INVERT));
        assert!(ul_matched.get_effects().contains(Effects::UNDERLINE));
    }

    #[test]
    fn tab_bar_keeps_bufferline_background_distinct_from_inactive_tabs() {
        let theme = crate::theme::parse_helix_theme(
            "bufferline_split",
            r##"
            "ui.background" = { bg = "#1e1e2e" }
            "ui.bufferline" = { fg = "#a6adc8", bg = "#181825" }
            "ui.bufferline.background" = { bg = "#11111b" }
            "ui.bufferline.active" = { fg = "#cba6f7", bg = "#313244" }
            "##,
        )
        .unwrap();
        let tabs = vec![
            crate::tabs::Tab::new("one.md".into(), crate::document::Document::new("a".into())),
            crate::tabs::Tab::new("two.md".into(), crate::document::Document::new("b".into())),
        ];
        let bar = super::TabBar::new_with_theme(&tabs, 0, None, 40, 10, &theme);
        let page = crate::layout::test_layout("a", 0, 40, 9, false);
        let mut screen = Screen::new(0, 0);
        let mut out = Vec::new();
        super::draw_frame_with_options(
            &mut screen,
            &mut out,
            crate::style::Size::new(40, 10),
            &page,
            0,
            8,
            super::Footer::Status(""),
            &bar,
            super::DrawOptions {
                theme: &theme,
                ..super::DrawOptions::default()
            },
            None,
        )
        .unwrap();

        // Active tab (` one.md `) uses `ui.bufferline.active`.
        assert_eq!(
            screen[(1, 0)].style.get_bg_color(),
            Some(crate::style::Color::Rgb(crate::style::RgbColor(
                0x31, 0x32, 0x44
            )))
        );
        // Inactive tab (` two.md `) uses `ui.bufferline`.
        let inactive_x = (0..40).find(|&x| screen[(x, 0)].symbol() == "t").unwrap();
        assert_eq!(
            screen[(inactive_x, 0)].style.get_bg_color(),
            Some(crate::style::Color::Rgb(crate::style::RgbColor(
                0x18, 0x18, 0x25
            )))
        );
        // Empty space after tabs uses `ui.bufferline.background`.
        assert_eq!(
            screen[(39, 0)].style.get_bg_color(),
            Some(crate::style::Color::Rgb(crate::style::RgbColor(
                0x11, 0x11, 0x1b
            )))
        );
    }

    #[test]
    fn ordered_list_digits_apply_helix_list_colors_for_original_and_renumbered_items() {
        let src = "10. first\n1. second\n";
        let cache = crate::markdown::SyntaxCache::default();
        let tree = crate::markdown::test_tree(src);
        let rope = crop::Rope::from(src);
        let view = crate::layout::View {
            width: 40,
            height: 6,
            kitty: false,
            explicit_width: false,
            prose: crate::layout::ProseMode::FullWidth,
        };
        let window = view.window(&rope, &tree, src.len());
        let empty = crate::find::Highlights {
            matches: &[],
            active: None,
        };

        let theme = crate::theme::parse_helix_theme(
            "ordered_list",
            r##"
            "ui.text" = "#cdd6f4"
            "markup.list.numbered" = "#ebcb8b"
            "##,
        )
        .unwrap();
        let page = view.page_with_theme(
            &window,
            &tree,
            Some(&cache),
            Selection::at(src.len()),
            empty,
            None,
            None,
            None,
            &theme,
        );
        let expected = Some(crate::style::Color::Rgb(crate::style::RgbColor(
            0xeb, 0xcb, 0x8b,
        )));
        // Original multi-digit marker (`10`).
        assert_eq!(
            super::glyph_style(&page.rows[0].glyphs[0], false, false, &theme).get_fg_color(),
            expected
        );
        assert_eq!(
            super::glyph_style(&page.rows[0].glyphs[1], false, false, &theme).get_fg_color(),
            expected
        );
        // Automatically renumbered marker (`11` rendered from source `1`).
        assert_eq!(page.rows[1].glyphs[0].text, "1");
        assert_eq!(page.rows[1].glyphs[1].text, "1");
        assert_eq!(
            super::glyph_style(&page.rows[1].glyphs[0], false, false, &theme).get_fg_color(),
            expected
        );
        assert_eq!(
            super::glyph_style(&page.rows[1].glyphs[1], false, false, &theme).get_fg_color(),
            expected
        );

        // Explicit `"default"` resets ordered list digits to terminal default
        // instead of inheriting `ui.text`.
        let reset_theme = crate::theme::parse_helix_theme(
            "ordered_reset",
            r##"
            "ui.text" = "#cdd6f4"
            "markup.list" = "default"
            "##,
        )
        .unwrap();
        let reset_page = view.page_with_theme(
            &window,
            &tree,
            Some(&cache),
            Selection::at(src.len()),
            empty,
            None,
            None,
            None,
            &reset_theme,
        );
        assert_eq!(
            super::glyph_style(&reset_page.rows[0].glyphs[0], false, false, &reset_theme)
                .get_fg_color(),
            None
        );
        assert_eq!(
            super::glyph_style(&reset_page.rows[1].glyphs[0], false, false, &reset_theme)
                .get_fg_color(),
            None
        );
    }

    #[test]
    fn nested_headings_preserve_container_marker_colors() {
        let theme = crate::theme::parse_helix_theme(
            "nested_headings",
            r##"
            "markup.heading.1" = "#f38ba8"
            "markup.quote" = "#94e2d5"
            "markup.list.unnumbered" = "#a6e3a1"
            "markup.list.numbered" = "#f9e2af"
            "##,
        )
        .unwrap();
        let src = "> # Quote ATX\n\n- # Bullet ATX\n\n1. # Number ATX\n\n> Setext\n> ===\n";
        let cache = crate::markdown::SyntaxCache::default();
        let tree = crate::markdown::test_tree(src);
        let rope = crop::Rope::from(src);
        let view = crate::layout::View {
            width: 40,
            height: 12,
            kitty: false,
            explicit_width: false,
            prose: crate::layout::ProseMode::FullWidth,
        };
        let window = view.window(&rope, &tree, src.len());
        let empty = crate::find::Highlights {
            matches: &[],
            active: None,
        };
        let page = view.page_with_theme(
            &window,
            &tree,
            Some(&cache),
            Selection::at(src.len()),
            empty,
            None,
            None,
            None,
            &theme,
        );

        let heading_rgb = Some(crate::style::Color::Rgb(crate::style::RgbColor(
            0xf3, 0x8b, 0xa8,
        )));
        let quote_rgb = Some(crate::style::Color::Rgb(crate::style::RgbColor(
            0x94, 0xe2, 0xd5,
        )));
        let bullet_rgb = Some(crate::style::Color::Rgb(crate::style::RgbColor(
            0xa6, 0xe3, 0xa1,
        )));
        let number_rgb = Some(crate::style::Color::Rgb(crate::style::RgbColor(
            0xf9, 0xe2, 0xaf,
        )));

        // `> # Quote ATX`: quote bar keeps `markup.quote`, title uses H1.
        let quote_bar = &page.rows[0].glyphs[0];
        let quote_title = page.rows[0].glyphs.iter().find(|g| g.text == "Q").unwrap();
        assert_eq!(
            super::glyph_style(quote_bar, false, false, &theme).get_fg_color(),
            quote_rgb
        );
        assert_eq!(
            super::glyph_style(quote_title, false, false, &theme).get_fg_color(),
            heading_rgb
        );

        // `- # Bullet ATX`: bullet keeps `markup.list.unnumbered`, title uses
        // H1.
        let bullet = &page.rows[2].glyphs[0];
        let bullet_title = page.rows[2].glyphs.iter().find(|g| g.text == "B").unwrap();
        assert_eq!(
            super::glyph_style(bullet, false, false, &theme).get_fg_color(),
            bullet_rgb
        );
        assert_eq!(
            super::glyph_style(bullet_title, false, false, &theme).get_fg_color(),
            heading_rgb
        );

        // `1. # Number ATX`: digit keeps `markup.list.numbered`, title uses H1.
        let number = &page.rows[4].glyphs[0];
        let number_title = page.rows[4].glyphs.iter().find(|g| g.text == "N").unwrap();
        assert_eq!(
            super::glyph_style(number, false, false, &theme).get_fg_color(),
            number_rgb
        );
        assert_eq!(
            super::glyph_style(number_title, false, false, &theme).get_fg_color(),
            heading_rgb
        );

        // `> Setext\n> ===`: quote bar keeps `markup.quote`, title uses H1.
        let setext_bar = &page.rows[6].glyphs[0];
        let setext_title = page.rows[6].glyphs.iter().find(|g| g.text == "S").unwrap();
        assert_eq!(
            super::glyph_style(setext_bar, false, false, &theme).get_fg_color(),
            quote_rgb
        );
        assert_eq!(
            super::glyph_style(setext_title, false, false, &theme).get_fg_color(),
            heading_rgb
        );
    }
}
