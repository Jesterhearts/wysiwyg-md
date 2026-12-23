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
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::layout::Page;
use crate::layout::Row;
use crate::tabs::Tab;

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
    let name = tab
        .path
        .file_name()
        .unwrap_or(tab.path.as_os_str())
        .to_string_lossy();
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

pub fn draw(
    terminal: &mut DefaultTerminal,
    page: &Page,
    top: usize,
    height: u16,
    status: &str,
    bar: &TabBar,
) -> io::Result<()> {
    io::stdout().sync_update(|out| -> io::Result<()> {
        // Discard the previous frame, including multi-cell OSC glyphs that
        // Ratatui cannot track. Terminal::clear would query the cursor on
        // every keystroke, even on terminals that do not answer.
        terminal.backend_mut().clear()?;
        terminal.swap_buffers();
        terminal.draw(|frame| body(frame, page, top, height, status, bar))?;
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
