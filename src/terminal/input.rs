//! Modern VT input decoder and shared `TerminalInput` driver built directly on
//! `vtparse`.
//!
//! Targets modern terminal emulators (`term41`, Kitty, Ghostty) that implement:
//! - Kitty keyboard protocol (`CSI > 1 u`)
//! - SGR 1006 mouse tracking (`CSI ? 1006 h`, including extra buttons 8 and 9)
//! - Bracketed paste (`CSI ? 2004 h`)
//! - DEC mode 2048 in-band window resize notifications (`CSI ? 2048 h`)
//!
//! Intentional design choices and accepted tradeoffs:
//! - Standalone `Esc` and `Alt-<key>` chords rely on Kitty keyboard protocol
//!   (`CSI 27 u`, `CSI <codepoint> ; 3 u`). We intentionally omit a 50 ms
//!   escape timeout and legacy `ESC <key>` heuristics so `vtparse` drives all
//!   escape state transitions directly without timers.
//! - Live resize notifications rely strictly on DEC mode 2048 (`CSI 48 ; ...
//!   t`) rather than `SIGWINCH`, per-event `ioctl(TIOCGWINSZ)` polling, or
//!   Windows `WINDOW_BUFFER_SIZE_EVENT`. Terminals without mode 2048 keep their
//!   startup geometry.
//! - Mouse decoding supports SGR 1006 only; legacy X10 `CSI M` raw-byte mouse
//!   reports and Linux console `CSI [ A..E` function keys are intentionally
//!   omitted.
//! - Both Unix and Windows feed decoded UTF-8 VT byte streams into this same
//!   parser without platform-specific key-state fallback hooks.

use std::collections::VecDeque;
use std::io;
use std::time::Duration;
use std::time::Instant;

use vtparse::CsiParam;
use vtparse::VTActor;
use vtparse::VTParser;

use super::event::Event;
use super::event::KeyCode;
use super::event::KeyEvent;
use super::event::KeyEventKind;
use super::event::KeyModifiers;
use super::event::MouseButton;
use super::event::MouseEvent;
use super::event::MouseEventKind;
use super::event::WindowPixels;

const PASTE_END: &[u8] = b"\x1b[201~";

/// Platform-specific raw VT byte source driving [`TerminalInput`].
pub trait RawInputBackend {
    fn poll_ready(
        &mut self,
        timeout: Option<Duration>,
    ) -> io::Result<bool>;

    fn read_into(
        &mut self,
        parser: &mut VtInputParser,
    ) -> io::Result<()>;
}

pub struct TerminalInput<B> {
    backend: B,
    parser: VtInputParser,
}

impl<B: RawInputBackend> TerminalInput<B> {
    pub(super) fn new(backend: B) -> Self {
        Self {
            backend,
            parser: VtInputParser::default(),
        }
    }

    pub fn poll(
        &mut self,
        timeout: Duration,
    ) -> io::Result<bool> {
        if self.parser.has_queued() {
            return Ok(true);
        }
        if timeout.is_zero() {
            while !self.parser.has_queued() && self.backend.poll_ready(Some(Duration::ZERO))? {
                self.backend.read_into(&mut self.parser)?;
            }
            return Ok(self.parser.has_queued());
        }
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if !self.backend.poll_ready(Some(remaining))? {
                return Ok(false);
            }
            self.backend.read_into(&mut self.parser)?;
            if self.parser.has_queued() {
                return Ok(true);
            }
            if Instant::now() >= deadline {
                return Ok(false);
            }
        }
    }

    pub fn read(&mut self) -> io::Result<Event> {
        loop {
            if let Some(event) = self.parser.pop() {
                return Ok(event);
            }
            if self.backend.poll_ready(None)? {
                self.backend.read_into(&mut self.parser)?;
            }
        }
    }
}

#[derive(Debug, Default)]
enum ParserMode {
    #[default]
    Normal,
    /// Waiting for the single final byte after `ESC O` (unmodified SS3
    /// F1-F4 and application-mode cursor keys).
    Ss3,
    /// Buffering verbatim bracketed-paste bytes until `CSI 201 ~`.
    Paste(Vec<u8>),
}

