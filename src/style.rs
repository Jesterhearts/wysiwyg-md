pub use anstyle::Ansi256Color;
pub use anstyle::AnsiColor;
pub use anstyle::Color;
pub use anstyle::Effects;
pub use anstyle::Reset;
pub use anstyle::RgbColor;
pub use anstyle::Style;

/// Selected text style: bright white foreground on blue background.
pub const SELECTION_STYLE: Style = Style::new()
    .fg_color(Some(Color::Ansi(AnsiColor::BrightWhite)))
    .bg_color(Some(Color::Ansi(AnsiColor::Blue)));

/// Non-active search match style: black foreground on yellow background.
pub const MATCH_STYLE: Style = Style::new()
    .fg_color(Some(Color::Ansi(AnsiColor::Black)))
    .bg_color(Some(Color::Ansi(AnsiColor::Yellow)));

/// Standard underline followed by curly underline (`SGR 4:3`). Terminals that
/// support extended underline subparameters render a curly underline; older
/// terminals ignore the colon subparameter and keep a standard underline.
pub const CURLY_SPELL_EFFECTS: Effects = Effects::UNDERLINE.insert(Effects::CURLY_UNDERLINE);

/// Resets underline color (`SGR 59`) explicitly when transitioning away from a
/// colored underline.
pub const RESET_UNDERLINE_COLOR: &str = "\x1b[59m";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Size {
    pub width: u16,
    pub height: u16,
}

impl Size {
    pub const fn new(
        width: u16,
        height: u16,
    ) -> Self {
        Self { width, height }
    }
}

/// Screen rectangle occupied by a floating popup or overlay.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Rect {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
}

impl Rect {
    pub const fn new(
        x: u16,
        y: u16,
        width: u16,
        height: u16,
    ) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    pub fn contains(
        self,
        column: u16,
        row: u16,
    ) -> bool {
        column >= self.x
            && column < self.x.saturating_add(self.width)
            && row >= self.y
            && row < self.y.saturating_add(self.height)
    }

    pub fn intersects(
        self,
        x: u16,
        y: u16,
        width: u16,
        height: u16,
    ) -> bool {
        let a_right = self.x.saturating_add(self.width);
        let a_bottom = self.y.saturating_add(self.height);
        let b_right = x.saturating_add(width);
        let b_bottom = y.saturating_add(height);
        self.x < b_right && x < a_right && self.y < b_bottom && y < a_bottom
    }
}
