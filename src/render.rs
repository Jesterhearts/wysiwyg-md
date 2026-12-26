use std::io;
use std::io::Write;
use std::ops::Range;

use crossterm::SynchronizedUpdate;
use crossterm::cursor::MoveTo;
use crossterm::cursor::Show;
use crossterm::queue;
use ratatui::DefaultTerminal;
use ratatui::Frame;
use ratatui::Terminal;
use ratatui::prelude::*;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::find::FindMode;
use crate::find::FindView;
use crate::images::ImageStore;
use crate::images::write_delete_placements;
use crate::images::write_free_image;
use crate::layout::BreakHighlight;
use crate::layout::DetailsRow;
use crate::layout::Page;
use crate::layout::printable;
use crate::save_as::PromptMode;
use crate::save_as::SavePromptView;
use crate::tabs::Tab;

mod kitty;

use kitty::clear_screen_preserving_images;
pub(crate) use kitty::collect_kitty_placements;
use kitty::draw_block_image_row;
pub(crate) use kitty::emit_kitty_placements;
use kitty::image_label_style;
pub(crate) use kitty::scaled;

#[derive(Default)]
pub(crate) struct TabBar {
    pub first: usize,
    left_arrow: bool,
    line: Line<'static>,
    right_arrow: Option<u16>,
}

impl TabBar {
    pub fn new(
        tabs: &[Tab],
        active: usize,
        first_visible: Option<usize>,
        width: u16,
        height: u16,
    ) -> Self {
        if tabs.len() < 2 || height < 3 || width == 0 {
            return Self::default();
        }
        // Manual scrolling pins the first label. Otherwise keep the active file
        // visible.
        let anchor = first_visible.unwrap_or(active);
        let arrow = usize::from(width >= 3);
        let right = if anchor + 1 < tabs.len() { arrow } else { 0 };
        let left = if anchor > 0 { arrow } else { 0 };
        let width = usize::from(width);
        let limit = if width < 12 {
            width - left - right
        } else {
            (width / 2).min(32)
        };
        let current = tab_label(&tabs[anchor], limit);
        let mut remaining = width - current.width();
        let mut labels = vec![current];
        let mut first = anchor;
        for index in (first_visible.unwrap_or(0)..anchor).rev() {
            let label = tab_label(&tabs[index], limit);
            let reserve = right + if index > 0 { arrow } else { 0 };
            if label.width() + reserve > remaining {
                break;
            }
            remaining -= label.width();
            labels.push(label);
            first = index;
        }
        let left_arrow = first > 0 && arrow != 0;
        if left_arrow {
            labels.push(Span::raw("<").bold());
            remaining -= 1;
        }
        labels.reverse();
        let mut right_arrow = None;
        for (index, tab) in tabs.iter().enumerate().skip(anchor + 1) {
            let label = tab_label(tab, limit);
            let reserve = if index + 1 < tabs.len() { arrow } else { 0 };
            if label.width() + reserve > remaining {
                right_arrow = (arrow != 0).then_some((width - 1) as u16);
                break;
            }
            remaining -= label.width();
            labels.push(label);
        }
        if active >= first
            && let Some(label) = labels.get_mut(active - first + usize::from(left_arrow))
        {
            label.style = label.style.bold().reversed();
        }
        Self {
            first,
            left_arrow,
            line: Line::from(labels),
            right_arrow,
        }
    }

    pub fn height(&self) -> u16 {
        u16::from(!self.line.spans.is_empty())
    }

    pub fn scroll_target(
        &self,
        column: u16,
    ) -> Option<usize> {
        if self.left_arrow && column == 0 {
            return Some(self.first - 1);
        }
        (self.right_arrow == Some(column)).then_some(self.first + 1)
    }

    pub fn hit(
        &self,
        column: u16,
    ) -> Option<usize> {
        let start = usize::from(self.left_arrow);
        let mut x = usize::from(column).checked_sub(start)?;
        for (offset, span) in self.line.spans[start..].iter().enumerate() {
            if x < span.width() {
                return Some(self.first + offset);
            }
            x -= span.width();
        }
        None
    }
}