pub struct VtInputParser {
    parser: VTParser,
    mode: ParserMode,
    events: VecDeque<Event>,
}

impl Default for VtInputParser {
    fn default() -> Self {
        Self {
            parser: VTParser::new(),
            mode: ParserMode::Normal,
            events: VecDeque::new(),
        }
    }
}

impl VtInputParser {
    pub fn has_queued(&self) -> bool {
        !self.events.is_empty()
    }

    pub fn pop(&mut self) -> Option<Event> {
        self.events.pop_front()
    }

    pub fn feed(
        &mut self,
        bytes: &[u8],
    ) {
        for &byte in bytes {
            self.feed_byte(byte);
        }
    }

    fn feed_byte(
        &mut self,
        byte: u8,
    ) {
        match &mut self.mode {
            ParserMode::Paste(buf) => {
                buf.push(byte);
                if buf.ends_with(PASTE_END) {
                    let content_len = buf.len() - PASTE_END.len();
                    let text = String::from_utf8_lossy(&buf[..content_len]).into_owned();
                    self.events.push_back(Event::Paste(text));
                    self.mode = ParserMode::Normal;
                }
                return;
            }
            ParserMode::Ss3 => {
                self.mode = ParserMode::Normal;
                if let Some(code) = decode_ss3_key(byte) {
                    self.events.push_back(Event::Key(KeyEvent::from(code)));
                } else if byte == 0x1b {
                    self.parse_vt_byte(byte);
                }
                return;
            }
            ParserMode::Normal => {}
        }

        self.parse_vt_byte(byte);
    }

    fn parse_vt_byte(
        &mut self,
        byte: u8,
    ) {
        let mut actor = InputActor {
            events: &mut self.events,
            next_mode: None,
        };
        self.parser.parse_byte(byte, &mut actor);
        if let Some(mode) = actor.next_mode {
            self.mode = mode;
        }
    }
}

struct InputActor<'a> {
    events: &'a mut VecDeque<Event>,
    next_mode: Option<ParserMode>,
}

impl VTActor for InputActor<'_> {
    fn print(
        &mut self,
        ch: char,
    ) {
        let ev = if ch == '\x7f' {
            KeyEvent::from(KeyCode::Backspace)
        } else {
            KeyEvent::from(KeyCode::Char(ch))
        };
        self.events.push_back(Event::Key(ev));
    }

    fn execute_c0_or_c1(
        &mut self,
        control: u8,
    ) {
        if let Some(ev) = decode_c0_key(control) {
            self.events.push_back(Event::Key(ev));
        }
    }

    fn dcs_hook(
        &mut self,
        _mode: u8,
        _params: &[i64],
        _intermediates: &[u8],
        _ignored_excess_intermediates: bool,
    ) {
    }

    fn dcs_put(
        &mut self,
        _byte: u8,
    ) {
    }

    fn dcs_unhook(&mut self) {}

    fn esc_dispatch(
        &mut self,
        _params: &[i64],
        intermediates: &[u8],
        ignored_excess_intermediates: bool,
        byte: u8,
    ) {
        if intermediates.is_empty() && !ignored_excess_intermediates && byte == b'O' {
            self.next_mode = Some(ParserMode::Ss3);
        }
    }

    fn osc_dispatch(
        &mut self,
        _params: &[&[u8]],
    ) {
    }

    fn csi_dispatch(
        &mut self,
        params: &[CsiParam],
        parameters_truncated: bool,
        byte: u8,
    ) {
        if parameters_truncated {
            return;
        }
        if let Some(rest) = params.strip_prefix(&[CsiParam::P(b'<')]) {
            if has_only_separators(rest)
                && let Some(ev) = decode_sgr_mouse(rest, byte)
            {
                self.events.push_back(ev);
            }
            return;
        }
        if !has_only_separators(params) {
            return;
        }
        if byte == b'~' && matches!(params, [CsiParam::Integer(200)]) {
            self.next_mode = Some(ParserMode::Paste(Vec::new()));
            return;
        }
        if params.is_empty() {
            match byte {
                b'I' => {
                    self.events.push_back(Event::FocusGained);
                    return;
                }
                b'O' => {
                    self.events.push_back(Event::FocusLost);
                    return;
                }
                _ => {}
            }
        }
        if byte == b't' {
            if let Some((cols, rows, pixels)) = decode_in_band_resize(params) {
                self.events.push_back(Event::Resize {
                    width: cols,
                    height: rows,
                    pixels,
                });
            }
            return;
        }
        if let Some(ev) = decode_csi_key(params, byte) {
            self.events.push_back(ev);
        }
    }

    fn apc_dispatch(
        &mut self,
        _data: Vec<u8>,
    ) {
    }
}

