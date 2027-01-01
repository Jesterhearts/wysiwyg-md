use std::io;
use std::io::Write;
use std::ops::Index;
use std::ops::IndexMut;

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::style::Ansi256Color;
use crate::style::Color;
use crate::style::Effects;
use crate::style::RESET_UNDERLINE_COLOR;
use crate::style::Reset;
use crate::style::Style;
use crate::terminal::write_move_to;

/// Returns the terminal cell width of a single grapheme cluster for the cell
/// grid and UI text measurement.
pub(crate) fn grapheme_cell_width(grapheme: &str) -> u16 {
    grapheme.width().min(usize::from(u16::MAX)) as u16
}

/// Returns the total terminal cell width of `text` using the same grapheme-by-
/// grapheme measurement that [`Screen::set_stringn`] writes.
pub(crate) fn text_cell_width(text: &str) -> usize {
    text.graphemes(true)
        .filter(|g| !g.contains(char::is_control))
        .map(|g| usize::from(grapheme_cell_width(g)))
        .sum()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Span {
    pub content: String,
    pub style: Style,
}

impl Span {
    pub fn styled(
        content: impl Into<String>,
        style: Style,
    ) -> Self {
        Self {
            content: content.into(),
            style,
        }
    }

    pub fn width(&self) -> usize {
        text_cell_width(&self.content)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Line {
    pub spans: Vec<Span>,
}

impl From<Vec<Span>> for Line {
    fn from(spans: Vec<Span>) -> Self {
        Self { spans }
    }
}

/// Inline storage for cell symbols so blank cells and ordinary UTF-8 graphemes
/// never allocate on the heap.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum CellSymbol {
    #[default]
    Space,
    Inline {
        buf: [u8; 16],
        len: u8,
    },
    Heap(String),
}

impl CellSymbol {
    fn from_grapheme(text: &str) -> Self {
        if text == " " {
            Self::Space
        } else if text.len() <= 16 {
            let mut buf = [0u8; 16];
            buf[..text.len()].copy_from_slice(text.as_bytes());
            Self::Inline {
                buf,
                len: text.len() as u8,
            }
        } else {
            Self::Heap(text.to_owned())
        }
    }

    fn as_str(&self) -> &str {
        match self {
            Self::Space => " ",
            Self::Inline { buf, len } => {
                // Invariant: `Inline` is only built from `&str`, so
                // `buf[..len]` is always valid UTF-8.
                std::str::from_utf8(&buf[..usize::from(*len)]).expect("valid utf-8")
            }
            Self::Heap(s) => s.as_str(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cell {
    symbol: CellSymbol,
    pub style: Style,
    width: u8,
    pub skip: bool,
}

impl Default for Cell {
    fn default() -> Self {
        Self {
            symbol: CellSymbol::Space,
            style: Style::new(),
            width: 1,
            skip: false,
        }
    }
}

impl Cell {
    pub fn symbol(&self) -> &str {
        self.symbol.as_str()
    }

    pub fn is_blank_default(&self) -> bool {
        self.symbol == CellSymbol::Space
            && self.style.get_bg_color().is_none()
            && self.style.get_effects() == Effects::new()
            && self.style.get_underline_color().is_none()
    }

    pub fn reset_with_style(
        &mut self,
        style: Style,
    ) {
        self.symbol = CellSymbol::Space;
        self.style = style;
        self.width = 1;
        self.skip = false;
    }
}

pub struct Screen {
    width: u16,
    height: u16,
    base_style: Style,
    cells: Vec<Cell>,
}

impl Screen {
    pub fn new(
        width: u16,
        height: u16,
    ) -> Self {
        let len = usize::from(width) * usize::from(height);
        Self {
            width,
            height,
            base_style: Style::new(),
            cells: vec![Cell::default(); len],
        }
    }

    #[cfg(test)]
    /// Reuses the cell backing store for a new frame of `(width, height)`,
    /// clearing all cells without reallocating when capacity suffices.
    pub fn resize_and_clear(
        &mut self,
        width: u16,
        height: u16,
    ) {
        self.resize_and_clear_with_style(width, height, Style::new());
    }

    /// Reuses the cell backing store for a new frame of `(width, height)`,
    /// filling every cell with `base_style`.
    pub fn resize_and_clear_with_style(
        &mut self,
        width: u16,
        height: u16,
        base_style: Style,
    ) {
        self.width = width;
        self.height = height;
        self.base_style = base_style;
        let len = usize::from(width) * usize::from(height);
        self.cells.truncate(len);
        for cell in &mut self.cells {
            cell.reset_with_style(base_style);
        }
        self.cells.resize(
            len,
            Cell {
                style: base_style,
                ..Cell::default()
            },
        );
    }

    pub const fn width(&self) -> u16 {
        self.width
    }

    pub const fn height(&self) -> u16 {
        self.height
    }

    fn index_of(
        &self,
        x: u16,
        y: u16,
    ) -> usize {
        debug_assert!(x < self.width && y < self.height);
        usize::from(y) * usize::from(self.width) + usize::from(x)
    }

    fn clear_overlapping_wide(
        &mut self,
        x: u16,
        y: u16,
    ) {
        if x >= self.width || y >= self.height {
            return;
        }
        let base_style = self.base_style;
        // If overwriting a trailing cell of an earlier wide glyph, clear the
        // entire wide glyph so no half-character remains on screen.
        if self[(x, y)].skip {
            let mut lead = x;
            while lead > 0 && self[(lead, y)].skip {
                lead -= 1;
            }
            let lead_w = u16::from(self[(lead, y)].width.max(1));
            let end = lead.saturating_add(lead_w).min(self.width);
            for cx in lead..end {
                self[(cx, y)].reset_with_style(base_style);
            }
            return;
        }
        // If overwriting the leading cell of an existing wide glyph, clear its
        // trailing cells so they do not stay marked skip.
        let prev_w = u16::from(self[(x, y)].width.max(1));
        if prev_w > 1 {
            let end = x.saturating_add(prev_w).min(self.width);
            for cx in (x + 1)..end {
                self[(cx, y)].reset_with_style(base_style);
            }
        }
    }

    pub fn fill_row(
        &mut self,
        y: u16,
        style: Style,
    ) {
        if y >= self.height {
            return;
        }
        let start = usize::from(y) * usize::from(self.width);
        let end = start + usize::from(self.width);
        for cell in &mut self.cells[start..end] {
            cell.symbol = CellSymbol::Space;
            cell.style = style;
            cell.width = 1;
            cell.skip = false;
        }
    }

    pub fn fill_span(
        &mut self,
        x: u16,
        y: u16,
        width: u16,
        style: Style,
    ) {
        if y >= self.height || x >= self.width || width == 0 {
            return;
        }
        let end = x.saturating_add(width).min(self.width);
        self.clear_overlapping_wide(x, y);
        self.clear_overlapping_wide(end - 1, y);
        for col in x..end {
            let cell = &mut self[(col, y)];
            cell.symbol = CellSymbol::Space;
            cell.style = style;
            cell.width = 1;
            cell.skip = false;
        }
    }

    pub fn set_string(
        &mut self,
        x: u16,
        y: u16,
        text: impl AsRef<str>,
        style: Style,
    ) -> u16 {
        let max_width = usize::from(self.width.saturating_sub(x));
        self.set_stringn(x, y, text, max_width, style)
    }

    pub fn set_stringn(
        &mut self,
        x: u16,
        y: u16,
        text: impl AsRef<str>,
        max_width: usize,
        style: Style,
    ) -> u16 {
        if y >= self.height || x >= self.width || max_width == 0 {
            return x;
        }
        let max_u16 = max_width.min(usize::from(u16::MAX)) as u16;
        let limit = x.saturating_add(max_u16).min(self.width);
        let mut col = x;
        for grapheme in text.as_ref().graphemes(true) {
            if grapheme.contains(char::is_control) {
                continue;
            }
            let w = grapheme_cell_width(grapheme);
            if w == 0 {
                continue;
            }
            if w > limit - col {
                break;
            }
            let end_col = col + w;
            for cx in col..end_col {
                self.clear_overlapping_wide(cx, y);
            }
            let cell = &mut self[(col, y)];
            cell.symbol = CellSymbol::from_grapheme(grapheme);
            cell.style = style;
            cell.width = w.min(u16::from(u8::MAX)) as u8;
            cell.skip = false;
            for cx in (col + 1)..end_col {
                let tail = &mut self[(cx, y)];
                tail.reset_with_style(style);
                tail.skip = true;
            }
            col = end_col;
        }
        col
    }

    pub fn set_line(
        &mut self,
        x: u16,
        y: u16,
        line: &Line,
        max_width: u16,
    ) -> u16 {
        if y >= self.height || x >= self.width || max_width == 0 {
            return x;
        }
        let limit = x.saturating_add(max_width).min(self.width);
        let mut col = x;
        for span in &line.spans {
            if col >= limit {
                break;
            }
            let avail = usize::from(limit - col);
            col = self.set_stringn(col, y, &span.content, avail, span.style);
        }
        col
    }

    #[cfg(test)]
    pub fn clear_rect(
        &mut self,
        rect_x: u16,
        rect_y: u16,
        width: u16,
        height: u16,
    ) {
        self.clear_rect_with_style(rect_x, rect_y, width, height, self.base_style);
    }

    pub fn clear_rect_with_style(
        &mut self,
        rect_x: u16,
        rect_y: u16,
        width: u16,
        height: u16,
        style: Style,
    ) {
        let right = rect_x.saturating_add(width).min(self.width);
        let bottom = rect_y.saturating_add(height).min(self.height);
        for y in rect_y..bottom {
            for x in rect_x..right {
                self.clear_overlapping_wide(x, y);
                self[(x, y)].reset_with_style(style);
            }
        }
    }
}

impl Index<(u16, u16)> for Screen {
    type Output = Cell;

    fn index(
        &self,
        (x, y): (u16, u16),
    ) -> &Self::Output {
        let idx = self.index_of(x, y);
        &self.cells[idx]
    }
}

impl IndexMut<(u16, u16)> for Screen {
    fn index_mut(
        &mut self,
        (x, y): (u16, u16),
    ) -> &mut Self::Output {
        let idx = self.index_of(x, y);
        &mut self.cells[idx]
    }
}

fn write_colon_underline_color(
    out: &mut impl Write,
    color: Color,
) -> io::Result<()> {
    match color {
        Color::Ansi(c) => write!(out, "\x1b[58:5:{}m", Ansi256Color::from(c).index()),
        Color::Ansi256(c) => write!(out, "\x1b[58:5:{}m", c.index()),
        Color::Rgb(c) => write!(out, "\x1b[58:2::{}:{}:{}m", c.r(), c.g(), c.b()),
    }
}

pub(super) fn write_style_transition(
    out: &mut impl Write,
    previous: Style,
    next: Style,
) -> io::Result<()> {
    if previous.get_underline_color().is_some() && next.get_underline_color().is_none() {
        out.write_all(RESET_UNDERLINE_COLOR.as_bytes())?;
    }
    if previous != Style::new() {
        write!(out, "{Reset}")?;
    }
    // Emit effects, fg, and bg through `anstyle`, then emit underline color
    // with colon subparameters (`SGR 58:5:N` / `SGR 58:2::R:G:B`) instead of
    // `anstyle`'s semicolon form (`SGR 58;5;N`). Terminals without SGR 58
    // ignore colon subparameters cleanly rather than treating `;5;1` as blink
    // and bold.
    next.underline_color(None).write_to(out)?;
    if let Some(color) = next.get_underline_color() {
        write_colon_underline_color(out, color)?;
    }
    Ok(())
}

pub(super) fn reset_style(
    out: &mut impl Write,
    current: Style,
) -> io::Result<()> {
    if current.get_underline_color().is_some() {
        out.write_all(RESET_UNDERLINE_COLOR.as_bytes())?;
    }
    if current != Style::new() {
        write!(out, "{Reset}")?;
    }
    Ok(())
}

pub(crate) fn flush_screen(
    screen: &Screen,
    out: &mut impl Write,
) -> io::Result<()> {
    let mut current_style = Style::new();
    let mut cursor_pos: Option<(u16, u16)> = None;
    for y in 0..screen.height {
        let mut x = 0u16;
        while x < screen.width {
            let cell = &screen[(x, y)];
            if cell.skip || cell.is_blank_default() {
                x += 1;
                continue;
            }
            let w = u16::from(cell.width.max(1));
            if cursor_pos != Some((x, y)) {
                write_move_to(out, x, y)?;
            }
            if cell.style != current_style {
                write_style_transition(out, current_style, cell.style)?;
                current_style = cell.style;
            }
            out.write_all(cell.symbol().as_bytes())?;
            x = x.saturating_add(w);
            cursor_pos = Some((x, y));
        }
    }
    reset_style(out, current_style)
}

#[cfg(test)]
mod tests {
    use super::Line;
    use super::Screen;
    use super::Span;
    use super::flush_screen;
    use crate::style::AnsiColor;
    use crate::style::Effects;
    use crate::style::RESET_UNDERLINE_COLOR;
    use crate::style::Style;

    #[test]
    fn screen_handles_wide_overwrites_clipping_and_clear_rect() {
        let mut screen = Screen::new(6, 2);
        let style = AnsiColor::Cyan.on_default().bold();
        let end_x = screen.set_string(0, 0, "界ab", style);
        assert_eq!(end_x, 4);
        assert_eq!(screen[(0, 0)].symbol(), "界");
        assert!(!screen[(0, 0)].skip);
        assert!(screen[(1, 0)].skip);
        assert_eq!(screen[(2, 0)].symbol(), "a");

        // Overwriting the trailing cell of a wide glyph clears its lead cell.
        screen.set_string(1, 0, "x", Style::new());
        assert_eq!(screen[(0, 0)].symbol(), " ");
        assert!(!screen[(0, 0)].skip);
        assert_eq!(screen[(1, 0)].symbol(), "x");
        assert!(!screen[(1, 0)].skip);

        // Overwriting the lead cell of a wide glyph clears its trailing skip
        // flag.
        screen.set_string(0, 1, "界z", style);
        screen.set_string(0, 1, "p", Style::new());
        assert_eq!(screen[(0, 1)].symbol(), "p");
        assert_eq!(screen[(1, 1)].symbol(), " ");
        assert!(!screen[(1, 1)].skip);
        assert_eq!(screen[(2, 1)].symbol(), "z");

        // Wide glyphs that would cross the clip boundary are omitted cleanly.
        let clipped_x = screen.set_stringn(4, 1, "界", 1, style);
        assert_eq!(clipped_x, 4);
        assert_eq!(screen[(4, 1)].symbol(), " ");

        // Clearing a rectangle that clips the right half of a wide glyph clears
        // the whole wide glyph.
        screen.set_string(0, 1, "界z", style);
        screen.clear_rect(1, 1, 2, 1);
        assert_eq!(screen[(0, 1)].symbol(), " ");
        assert_eq!(screen[(1, 1)].symbol(), " ");
        assert_eq!(screen[(2, 1)].symbol(), " ");
        assert!(!screen[(1, 1)].skip);

        // Long multi-codepoint graphemes (>16 bytes) round-trip through Heap
        // storage and resize_and_clear resets every cell cleanly.
        let family = "👨\u{200d}👩\u{200d}👧\u{200d}👦";
        assert!(family.len() > 16);
        screen.set_string(0, 0, family, style);
        assert_eq!(screen[(0, 0)].symbol(), family);
        screen.resize_and_clear(4, 1);
        assert_eq!(screen.width(), 4);
        assert_eq!(screen.height(), 1);
        assert_eq!(screen[(0, 0)].symbol(), " ");
        assert_eq!(screen[(0, 0)].style, Style::new());
        assert!(!screen[(1, 0)].skip);
    }

    #[test]
    fn fill_row_and_flush_screen_emit_colon_underline_color_and_reset_styles() {
        let mut screen = Screen::new(10, 2);
        let red_ul = Style::new()
            .underline()
            .underline_color(Some(AnsiColor::Red.into()));
        screen.set_string(2, 0, "hi", red_ul);
        screen.fill_row(1, Style::new().invert());
        screen.set_line(
            0,
            1,
            &Line::from(vec![
                Span::styled("界", AnsiColor::Green.on_default().invert()),
                Span::styled("ok", Style::new().invert()),
            ]),
            10,
        );
        assert!(screen[(9, 1)].style.get_effects().contains(Effects::INVERT));

        let mut out = Vec::new();
        flush_screen(&screen, &mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("hi"));
        assert!(text.contains("界"));
        assert!(text.contains("ok"));
        assert!(text.contains("\x1b[58:5:1m"));
        assert!(!text.contains("\x1b[58;"));
        assert!(text.contains(RESET_UNDERLINE_COLOR));
        assert!(text.ends_with("\x1b[0m"));
    }
}