fn tab_label(
    tab: &Tab,
    limit: usize,
) -> Span<'static> {
    let name = tab.label();
    let name: String = name.chars().filter(|c| !c.is_control()).collect();
    let mut label = String::new();
    if tab.document.dirty() {
        label.push('*');
    } else if limit >= 4 {
        label.push(' ');
    }
    let padding = usize::from(limit >= 4);
    let available = limit - label.len() - padding;
    if name.width() <= available {
        label.push_str(&name);
    } else if available > 0 {
        let mut remaining = available - 1;
        for glyph in name.graphemes(true) {
            if glyph.width() > remaining {
                break;
            }
            label.push_str(glyph);
            remaining -= glyph.width();
        }
        label.push('…');
    }
    if padding > 0 {
        label.push(' ');
    }
    Span::raw(label)
}

pub(crate) struct FindBar {
    line: Line<'static>,
    replace_line: Option<Line<'static>>,
    pub cursor_x: Option<u16>,
    cursor_on_replace: bool,
}

impl FindBar {
    pub fn new(
        view: &FindView<'_>,
        width: u16,
        max_rows: u16,
    ) -> Self {
        let total_width = usize::from(width);
        let full_prefix = if view.case_sensitive {
            " Find [Aa]: "
        } else {
            " Find: "
        };
        let prefix = if total_width >= full_prefix.width() + 5 {
            full_prefix
        } else if view.case_sensitive && total_width >= 8 {
            "[Aa]/"
        } else if total_width >= 3 {
            "/"
        } else {
            ""
        };
        let hints = if view.replace.is_some() {
            "  |  Tab Replace  ^T Case  Esc Close"
        } else {
            "  |  Enter Next  Up/Down Match  ^T Case  Esc Close"
        };
        let query_focused = view.mode != FindMode::ReplaceValue;
        let query_selected = if query_focused {
            view.selected.clone()
        } else {
            0..0
        };
        let (query_line, query_cursor_x) = build_input_bar(
            prefix,
            view.query,
            view.cursor,
            query_selected,
            |avail, total_query_width| {
                if view.query.is_empty() {
                    String::new()
                } else if view.total == 0 {
                    let long = "  No matches";
                    if avail >= long.width() + 4 || total_query_width + 1 + long.width() <= avail {
                        long.into()
                    } else if avail >= 5 + 4 {
                        "  0/0".into()
                    } else {
                        String::new()
                    }
                } else {
                    let label = format!("  {}/{}", view.current.map_or(0, |i| i + 1), view.total);
                    if avail >= label.width() + 4 || total_query_width + 1 + label.width() <= avail
                    {
                        label
                    } else {
                        String::new()
                    }
                }
            },
            hints,
            width,
        );
        let replace_parts = view.replace.as_ref().map(|rep| {
            let rep_prefix = if total_width >= 15 {
                " Replace: "
            } else if total_width >= 6 {
                "Rep: "
            } else if total_width >= 3 {
                "> "
            } else {
                ""
            };
            let rep_selected = if view.mode == FindMode::ReplaceValue {
                rep.selected.clone()
            } else {
                0..0
            };
            build_input_bar(
                rep_prefix,
                rep.value,
                rep.cursor,
                rep_selected,
                |_, _| String::new(),
                "  |  Enter Replace  ^L All  Tab Find  Esc Close",
                width,
            )
        });
        if max_rows < 2 {
            return if view.mode == FindMode::ReplaceValue
                && let Some((rline, rx)) = replace_parts
            {
                Self {
                    line: rline,
                    replace_line: None,
                    cursor_x: rx,
                    cursor_on_replace: false,
                }
            } else {
                Self {
                    line: query_line,
                    replace_line: None,
                    cursor_x: query_cursor_x,
                    cursor_on_replace: false,
                }
            };
        }
        let (replace_line, replace_cursor_x) = match replace_parts {
            Some((rline, rx)) => (Some(rline), rx),
            None => (None, None),
        };
        let cursor_on_replace = view.mode == FindMode::ReplaceValue && replace_line.is_some();
        let cursor_x = if cursor_on_replace {
            replace_cursor_x
        } else {
            query_cursor_x
        };
        Self {
            line: query_line,
            replace_line,
            cursor_x,
            cursor_on_replace,
        }
    }