fn has_only_separators(params: &[CsiParam]) -> bool {
    params.iter().all(|param| {
        matches!(
            param,
            CsiParam::Integer(_) | CsiParam::P(b';') | CsiParam::P(b':')
        )
    })
}

/// Zero-allocation lookup of `(group_index, subparam_index)` within a
/// semicolon- and colon-delimited CSI parameter slice.
fn csi_param(
    params: &[CsiParam],
    target_group: usize,
    target_sub: usize,
) -> Option<i64> {
    if params.is_empty() {
        return None;
    }
    let mut group = 0usize;
    let mut sub = 0usize;
    let mut current: Option<i64> = None;
    for param in params {
        match *param {
            CsiParam::Integer(value) => current = Some(value),
            CsiParam::P(b':') => {
                if group == target_group && sub == target_sub {
                    return current;
                }
                current = None;
                sub += 1;
            }
            CsiParam::P(b';') => {
                if group == target_group && sub == target_sub {
                    return current;
                }
                if group >= target_group {
                    return None;
                }
                current = None;
                group += 1;
                sub = 0;
            }
            CsiParam::P(_) => return None,
        }
    }
    if group == target_group && sub == target_sub {
        current
    } else {
        None
    }
}

fn decode_c0_key(byte: u8) -> Option<KeyEvent> {
    match byte {
        b'\r' => Some(KeyEvent::from(KeyCode::Enter)),
        b'\t' => Some(KeyEvent::from(KeyCode::Tab)),
        0x00 => Some(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL)),
        c @ 0x01..=0x1a => Some(KeyEvent::new(
            KeyCode::Char((c - 1 + b'a') as char),
            KeyModifiers::CONTROL,
        )),
        c @ 0x1c..=0x1f => Some(KeyEvent::new(
            KeyCode::Char((c - 0x1c + b'4') as char),
            KeyModifiers::CONTROL,
        )),
        _ => None,
    }
}

fn decode_ss3_key(byte: u8) -> Option<KeyCode> {
    match byte {
        b'A' => Some(KeyCode::Up),
        b'B' => Some(KeyCode::Down),
        b'C' => Some(KeyCode::Right),
        b'D' => Some(KeyCode::Left),
        b'H' => Some(KeyCode::Home),
        b'F' => Some(KeyCode::End),
        val @ b'P'..=b'S' => Some(KeyCode::F(1 + val - b'P')),
        _ => None,
    }
}

fn decode_in_band_resize(params: &[CsiParam]) -> Option<(u16, u16, Option<WindowPixels>)> {
    // DEC mode 2048 format: CSI 48 ; rows ; cols ; pixel_height ; pixel_width t
    if csi_param(params, 0, 0)? != 48 {
        return None;
    }
    let rows = u16::try_from(csi_param(params, 1, 0)?).ok()?;
    let cols = u16::try_from(csi_param(params, 2, 0)?).ok()?;
    if rows == 0 || cols == 0 {
        return None;
    }
    let pixel_height = csi_param(params, 3, 0)
        .and_then(|v| u16::try_from(v).ok())
        .unwrap_or(0);
    let pixel_width = csi_param(params, 4, 0)
        .and_then(|v| u16::try_from(v).ok())
        .unwrap_or(0);
    let pixels = (pixel_width > 0 && pixel_height > 0).then_some(WindowPixels {
        cols,
        rows,
        pixel_width,
        pixel_height,
    });
    Some((cols, rows, pixels))
}

fn parse_modifiers(mask: u16) -> KeyModifiers {
    let bits = mask.saturating_sub(1);
    let mut modifiers = KeyModifiers::empty();
    if bits & 1 != 0 {
        modifiers.insert(KeyModifiers::SHIFT);
    }
    if bits & 2 != 0 {
        modifiers.insert(KeyModifiers::ALT);
    }
    if bits & 4 != 0 {
        modifiers.insert(KeyModifiers::CONTROL);
    }
    if bits & 8 != 0 {
        modifiers.insert(KeyModifiers::SUPER);
    }
    if bits & 16 != 0 {
        modifiers.insert(KeyModifiers::HYPER);
    }
    if bits & 32 != 0 {
        modifiers.insert(KeyModifiers::META);
    }
    modifiers
}

fn parse_event_kind(kind: u8) -> KeyEventKind {
    match kind {
        2 => KeyEventKind::Repeat,
        3 => KeyEventKind::Release,
        _ => KeyEventKind::Press,
    }
}

fn modifier_and_kind(
    params: &[CsiParam],
    group: usize,
) -> Option<(KeyModifiers, KeyEventKind)> {
    let mask = u16::try_from(csi_param(params, group, 0)?).ok()?;
    let kind = csi_param(params, group, 1)
        .and_then(|k| u8::try_from(k).ok())
        .map_or(KeyEventKind::Press, parse_event_kind);
    Some((parse_modifiers(mask), kind))
}

fn decode_csi_key(
    params: &[CsiParam],
    byte: u8,
) -> Option<Event> {
    match byte {
        b'u' => decode_csi_u(params),
        b'~' => decode_csi_tilde(params),
        b'Z' => {
            let (mut modifiers, kind) =
                modifier_and_kind(params, 1).unwrap_or((KeyModifiers::NONE, KeyEventKind::Press));
            modifiers.insert(KeyModifiers::SHIFT);
            Some(Event::Key(KeyEvent::new_with_kind(
                KeyCode::BackTab,
                modifiers,
                kind,
            )))
        }
        b'A' | b'B' | b'C' | b'D' | b'H' | b'F' | b'P' | b'Q' | b'R' | b'S' => {
            decode_csi_cursor_or_fn(params, byte)
        }
        _ => None,
    }
}

fn decode_csi_cursor_or_fn(
    params: &[CsiParam],
    byte: u8,
) -> Option<Event> {
    let code = match byte {
        b'A' => KeyCode::Up,
        b'B' => KeyCode::Down,
        b'C' => KeyCode::Right,
        b'D' => KeyCode::Left,
        b'H' => KeyCode::Home,
        b'F' => KeyCode::End,
        b'P' => KeyCode::F(1),
        b'Q' => KeyCode::F(2),
        b'R' => {
            // Bare `CSI row ; col R` is a cursor position report; only treat
            // `CSI 1 ; mod R` (with mod >= 2) as modified F3.
            let first = csi_param(params, 0, 0);
            let second = csi_param(params, 1, 0);
            if first != Some(1) || second.is_none_or(|m| m < 2) {
                return None;
            }
            KeyCode::F(3)
        }
        b'S' => KeyCode::F(4),
        _ => return None,
    };
    let (modifiers, kind) =
        modifier_and_kind(params, 1).unwrap_or((KeyModifiers::NONE, KeyEventKind::Press));
    Some(Event::Key(KeyEvent::new_with_kind(code, modifiers, kind)))
}

fn decode_csi_tilde(params: &[CsiParam]) -> Option<Event> {
    let first = u8::try_from(csi_param(params, 0, 0)?).ok()?;
    let code = match first {
        1 | 7 => KeyCode::Home,
        2 => KeyCode::Insert,
        3 => KeyCode::Delete,
        4 | 8 => KeyCode::End,
        5 => KeyCode::PageUp,
        6 => KeyCode::PageDown,
        v @ 11..=15 => KeyCode::F(v - 10),
        v @ 17..=21 => KeyCode::F(v - 11),
        v @ 23..=24 => KeyCode::F(v - 12),
        _ => return None,
    };
    let (modifiers, kind) =
        modifier_and_kind(params, 1).unwrap_or((KeyModifiers::NONE, KeyEventKind::Press));
    Some(Event::Key(KeyEvent::new_with_kind(code, modifiers, kind)))
}