    pub fn height(&self) -> u16 {
        if self.replace_line.is_some() { 2 } else { 1 }
    }
}

pub(crate) struct SaveBar {
    line: Line<'static>,
    pub cursor_x: Option<u16>,
}

impl SaveBar {
    pub fn new(
        view: &SavePromptView<'_>,
        width: u16,
    ) -> Self {
        let total_width = usize::from(width);
        let (full_prefix, short_prefix, hints) = match view.mode {
            PromptMode::SaveAs => (
                " Save as: ",
                "Save: ",
                "  |  Enter Save  Tab Complete  Esc Cancel",
            ),
            PromptMode::Open => (
                " Open: ",
                "Open: ",
                "  |  Enter Open  Tab Complete  Esc Cancel",
            ),
        };
        let prefix = if total_width >= full_prefix.width() + 5 {
            full_prefix
        } else if total_width >= 8 {
            short_prefix
        } else if total_width >= 3 {
            "> "
        } else {
            ""
        };
        let (line, cursor_x) = build_input_bar(
            prefix,
            view.path,
            view.cursor,
            view.selected.clone(),
            |_, _| String::new(),
            hints,
            width,
        );
        Self { line, cursor_x }
    }
}

fn build_input_bar(
    prefix: &str,
    input: &str,
    cursor: usize,
    selected: Range<usize>,
    suffix_fn: impl FnOnce(usize, usize) -> String,
    hints: &str,
    width: u16,
) -> (Line<'static>, Option<u16>) {
    let total_width = usize::from(width);
    if total_width == 0 {
        return (Line::default(), None);
    }
    let base = Style::new().add_modifier(Modifier::REVERSED);
    let selected_style = Style::new().white().on_blue();

    let mut glyphs = Vec::new();
    let mut total_input_width = 0;
    let mut cursor_col = 0;
    let mut cursor_cell_width = 1;
    for (offset, raw) in input.grapheme_indices(true) {
        let text = printable(raw);
        let w = text.width();
        if offset < cursor {
            cursor_col += w;
        } else if offset == cursor {
            cursor_cell_width = w;
        }
        glyphs.push((text, total_input_width, w, selected.contains(&offset)));
        total_input_width += w;
    }

    let avail = total_width.saturating_sub(prefix.width());
    let suffix = suffix_fn(avail, total_input_width);
    let input_budget = avail.saturating_sub(suffix.width());
    let mut spans = Vec::new();
    if !prefix.is_empty() {
        spans.push(Span::styled(prefix.to_owned(), base));
    }
    let (input_used, cursor_offset) = if total_input_width < input_budget {
        push_query_spans(&mut spans, &glyphs, base, selected_style);
        (total_input_width, cursor_col)
    } else {
        let cell = cursor_cell_width.min(input_budget);
        let scroll_col = (cursor_col + cell).saturating_sub(input_budget);
        let mut start_index = glyphs
            .iter()
            .position(|&(_, col, _, _)| col >= scroll_col)
            .unwrap_or(glyphs.len());
        // Keep a preceding wide glyph visible instead of rendering a blank
        // box when the cursor sits just past it in a tight input area.
        if start_index == glyphs.len()
            && let Some(prev) = start_index.checked_sub(1)
            && glyphs[prev].2 <= input_budget
        {
            start_index = prev;
        }
        let visible_start_col = glyphs
            .get(start_index)
            .map_or(total_input_width, |&(_, col, _, _)| col);
        let mut emitted = 0;
        let mut end_index = start_index;
        for &(_, _, w, _) in &glyphs[start_index..] {
            if emitted + w > input_budget {
                break;
            }
            emitted += w;
            end_index += 1;
        }
        push_query_spans(
            &mut spans,
            &glyphs[start_index..end_index],
            base,
            selected_style,
        );
        if emitted < input_budget {
            spans.push(Span::styled(" ".repeat(input_budget - emitted), base));
        }
        (
            input_budget,
            cursor_col
                .saturating_sub(visible_start_col)
                .min(input_budget.saturating_sub(1)),
        )
    };

    if !suffix.is_empty() {
        spans.push(Span::styled(suffix.clone(), base));
    }
    let used = prefix.width() + input_used + suffix.width();
    let remaining = total_width.saturating_sub(used);
    if remaining > 0 {
        spans.push(Span::styled(
            hints[..remaining.min(hints.len())].to_owned(),
            base,
        ));
    }

    let cursor_x = (prefix.width() + cursor_offset).min(total_width - 1) as u16;
    (Line::from(spans), Some(cursor_x))
}