fn translate_kitty_pua(codepoint: u32) -> Option<KeyCode> {
    match codepoint {
        57399..=57408 => Some(KeyCode::Char(char::from_u32(
            u32::from(b'0') + (codepoint - 57399),
        )?)),
        57409 => Some(KeyCode::Char('.')),
        57410 => Some(KeyCode::Char('/')),
        57411 => Some(KeyCode::Char('*')),
        57412 => Some(KeyCode::Char('-')),
        57413 => Some(KeyCode::Char('+')),
        57414 => Some(KeyCode::Enter),
        57415 => Some(KeyCode::Char('=')),
        57416 => Some(KeyCode::Char(',')),
        57417 => Some(KeyCode::Left),
        57418 => Some(KeyCode::Right),
        57419 => Some(KeyCode::Up),
        57420 => Some(KeyCode::Down),
        57421 => Some(KeyCode::PageUp),
        57422 => Some(KeyCode::PageDown),
        57423 => Some(KeyCode::Home),
        57424 => Some(KeyCode::End),
        57425 => Some(KeyCode::Insert),
        57426 => Some(KeyCode::Delete),
        _ => None,
    }
}

fn decode_csi_u(params: &[CsiParam]) -> Option<Event> {
    let codepoint = u32::try_from(csi_param(params, 0, 0)?).ok()?;
    let (mut modifiers, kind) =
        modifier_and_kind(params, 1).unwrap_or((KeyModifiers::NONE, KeyEventKind::Press));

    let mut code = if (57344..=63743).contains(&codepoint) {
        // Ignore non-editing Kitty PUA functional and modifier-only keys so
        // they never insert private-use characters into the buffer.
        translate_kitty_pua(codepoint)?
    } else {
        match char::from_u32(codepoint)? {
            '\x1b' => KeyCode::Esc,
            '\r' => KeyCode::Enter,
            '\t' => {
                if modifiers.contains(KeyModifiers::SHIFT) {
                    KeyCode::BackTab
                } else {
                    KeyCode::Tab
                }
            }
            '\x7f' => KeyCode::Backspace,
            ch => KeyCode::Char(ch),
        }
    };

    if modifiers.contains(KeyModifiers::SHIFT)
        && let Some(shifted) = csi_param(params, 0, 1)
            .and_then(|cp| u32::try_from(cp).ok())
            .and_then(char::from_u32)
        && !shifted.is_control()
    {
        code = KeyCode::Char(shifted);
        // Keep SHIFT when combined with Ctrl/Alt/etc. so shortcuts such as
        // Ctrl-Shift-S stay distinguishable from Ctrl-S.
        if modifiers == KeyModifiers::SHIFT {
            modifiers.remove(KeyModifiers::SHIFT);
        }
    }

    Some(Event::Key(KeyEvent::new_with_kind(code, modifiers, kind)))
}