fn push_query_spans(
    spans: &mut Vec<Span<'static>>,
    glyphs: &[(&str, usize, usize, bool)],
    base: Style,
    selected_style: Style,
) {
    let mut text = String::new();
    let mut current_selected = None;
    for &(glyph, _, _, selected) in glyphs {
        if current_selected != Some(selected) {
            if let Some(was_selected) = current_selected {
                let style = if was_selected { selected_style } else { base };
                spans.push(Span::styled(std::mem::take(&mut text), style));
            }
            current_selected = Some(selected);
        }
        text.push_str(glyph);
    }
    if let Some(was_selected) = current_selected {
        let style = if was_selected { selected_style } else { base };
        spans.push(Span::styled(text, style));
    }
}

pub(crate) enum Footer<'a> {
    Status(&'a str),
    Find(&'a FindBar),
    Save(&'a SaveBar),
}

impl Footer<'_> {
    fn height(&self) -> u16 {
        match self {
            Footer::Find(find) => find.height(),
            Footer::Status(_) | Footer::Save(_) => 1,
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub fn draw(
    terminal: &mut DefaultTerminal,
    page: &Page,
    top: usize,
    height: u16,
    footer: Footer<'_>,
    bar: &TabBar,
    kitty_graphics: bool,
    images: Option<&mut ImageStore>,
) -> io::Result<()> {
    io::stdout().sync_update(|out| {
        draw_frame(
            terminal,
            out,
            page,
            top,
            height,
            footer,
            bar,
            kitty_graphics,
            images,
        )
    })?
}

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
    mut images: Option<&mut ImageStore>,
) -> io::Result<()>
where
    B::Error: Into<io::Error>,
{
    if kitty_graphics {
        let clear_rows = terminal.current_buffer_mut().area.height.max(
            bar.height()
                .saturating_add(height)
                .saturating_add(footer.height()),
        );
        if let Some(store) = images.as_deref_mut() {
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
    let mut area_height = 0u16;
    terminal
        .draw(|frame| {
            area_height = frame.area().height;
            body(frame, page, top, height, &footer, bar);
        })
        .map_err(Into::into)?;
    let resized = terminal.current_buffer_mut().area != prev_area;
    let mut cursor = None;
    for (index, y, row) in page.visible(top, height) {
        let y = y + bar.height();
        if row.scale > 1 {
            scaled(out, row, y)?;
        }
        if page.contains_cursor && page.caret.0 == index {
            cursor = Some((page.caret.1, y));
        }
    }
    if kitty_graphics && let Some(store) = images {
        if resized {
            // Ratatui's fullscreen autoresize clears via CSI 2J, which frees
            // stored Kitty image data in terminal memory.
            store.invalidate_transmitted();
        }
        let placements = collect_kitty_placements(page, top, height, bar.height());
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
    if let Some((x, y)) = cursor {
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