fn decode_sgr_mouse(
    params: &[CsiParam],
    byte: u8,
) -> Option<Event> {
    let release = match byte {
        b'M' => false,
        b'm' => true,
        _ => return None,
    };
    let cb = u8::try_from(csi_param(params, 0, 0)?).ok()?;
    let cx = u16::try_from(csi_param(params, 1, 0)?)
        .ok()?
        .saturating_sub(1);
    let cy = u16::try_from(csi_param(params, 2, 0)?)
        .ok()?
        .saturating_sub(1);
    let button = (cb & 0b0000_0011) | ((cb & 0b1100_0000) >> 4);
    let dragging = (cb & 0b0010_0000) != 0;
    let kind = match (button, dragging, release) {
        (0, false, false) => MouseEventKind::Down(MouseButton::Left),
        (0, false, true) => MouseEventKind::Up(MouseButton::Left),
        (1, false, false) => MouseEventKind::Down(MouseButton::Middle),
        (1, false, true) => MouseEventKind::Up(MouseButton::Middle),
        (2, false, false) => MouseEventKind::Down(MouseButton::Right),
        (2, false, true) => MouseEventKind::Up(MouseButton::Right),
        (8, false, false) => MouseEventKind::Down(MouseButton::Back),
        (8, false, true) => MouseEventKind::Up(MouseButton::Back),
        (9, false, false) => MouseEventKind::Down(MouseButton::Forward),
        (9, false, true) => MouseEventKind::Up(MouseButton::Forward),
        (0, true, false) => MouseEventKind::Drag(MouseButton::Left),
        (1, true, false) => MouseEventKind::Drag(MouseButton::Middle),
        (2, true, false) => MouseEventKind::Drag(MouseButton::Right),
        (8, true, false) => MouseEventKind::Drag(MouseButton::Back),
        (9, true, false) => MouseEventKind::Drag(MouseButton::Forward),
        (3..=5, true, false) => MouseEventKind::Moved,
        (4, false, false) => MouseEventKind::ScrollUp,
        (5, false, false) => MouseEventKind::ScrollDown,
        (6, false, false) => MouseEventKind::ScrollLeft,
        (7, false, false) => MouseEventKind::ScrollRight,
        _ => return None,
    };
    let mut modifiers = KeyModifiers::empty();
    if cb & 0b0000_0100 != 0 {
        modifiers.insert(KeyModifiers::SHIFT);
    }
    if cb & 0b0000_1000 != 0 {
        modifiers.insert(KeyModifiers::ALT);
    }
    if cb & 0b0001_0000 != 0 {
        modifiers.insert(KeyModifiers::CONTROL);
    }
    Some(Event::Mouse(MouseEvent {
        kind,
        column: cx,
        row: cy,
        modifiers,
    }))
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::io;
    use std::time::Duration;

    use super::RawInputBackend;
    use super::TerminalInput;
    use super::VtInputParser;
    use crate::terminal::event::Event;
    use crate::terminal::event::KeyCode;
    use crate::terminal::event::KeyEvent;
    use crate::terminal::event::KeyEventKind;
    use crate::terminal::event::KeyModifiers;
    use crate::terminal::event::MouseButton;
    use crate::terminal::event::MouseEvent;
    use crate::terminal::event::MouseEventKind;
    use crate::terminal::event::WindowPixels;

    fn drain(bytes: &[u8]) -> Vec<Event> {
        let mut parser = VtInputParser::default();
        parser.feed(bytes);
        let mut out = Vec::new();
        while let Some(ev) = parser.pop() {
            out.push(ev);
        }
        out
    }

    #[test]
    fn decodes_sgr_mouse_back_and_forward_and_clamps_zero_coords() {
        let events = drain(
            b"\x1b[<128;5;3M\x1b[<128;5;3m\x1b[<129;10;2M\x1b[<129;10;2m\x1b[<144;1;1M\x1b[<133;0;0M\x1b[<0;0;0m",
        );
        assert_eq!(
            events,
            vec![
                Event::Mouse(MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Back),
                    column: 4,
                    row: 2,
                    modifiers: KeyModifiers::NONE,
                }),
                Event::Mouse(MouseEvent {
                    kind: MouseEventKind::Up(MouseButton::Back),
                    column: 4,
                    row: 2,
                    modifiers: KeyModifiers::NONE,
                }),
                Event::Mouse(MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Forward),
                    column: 9,
                    row: 1,
                    modifiers: KeyModifiers::NONE,
                }),
                Event::Mouse(MouseEvent {
                    kind: MouseEventKind::Up(MouseButton::Forward),
                    column: 9,
                    row: 1,
                    modifiers: KeyModifiers::NONE,
                }),
                Event::Mouse(MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Back),
                    column: 0,
                    row: 0,
                    modifiers: KeyModifiers::CONTROL,
                }),
                Event::Mouse(MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Forward),
                    column: 0,
                    row: 0,
                    modifiers: KeyModifiers::SHIFT,
                }),
                Event::Mouse(MouseEvent {
                    kind: MouseEventKind::Up(MouseButton::Left),
                    column: 0,
                    row: 0,
                    modifiers: KeyModifiers::NONE,
                }),
            ]
        );
    }

    #[test]
    fn decodes_in_band_mode_2048_resizes_and_rejects_intermediates() {
        let events =
            drain(b"\x1b[48;24;80;480;800t\x1b[48;30;100;0;0t\x1b[48;0;80;0;0t\x1b[48;24;80$t");
        assert_eq!(
            events,
            vec![
                Event::Resize {
                    width: 80,
                    height: 24,
                    pixels: Some(WindowPixels {
                        cols: 80,
                        rows: 24,
                        pixel_width: 800,
                        pixel_height: 480,
                    }),
                },
                Event::Resize {
                    width: 100,
                    height: 30,
                    pixels: None,
                },
            ]
        );
    }

    #[test]
    fn decodes_kitty_csi_u_keys_including_keypad_and_lock_mask_256() {
        let events = drain(
            b"\x1b[27u\x1b[105;5u\x1b[115:83;6u\x1b[9;6u\x1b[97:65;2u\x1b[97;1:3u\x1b[57441;2u\x1b[57416u\x1b[97;256u",
        );
        assert_eq!(
            events,
            vec![
                Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
                Event::Key(KeyEvent::new(KeyCode::Char('i'), KeyModifiers::CONTROL)),
                Event::Key(KeyEvent::new(
                    KeyCode::Char('S'),
                    KeyModifiers::CONTROL | KeyModifiers::SHIFT
                )),
                Event::Key(KeyEvent::new(
                    KeyCode::BackTab,
                    KeyModifiers::CONTROL | KeyModifiers::SHIFT
                )),
                Event::Key(KeyEvent::new(KeyCode::Char('A'), KeyModifiers::NONE)),
                Event::Key(KeyEvent::new_with_kind(
                    KeyCode::Char('a'),
                    KeyModifiers::NONE,
                    KeyEventKind::Release,
                )),
                Event::Key(KeyEvent::new(KeyCode::Char(','), KeyModifiers::NONE)),
                Event::Key(KeyEvent::new(
                    KeyCode::Char('a'),
                    KeyModifiers::SHIFT
                        | KeyModifiers::ALT
                        | KeyModifiers::CONTROL
                        | KeyModifiers::SUPER
                        | KeyModifiers::HYPER
                        | KeyModifiers::META,
                )),
            ]
        );
    }

    #[test]
    fn decodes_bracketed_paste_verbatim_across_chunks() {
        let mut parser = VtInputParser::default();
        parser.feed(b"\x1b[200~hello \x1b[<128;1;1M\x1b[20");
        assert!(!parser.has_queued());
        parser.feed(b"1~x");
        assert_eq!(
            parser.pop(),
            Some(Event::Paste("hello \x1b[<128;1;1M".into()))
        );
        assert_eq!(
            parser.pop(),
            Some(Event::Key(KeyEvent::new(
                KeyCode::Char('x'),
                KeyModifiers::NONE
            )))
        );
    }

    #[test]
    fn decodes_utf8_c0_ss3_omitted_csi_params_and_nav_keys() {
        let events =
            drain(b"aA\xe7\x95\x8c\x7f\r\t\x01\x1bOP\x1b[1;3D\x1b[;5D\x1b[2A\x1b[3;5~\x1b[I\x1b[O");
        assert_eq!(
            events,
            vec![
                Event::Key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE)),
                Event::Key(KeyEvent::new(KeyCode::Char('A'), KeyModifiers::NONE)),
                Event::Key(KeyEvent::new(KeyCode::Char('界'), KeyModifiers::NONE)),
                Event::Key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE)),
                Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
                Event::Key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)),
                Event::Key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL)),
                Event::Key(KeyEvent::new(KeyCode::F(1), KeyModifiers::NONE)),
                Event::Key(KeyEvent::new(KeyCode::Left, KeyModifiers::ALT)),
                Event::Key(KeyEvent::new(KeyCode::Left, KeyModifiers::CONTROL)),
                Event::Key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE)),
                Event::Key(KeyEvent::new(KeyCode::Delete, KeyModifiers::CONTROL)),
                Event::FocusGained,
                Event::FocusLost,
            ]
        );
    }

    struct MockBackend {
        chunks: VecDeque<Vec<u8>>,
    }

    impl RawInputBackend for MockBackend {
        fn poll_ready(
            &mut self,
            _timeout: Option<Duration>,
        ) -> io::Result<bool> {
            Ok(!self.chunks.is_empty())
        }

        fn read_into(
            &mut self,
            parser: &mut VtInputParser,
        ) -> io::Result<()> {
            if let Some(chunk) = self.chunks.pop_front() {
                parser.feed(&chunk);
            }
            Ok(())
        }
    }

    #[test]
    fn shared_terminal_input_drains_multi_chunk_sequences_on_zero_timeout() {
        let mut paste = TerminalInput::new(MockBackend {
            chunks: VecDeque::from([b"\x1b[200~part1".to_vec(), b"-part2\x1b[201~".to_vec()]),
        });
        assert!(paste.poll(Duration::ZERO).unwrap());
        assert_eq!(paste.read().unwrap(), Event::Paste("part1-part2".into()));

        let mut split_mouse = TerminalInput::new(MockBackend {
            chunks: VecDeque::from([b"\x1b".to_vec(), b"[<128;5;3M".to_vec()]),
        });
        assert!(split_mouse.poll(Duration::ZERO).unwrap());
        assert_eq!(
            split_mouse.read().unwrap(),
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Back),
                column: 4,
                row: 2,
                modifiers: KeyModifiers::NONE,
            })
        );
    }

    #[test]
    fn decodes_sgr_mouse_motion_and_right_drag() {
        let events = drain(b"\x1b[<35;10;5M\x1b[<39;10;5M\x1b[<34;8;4M");
        assert_eq!(
            events,
            vec![
                Event::Mouse(MouseEvent {
                    kind: MouseEventKind::Moved,
                    column: 9,
                    row: 4,
                    modifiers: KeyModifiers::NONE,
                }),
                Event::Mouse(MouseEvent {
                    kind: MouseEventKind::Moved,
                    column: 9,
                    row: 4,
                    modifiers: KeyModifiers::SHIFT,
                }),
                Event::Mouse(MouseEvent {
                    kind: MouseEventKind::Drag(MouseButton::Right),
                    column: 7,
                    row: 3,
                    modifiers: KeyModifiers::NONE,
                }),
            ]
        );
    }

    #[test]
    fn kitty_key_repeats_do_not_confirm_successive_recovery_dialogs() {
        use std::path::PathBuf;

        use crate::cache::PendingRecovery;
        use crate::cache::RecoveryChoice;
        use crate::cache::RecoveryDialog;
        use crate::cache::RecoveryKeyOutcome;
        use crate::tabs::TabId;

        // When a terminal emits CSI-u event types (press=1, repeat=2,
        // release=3), a fresh press followed by held repeats and release
        // resolves only the first queued recovery dialog, while repeated
        // navigation keys still move the selection on the next dialog.
        let events =
            drain(b"\x1b[100;1:1u\x1b[100;1:2u\x1b[100;1:3u\x1b[1;1:2B\x1b[13;1:2u\x1b[100;2:1u");
        let mut dialog = RecoveryDialog::default();
        dialog.enqueue(
            PendingRecovery {
                tab_id: TabId::for_test(1),
                path: PathBuf::from("one.md"),
                cached_text: "one".into(),
            },
            None,
        );
        dialog.enqueue(
            PendingRecovery {
                tab_id: TabId::for_test(2),
                path: PathBuf::from("two.md"),
                cached_text: "two".into(),
            },
            None,
        );
        dialog.enqueue(
            PendingRecovery {
                tab_id: TabId::for_test(3),
                path: PathBuf::from("three.md"),
                cached_text: "three".into(),
            },
            None,
        );

        let mut choices = Vec::new();
        for event in events {
            if let Event::Key(key) = event
                && let RecoveryKeyOutcome::Choose(choice) = dialog.handle_key(key)
            {
                let popped = dialog.pop_current().unwrap();
                choices.push((popped.path, choice));
            }
        }
        // Only the two fresh presses (`d` and Shift+`D`) confirm choices;
        // repeated `d`, released `d`, and repeated `Enter` are ignored.
        assert_eq!(
            choices,
            vec![
                (PathBuf::from("one.md"), RecoveryChoice::DeleteAndContinue),
                (PathBuf::from("two.md"), RecoveryChoice::DeleteAndContinue),
            ]
        );
        assert!(dialog.is_open());
        assert_eq!(dialog.current_tab_id(), Some(TabId::for_test(3)));
    }
}
