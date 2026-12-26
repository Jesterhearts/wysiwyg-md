mod clipboard;
mod editing;
mod find;
mod images;
mod layout;
mod markdown;
mod render;
mod save_as;
mod selection;
mod tabs;
#[cfg(test)]
mod tests;

use std::cell::OnceCell;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::env;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::io::IsTerminal;
use std::io::Read;
use std::io::Write;
use std::ops::Range;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use std::time::Instant;

use crop::Rope;
use crossterm::event;
use crossterm::event::DisableBracketedPaste;
use crossterm::event::DisableMouseCapture;
use crossterm::event::EnableBracketedPaste;
use crossterm::event::EnableMouseCapture;
use crossterm::event::Event;
use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use crossterm::event::KeyEventKind;
use crossterm::event::KeyModifiers;
use crossterm::event::KeyboardEnhancementFlags;
use crossterm::event::MouseButton;
use crossterm::event::MouseEventKind;
use crossterm::event::PopKeyboardEnhancementFlags;
use crossterm::event::PushKeyboardEnhancementFlags;
use crossterm::execute;
use ratatui::DefaultTerminal;
use selection::Clicks;
use selection::DragAction;
use selection::DragScroll;
use selection::ScrollBounds;
use selection::ScrollDirection;
use selection::Selection;
use tabs::Tab;
use unicode_segmentation::GraphemeCursor;
use unicode_segmentation::UnicodeSegmentation;

const ENABLE_SHIFT_CLICK: &str = "\x1b[>1s";
const DISABLE_SHIFT_CLICK: &str = "\x1b[>0s";

struct EnableShiftClick;

impl crossterm::Command for EnableShiftClick {
    fn write_ansi(
        &self,
        f: &mut impl std::fmt::Write,
    ) -> std::fmt::Result {
        f.write_str(ENABLE_SHIFT_CLICK)
    }

    #[cfg(windows)]
    fn execute_winapi(&self) -> io::Result<()> {
        Ok(())
    }
}

struct DisableShiftClick;

impl crossterm::Command for DisableShiftClick {
    fn write_ansi(
        &self,
        f: &mut impl std::fmt::Write,
    ) -> std::fmt::Result {
        f.write_str(DISABLE_SHIFT_CLICK)
    }

    #[cfg(windows)]
    fn execute_winapi(&self) -> io::Result<()> {
        Ok(())
    }
}

struct Capture {
    kitty_graphics: bool,
    keyboard_enhancement: bool,
}

impl Drop for Capture {
    fn drop(&mut self) {
        if self.kitty_graphics {
            let _ = images::write_delete_all(&mut io::stdout());
        }
        if self.keyboard_enhancement {
            let _ = execute!(io::stdout(), PopKeyboardEnhancementFlags);
        }
        let _ = execute!(
            io::stdout(),
            DisableShiftClick,
            DisableMouseCapture,
            DisableBracketedPaste,
            crossterm::cursor::Show
        );
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TerminalCapabilities {
    sizing: bool,
    graphics: bool,
}

impl TerminalCapabilities {
    const PLAIN: Self = Self {
        sizing: false,
        graphics: false,
    };
}

const USAGE: &str = concat!(env!("CARGO_PKG_NAME"), " [--kitty|--plain] [FILE|- ...]");

#[derive(Debug, PartialEq)]
enum Input {
    File(PathBuf),
    Stdin,
}

#[derive(Debug, PartialEq)]
enum CliAction {
    Help,
    Open {
        kitty: Option<bool>,
        inputs: Vec<Input>,
    },
}

fn parse_args(args: impl IntoIterator<Item = OsString>) -> io::Result<CliAction> {
    let mut kitty = None;
    let mut inputs = Vec::new();
    let mut literal = false;
    for arg in args {
        if literal {
            inputs.push(Input::File(PathBuf::from(arg)));
            continue;
        }
        match arg.to_str() {
            Some("--") => literal = true,
            Some("-") => inputs.push(Input::Stdin),
            Some("--kitty") => kitty = Some(true),
            Some("--plain") => kitty = Some(false),
            Some("-h" | "--help") => return Ok(CliAction::Help),
            _ if arg.to_string_lossy().starts_with('-') => {
                return Err(io::Error::other(format!("Usage: {USAGE}")));
            }
            _ => inputs.push(Input::File(PathBuf::from(arg))),
        }
    }
    Ok(CliAction::Open { kitty, inputs })
}

fn read_stdin() -> io::Result<String> {
    let mut text = String::new();
    io::stdin().read_to_string(&mut text)?;
    Ok(text)
}

fn run_editor(
    tabs: Vec<Tab>,
    kitty: Option<bool>,
) -> io::Result<()> {
    let mut terminal = match ratatui::try_init() {
        Ok(terminal) => terminal,
        Err(err) => {
            let _ = ratatui::try_restore();
            return Err(err);
        }
    };
    let (caps, late_probe_filter) = match kitty {
        Some(true) => (
            TerminalCapabilities {
                sizing: true,
                graphics: true,
            },
            None,
        ),
        Some(false) => (TerminalCapabilities::PLAIN, None),
        None => detect_kitty_capabilities(),
    };
    let result = edit(&mut terminal, tabs, caps, late_probe_filter);
    ratatui::restore();
    result
}

fn main() -> io::Result<()> {
    let CliAction::Open { kitty, inputs } = parse_args(env::args_os().skip(1))? else {
        println!(
            "{USAGE}\nOpen each file in a tab, or read piped stdin. Use - to read stdin \
             explicitly.\nDefault file: untitled.md\nCtrl-T opens a new tab. Ctrl-O opens a file. \
             Ctrl-N and Ctrl-P switch tabs. Ctrl-W closes a tab.\nCtrl-C copies. Ctrl-X cuts. \
             Ctrl-V pastes. Ctrl-R reloads. Ctrl-F finds. Ctrl-H replaces.\nCtrl-B bolds. Ctrl-I \
             italicizes. Ctrl-E codes. Ctrl-K links. Ctrl-1..6 set headings.\nCtrl-Z undoes. \
             Ctrl-Y redoes. Ctrl-S saves. Ctrl-Shift-S saves as. Ctrl-Q quits."
        );
        return Ok(());
    };
    let tabs = initial_tabs(inputs, io::stdin().is_terminal(), read_stdin)?;
    run_editor(tabs, kitty)
}

fn initial_tabs(
    mut inputs: Vec<Input>,
    stdin_is_terminal: bool,
    read_stdin: impl FnOnce() -> io::Result<String>,
) -> io::Result<Vec<Tab>> {
    if inputs.is_empty() {
        if stdin_is_terminal {
            inputs.push(Input::File(PathBuf::from("untitled.md")));
        } else {
            inputs.push(Input::Stdin);
        }
    }
    let mut seen_paths = HashSet::new();
    let mut seen_stdin = false;
    let mut read_stdin = Some(read_stdin);
    let mut tabs = Vec::new();
    for input in inputs {
        match input {
            Input::Stdin => {
                if seen_stdin {
                    continue;
                }
                seen_stdin = true;
                let text = read_stdin.take().expect("stdin is read at most once")()
                    .map_err(|e| io::Error::new(e.kind(), format!("stdin: {e}")))?;
                tabs.push(Tab::from_stdin(Document::from_stdin(text)));
            }
            Input::File(path) => {
                // Keep the first spelling for display and relative links.
                let key = startup_path_key(&path);
                if !seen_paths.insert(key) {
                    continue;
                }
                let document = match fs::read_to_string(&path) {
                    Ok(text) => Document::new(text),
                    Err(e) if e.kind() == io::ErrorKind::NotFound => Document::untitled(),
                    Err(e) => {
                        return Err(io::Error::new(e.kind(), format!("{}: {e}", path.display())));
                    }
                };
                tabs.push(Tab::new(path, document));
            }
        }
    }
    Ok(tabs)
}

fn startup_path_key(path: &Path) -> PathBuf {
    if let Ok(existing) = path.canonicalize() {
        return existing;
    }
    // A new file may have been named through two paths to the same directory.
    if let (Some(parent), Some(name)) = (path.parent(), path.file_name()) {
        let directory = if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        };
        if let Ok(directory) = directory.canonicalize() {
            return directory.join(name);
        }
    }
    path.to_owned()
}

#[cfg(any(unix, test))]
fn kitty_graphics_probe_reply(data: &[u8]) -> Option<bool> {
    let body = std::str::from_utf8(data).ok()?;
    let rest = body.strip_prefix('G')?;
    let (header, payload) = rest.split_once(';')?;
    if !header.split(',').any(|kv| kv == "i=31") {
        return None;
    }
    Some(payload == "OK")
}

#[cfg(test)]
fn is_kitty_graphics_probe_ok(data: &[u8]) -> bool {
    kitty_graphics_probe_reply(data) == Some(true)
}

#[cfg(any(unix, test))]
#[derive(Default)]
struct CapabilityProbeActor {
    sizing: bool,
    graphics: bool,
    saw_cpr: bool,
    saw_probe_reply: bool,
}

#[cfg(any(unix, test))]
impl vtparse::VTActor for CapabilityProbeActor {
    fn print(
        &mut self,
        _b: char,
    ) {
    }

    fn execute_c0_or_c1(
        &mut self,
        _control: u8,
    ) {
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
        _intermediates: &[u8],
        _ignored_excess_intermediates: bool,
        _byte: u8,
    ) {
    }

    fn osc_dispatch(
        &mut self,
        _params: &[&[u8]],
    ) {
    }

    fn csi_dispatch(
        &mut self,
        params: &[vtparse::CsiParam],
        parameters_truncated: bool,
        byte: u8,
    ) {
        if byte == b'R'
            && !parameters_truncated
            && let [
                vtparse::CsiParam::Integer(row),
                vtparse::CsiParam::P(b';'),
                vtparse::CsiParam::Integer(col),
            ] = params
        {
            self.saw_cpr = true;
            self.sizing = *row == 1 && *col == 3;
        }
    }

    fn apc_dispatch(
        &mut self,
        data: Vec<u8>,
    ) {
        if let Some(supported) = kitty_graphics_probe_reply(&data) {
            self.saw_probe_reply = true;
            if supported {
                self.graphics = true;
            }
        }
    }
}

fn is_kitty_header_prefix(s: &str) -> bool {
    let Some(rest) = s.strip_prefix('G') else {
        return s.is_empty();
    };
    if rest.is_empty() {
        return true;
    }
    let mut parts = rest.split(',').peekable();
    while let Some(part) = parts.next() {
        let is_last = parts.peek().is_none();
        if part.is_empty() {
            return is_last;
        }
        let bytes = part.as_bytes();
        if !bytes[0].is_ascii_alphabetic() {
            return false;
        }
        if bytes.len() == 1 {
            return is_last;
        }
        if bytes[1] != b'=' {
            return false;
        }
        if bytes.len() == 2 {
            return is_last;
        }
        if !bytes[2..].iter().all(u8::is_ascii_digit) {
            return false;
        }
    }
    true
}

fn has_probe_id_header(s: &str) -> bool {
    is_kitty_header_prefix(s)
        && !s.ends_with([',', '='])
        && s.strip_prefix('G')
            .is_some_and(|hdr| hdr.split(',').any(|kv| kv == "i=31"))
}

#[derive(Default)]
#[cfg_attr(not(any(unix, test)), allow(dead_code))]
enum LateProbeState {
    #[default]
    Idle,
    /// `vtparse` timed out right after a bare `\x1b`; if `[` or `_` arrives
    /// immediately after handoff, finish consuming the partial CSI/APC reply.
    PendingPartialEsc {
        expires_at: Instant,
    },
    /// `vtparse` timed out after consuming `\x1b` of ST (`\x1b\\`); swallow
    /// the trailing `\` if it arrives shortly after handoff.
    PendingStBackslash {
        expires_at: Instant,
    },
    /// `vtparse` timed out mid-CSI (for example `\x1b[1;3` before `R`);
    /// swallow the remaining CSI bytes through its final byte.
    PendingCsi {
        expires_at: Instant,
    },
    AfterEsc {
        expires_at: Instant,
    },
    Tentative {
        pending: Vec<Event>,
        header: String,
        need_g: bool,
        flush_at: Option<Instant>,
    },
    InConfirmedBody {
        body: String,
        body_len: usize,
        saw_esc: bool,
        expires_at: Instant,
    },
}

impl LateProbeState {
    fn flush_at(&self) -> Option<Instant> {
        match self {
            Self::Tentative { flush_at, .. } => *flush_at,
            Self::Idle
            | Self::PendingPartialEsc { .. }
            | Self::PendingStBackslash { .. }
            | Self::PendingCsi { .. }
            | Self::AfterEsc { .. }
            | Self::InConfirmedBody { .. } => None,
        }
    }
}

/// Active when the startup graphics probe has not yet received a reply or when
/// `vtparse` timed out mid-sequence, so trailing protocol bytes arriving via
/// Crossterm are discarded instead of editing the document.
#[derive(Default)]
struct LateProbeFilter {
    buffered: VecDeque<Event>,
    state: LateProbeState,
    active: bool,
    split_esc_deadline: Option<Instant>,
}

impl LateProbeFilter {
    #[cfg(any(unix, test))]
    fn new() -> Self {
        Self {
            buffered: VecDeque::new(),
            state: LateProbeState::Idle,
            active: true,
            split_esc_deadline: Some(Instant::now() + Duration::from_secs(2)),
        }
    }

    #[cfg(any(unix, test))]
    fn from_partial_probe(
        tail: &[u8],
        awaiting_apc: bool,
    ) -> Self {
        let now = Instant::now();
        let mut filter = Self {
            buffered: VecDeque::new(),
            state: LateProbeState::Idle,
            active: awaiting_apc,
            split_esc_deadline: awaiting_apc.then(|| now + Duration::from_secs(2)),
        };
        let last_st = tail
            .windows(2)
            .rposition(|w| w == b"\x1b\\")
            .map(|p| p + 2)
            .max(tail.iter().rposition(|&b| b == 0x9c).map(|p| p + 1));
        let tail = match last_st {
            Some(end) => &tail[end..],
            None => tail,
        };
        let last_apc = tail.windows(2).rposition(|w| w == b"\x1b_");
        let last_csi = tail.windows(2).rposition(|w| w == b"\x1b[");
        if let Some(pos) = last_csi
            && last_apc.is_none_or(|apc_pos| pos > apc_pos)
        {
            filter.state = LateProbeState::PendingCsi {
                expires_at: now + Duration::from_millis(250),
            };
            return filter;
        }
        if let Some(pos) = last_apc {
            let after = &tail[pos + 2..];
            if let Ok(text) = std::str::from_utf8(after) {
                let (body, ends_esc) = match text.strip_suffix('\x1b') {
                    Some(stripped) => (stripped, true),
                    None => (text, false),
                };
                if ends_esc && !awaiting_apc {
                    // `vtparse` already dispatched the complete APC on `\x1b`
                    // and only the trailing `\` of ST remains.
                    filter.state = LateProbeState::PendingStBackslash {
                        expires_at: now + Duration::from_millis(250),
                    };
                    return filter;
                }
                if let Some((hdr, payload)) = body.split_once(';') {
                    if has_probe_id_header(hdr) {
                        filter.state = LateProbeState::InConfirmedBody {
                            body: payload.chars().take(16).collect(),
                            body_len: payload.len(),
                            saw_esc: ends_esc,
                            expires_at: now + Duration::from_millis(250),
                        };
                        return filter;
                    }
                } else if !ends_esc {
                    if body.is_empty() {
                        filter.state = LateProbeState::Tentative {
                            pending: Vec::new(),
                            header: String::new(),
                            need_g: true,
                            flush_at: None,
                        };
                        return filter;
                    }
                    if is_kitty_header_prefix(body) {
                        filter.state = LateProbeState::Tentative {
                            pending: Vec::new(),
                            header: body.to_owned(),
                            need_g: false,
                            flush_at: None,
                        };
                        return filter;
                    }
                }
            }
        } else if tail.ends_with(b"\x1b") {
            filter.state = LateProbeState::PendingPartialEsc {
                expires_at: now + Duration::from_millis(250),
            };
        }
        filter
    }

    fn ignored_event() -> Event {
        Event::Key(KeyEvent::new_with_kind(
            KeyCode::Null,
            KeyModifiers::NONE,
            KeyEventKind::Release,
        ))
    }

    fn within_split_esc_window(
        &mut self,
        now: Instant,
    ) -> bool {
        if !self.active {
            self.split_esc_deadline = None;
            return false;
        }
        match self.split_esc_deadline {
            Some(deadline) if now < deadline => true,
            Some(_) => {
                self.split_esc_deadline = None;
                false
            }
            None => false,
        }
    }

    fn poll<P>(
        &self,
        timeout: Duration,
        mut raw_poll: P,
    ) -> io::Result<bool>
    where
        P: FnMut(Duration) -> io::Result<bool>,
    {
        if !self.buffered.is_empty() {
            return Ok(true);
        }
        if let Some(flush_at) = self.state.flush_at() {
            let remaining = flush_at.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(true);
            }
            let wait = timeout.min(remaining);
            if raw_poll(wait)? {
                return Ok(true);
            }
            return Ok(Instant::now() >= flush_at);
        }
        raw_poll(timeout)
    }

    fn read<P, R>(
        &mut self,
        mut raw_poll: P,
        mut raw_read: R,
    ) -> io::Result<Event>
    where
        P: FnMut(Duration) -> io::Result<bool>,
        R: FnMut() -> io::Result<Event>,
    {
        if let Some(ev) = self.buffered.pop_front() {
            return Ok(ev);
        }
        if let Some(flush_at) = self.state.flush_at() {
            let remaining = flush_at.saturating_duration_since(Instant::now());
            if remaining.is_zero() || !raw_poll(remaining)? {
                if let LateProbeState::Tentative { pending, .. } = std::mem::take(&mut self.state) {
                    self.buffered.extend(pending);
                }
                return Ok(self
                    .buffered
                    .pop_front()
                    .unwrap_or_else(Self::ignored_event));
            }
        }
        let ev = raw_read()?;
        Ok(self.feed(ev, Instant::now()))
    }

    fn feed(
        &mut self,
        event: Event,
        now: Instant,
    ) -> Event {
        if !self.active && matches!(self.state, LateProbeState::Idle) {
            return event;
        }
        let is_release =
            |ev: &Event| matches!(ev, Event::Key(k) if k.kind == KeyEventKind::Release);
        let is_alt_underscore = |ev: &Event| {
            matches!(
                ev,
                Event::Key(k)
                    if k.kind != KeyEventKind::Release
                        && k.code == KeyCode::Char('_')
                        && k.modifiers.contains(KeyModifiers::ALT)
            )
        };
        let is_bare_esc = |ev: &Event| {
            matches!(
                ev,
                Event::Key(k)
                    if k.kind != KeyEventKind::Release
                        && k.code == KeyCode::Esc
                        && k.modifiers.is_empty()
            )
        };
        let plain_char = |ev: &Event| match ev {
            Event::Key(k)
                if k.kind != KeyEventKind::Release
                    && !k
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                match k.code {
                    KeyCode::Char(c) => Some(c),
                    _ => None,
                }
            }
            _ => None,
        };

        match std::mem::take(&mut self.state) {
            LateProbeState::Idle => {
                if is_alt_underscore(&event) {
                    self.state = LateProbeState::Tentative {
                        pending: vec![event],
                        header: String::new(),
                        need_g: true,
                        flush_at: None,
                    };
                    Self::ignored_event()
                } else if is_bare_esc(&event) && self.within_split_esc_window(now) {
                    self.state = LateProbeState::AfterEsc {
                        expires_at: now + Duration::from_millis(250),
                    };
                    event
                } else {
                    event
                }
            }
            LateProbeState::PendingPartialEsc { expires_at } => {
                if is_release(&event) || matches!(event, Event::Resize(..)) {
                    if now < expires_at {
                        self.state = LateProbeState::PendingPartialEsc { expires_at };
                    }
                    return event;
                }
                if now < expires_at {
                    if plain_char(&event) == Some('[') {
                        self.state = LateProbeState::PendingCsi {
                            expires_at: now + Duration::from_millis(250),
                        };
                        return Self::ignored_event();
                    }
                    if self.active && plain_char(&event) == Some('_') {
                        self.state = LateProbeState::Tentative {
                            pending: Vec::new(),
                            header: String::new(),
                            need_g: true,
                            flush_at: None,
                        };
                        return Self::ignored_event();
                    }
                }
                self.feed(event, now)
            }
            LateProbeState::PendingStBackslash { expires_at } => {
                if is_release(&event) || matches!(event, Event::Resize(..)) {
                    if now < expires_at {
                        self.state = LateProbeState::PendingStBackslash { expires_at };
                    }
                    return event;
                }
                if now < expires_at && plain_char(&event) == Some('\\') {
                    return Self::ignored_event();
                }
                self.feed(event, now)
            }
            LateProbeState::PendingCsi { expires_at } => {
                if is_release(&event) || matches!(event, Event::Resize(..)) {
                    if now < expires_at {
                        self.state = LateProbeState::PendingCsi { expires_at };
                    }
                    return event;
                }
                if now < expires_at
                    && let Some(ch) = plain_char(&event)
                    && ch.is_ascii()
                {
                    let b = ch as u8;
                    if (0x20..=0x3f).contains(&b) {
                        self.state = LateProbeState::PendingCsi {
                            expires_at: now + Duration::from_millis(250),
                        };
                        return Self::ignored_event();
                    }
                    if (0x40..=0x7e).contains(&b) {
                        return Self::ignored_event();
                    }
                }
                self.feed(event, now)
            }
            LateProbeState::AfterEsc { expires_at } => {
                if is_release(&event) || matches!(event, Event::Resize(..)) {
                    if now < expires_at {
                        self.state = LateProbeState::AfterEsc { expires_at };
                    }
                    return event;
                }
                if now < expires_at && plain_char(&event) == Some('_') {
                    self.state = LateProbeState::Tentative {
                        pending: vec![event],
                        header: String::new(),
                        need_g: true,
                        flush_at: Some(now + Duration::from_millis(250)),
                    };
                    return Self::ignored_event();
                }
                if is_alt_underscore(&event) {
                    self.state = LateProbeState::Tentative {
                        pending: vec![event],
                        header: String::new(),
                        need_g: true,
                        flush_at: None,
                    };
                    return Self::ignored_event();
                }
                if is_bare_esc(&event) && self.within_split_esc_window(now) {
                    self.state = LateProbeState::AfterEsc {
                        expires_at: now + Duration::from_millis(250),
                    };
                }
                event
            }
            LateProbeState::Tentative {
                mut pending,
                mut header,
                need_g,
                flush_at,
            } => {
                if is_release(&event) || matches!(event, Event::Resize(..)) {
                    self.state = LateProbeState::Tentative {
                        pending,
                        header,
                        need_g,
                        flush_at,
                    };
                    return event;
                }
                if let Some(ch) = plain_char(&event)
                    && pending.len() < 64
                {
                    if need_g && ch == 'G' {
                        header.push('G');
                        pending.push(event);
                        let next_flush = flush_at.map(|_| now + Duration::from_millis(250));
                        self.state = LateProbeState::Tentative {
                            pending,
                            header,
                            need_g: false,
                            flush_at: next_flush,
                        };
                        return Self::ignored_event();
                    }
                    if !need_g && ch == ';' && has_probe_id_header(&header) {
                        self.state = LateProbeState::InConfirmedBody {
                            body: String::new(),
                            body_len: 0,
                            saw_esc: false,
                            expires_at: now + Duration::from_millis(250),
                        };
                        return Self::ignored_event();
                    }
                    if !need_g {
                        header.push(ch);
                        if is_kitty_header_prefix(&header) {
                            pending.push(event);
                            let next_flush = if flush_at.is_some() && !header.contains('=') {
                                Some(now + Duration::from_millis(250))
                            } else {
                                None
                            };
                            self.state = LateProbeState::Tentative {
                                pending,
                                header,
                                need_g: false,
                                flush_at: next_flush,
                            };
                            return Self::ignored_event();
                        }
                    }
                }
                let mut iter = pending.into_iter();
                if let Some(first) = iter.next() {
                    self.buffered.extend(iter);
                    if self.active && is_alt_underscore(&event) {
                        self.state = LateProbeState::Tentative {
                            pending: vec![event],
                            header: String::new(),
                            need_g: true,
                            flush_at: None,
                        };
                    } else {
                        if is_bare_esc(&event) && self.within_split_esc_window(now) {
                            self.state = LateProbeState::AfterEsc {
                                expires_at: now + Duration::from_millis(250),
                            };
                        }
                        self.buffered.push_back(event);
                    }
                    first
                } else if self.active && is_alt_underscore(&event) {
                    self.state = LateProbeState::Tentative {
                        pending: vec![event],
                        header: String::new(),
                        need_g: true,
                        flush_at: None,
                    };
                    Self::ignored_event()
                } else {
                    if is_bare_esc(&event) && self.within_split_esc_window(now) {
                        self.state = LateProbeState::AfterEsc {
                            expires_at: now + Duration::from_millis(250),
                        };
                    }
                    event
                }
            }
            LateProbeState::InConfirmedBody {
                mut body,
                body_len,
                saw_esc,
                expires_at,
            } => {
                if is_release(&event) || matches!(event, Event::Resize(..)) {
                    if now < expires_at {
                        self.state = LateProbeState::InConfirmedBody {
                            body,
                            body_len,
                            saw_esc,
                            expires_at,
                        };
                    }
                    return event;
                }
                if now >= expires_at {
                    return self.feed(event, now);
                }
                if saw_esc {
                    if plain_char(&event) == Some('\\') {
                        self.active = false;
                        self.split_esc_deadline = None;
                        return Self::ignored_event();
                    }
                    return self.feed(event, now);
                }
                if let Event::Key(k) = event {
                    if (k.code == KeyCode::Char('\\') && k.modifiers.contains(KeyModifiers::ALT))
                        || k.code == KeyCode::Char('\u{9c}')
                    {
                        self.active = false;
                        self.split_esc_deadline = None;
                        return Self::ignored_event();
                    }
                    if k.code == KeyCode::Esc && k.modifiers.is_empty() {
                        self.state = LateProbeState::InConfirmedBody {
                            body,
                            body_len,
                            saw_esc: true,
                            expires_at: now + Duration::from_millis(250),
                        };
                        return Self::ignored_event();
                    }
                    // A Kitty `OK` reply has no payload characters after `OK`.
                    // If a printable character arrives after `OK` (for example
                    // when Crossterm silently dropped a raw 0x9c C1 ST byte),
                    // end the reply and deliver the typed character.
                    if body == "OK" {
                        self.active = false;
                        self.split_esc_deadline = None;
                        return event;
                    }
                    if let KeyCode::Char(c) = k.code
                        && (c.is_ascii_graphic() || c == ' ')
                        && !k
                            .modifiers
                            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                        && body_len < 256
                    {
                        if body.len() < 16 {
                            body.push(c);
                        }
                        self.state = LateProbeState::InConfirmedBody {
                            body,
                            body_len: body_len + 1,
                            saw_esc: false,
                            expires_at: now + Duration::from_millis(250),
                        };
                        return Self::ignored_event();
                    }
                }
                event
            }
        }
    }
}

#[cfg(unix)]
fn detect_kitty_capabilities() -> (TerminalCapabilities, Option<LateProbeFilter>) {
    use std::os::fd::AsFd;

    use rustix::event::PollFd;
    use rustix::event::PollFlags;
    use rustix::event::Timespec;

    let stdin = io::stdin();
    let tty_file: Option<fs::File> = if stdin.is_terminal() {
        None
    } else {
        // On macOS, `poll()` does not support `/dev/tty`; fall back to text
        // sizing detection via Crossterm without sending a graphics APC query.
        #[cfg(target_os = "macos")]
        {
            return (detect_text_sizing_only(), None);
        }
        #[cfg(not(target_os = "macos"))]
        {
            fs::File::open("/dev/tty").ok()
        }
    };
    let fd = match &tty_file {
        Some(file) => file.as_fd(),
        None if stdin.is_terminal() => stdin.as_fd(),
        None => return (TerminalCapabilities::PLAIN, None),
    };

    // Measure OSC 66 text-sizing advance and query Kitty graphics support in a
    // single round-trip before Crossterm initializes its event reader. Reading
    // one byte at a time stops immediately on the trailing CPR (`R`) byte so
    // any keyboard input arriving right after the probe stays in the terminal
    // buffer for Crossterm.
    let probe = b"\x1b[H\x1b]66;s=2;X\x1b\\\x1b_Gi=31,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\\x1b[6n";
    let mut out = io::stdout();
    if out.write_all(probe).is_err() || out.flush().is_err() {
        return (TerminalCapabilities::PLAIN, None);
    }

    // Match `crossterm::cursor::position()`'s 2-second timeout so slow SSH
    // links finish probing cleanly; local terminals exit as soon as CPR arrives
    // (typically ~1 ms). If a sequence is mid-flight at the deadline, allow a
    // short bounded grace period so `vtparse` finishes consuming it instead of
    // leaving trailing protocol bytes for Crossterm.
    let deadline = Instant::now() + Duration::from_millis(2000);
    let mut seq_deadline: Option<Instant> = None;
    let mut parser = vtparse::VTParser::new();
    let mut actor = CapabilityProbeActor::default();
    let mut byte = [0u8; 1];
    let mut total_bytes = 0usize;
    let mut partial_seq = Vec::new();
    const MAX_PROBE_BYTES: usize = 8192;

    while !(actor.saw_cpr && parser.is_ground()) && total_bytes < MAX_PROBE_BYTES {
        let active_deadline = if parser.is_ground() {
            deadline
        } else {
            deadline.max(seq_deadline.unwrap_or(deadline))
        };
        let remaining = active_deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        let ts = Timespec {
            tv_sec: remaining.as_secs() as _,
            tv_nsec: remaining.subsec_nanos() as _,
        };
        let mut fds = [PollFd::new(&fd, PollFlags::IN)];
        match rustix::event::poll(&mut fds, Some(&ts)) {
            Ok(0) => break,
            Ok(_) => {
                let revents = fds[0].revents();
                if revents.intersects(PollFlags::ERR | PollFlags::HUP | PollFlags::NVAL)
                    && !revents.contains(PollFlags::IN)
                {
                    break;
                }
                match rustix::io::read(fd, &mut byte) {
                    Ok(0) => break,
                    Ok(n) => {
                        total_bytes += n;
                        if partial_seq.len() < 256 {
                            partial_seq.extend_from_slice(&byte[..n]);
                        }
                        parser.parse(&byte[..n], &mut actor);
                        if parser.is_ground() {
                            partial_seq.clear();
                        }
                        seq_deadline = (!parser.is_ground())
                            .then(|| Instant::now() + Duration::from_millis(500));
                    }
                    Err(rustix::io::Errno::INTR) => continue,
                    Err(_) => break,
                }
            }
            Err(rustix::io::Errno::INTR) => continue,
            Err(_) => break,
        }
    }

    let late_filter = (!actor.saw_probe_reply || !parser.is_ground()).then(|| {
        if parser.is_ground() {
            LateProbeFilter::new()
        } else {
            LateProbeFilter::from_partial_probe(&partial_seq, !actor.saw_probe_reply)
        }
    });
    (
        TerminalCapabilities {
            sizing: actor.sizing,
            graphics: actor.graphics,
        },
        late_filter,
    )
}

#[cfg(any(not(unix), target_os = "macos"))]
fn detect_text_sizing_only() -> TerminalCapabilities {
    let probe = b"\x1b[H\x1b]66;s=2;X\x1b\\";
    let mut out = io::stdout();
    if out.write_all(probe).is_err() || out.flush().is_err() {
        return TerminalCapabilities::PLAIN;
    }
    let sizing = matches!(crossterm::cursor::position(), Ok((2, 0)));
    TerminalCapabilities {
        sizing,
        graphics: false,
    }
}

#[cfg(not(unix))]
fn detect_kitty_capabilities() -> (TerminalCapabilities, Option<LateProbeFilter>) {
    (detect_text_sizing_only(), None)
}

#[derive(Debug, PartialEq)]
enum SaveOutcome {
    Saved,
    Conflict(String),
}

fn save(
    path: &Path,
    text: &Rope,
    saved: Option<&Rope>,
    confirmed: Option<&str>,
) -> io::Result<SaveOutcome> {
    let exists = path.try_exists()?;
    let target = if exists {
        path.canonicalize()?
    } else {
        path.to_owned()
    };
    let directory = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut builder = tempfile::Builder::new();
    #[cfg(unix)]
    if !exists {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o666));
    }
    let mut file = builder.tempfile_in(directory)?;
    for chunk in text.chunks() {
        file.write_all(chunk.as_bytes())?;
    }
    if exists {
        file.as_file()
            .set_permissions(fs::metadata(&target)?.permissions())?;
    }
    file.as_file().sync_all()?;
    if !exists {
        file.persist_noclobber(target)?;
        return Ok(SaveOutcome::Saved);
    }

    // Check after syncing to minimize the time between comparison and rename.
    let disk = fs::read_to_string(&target)?;
    if !saved.is_some_and(|previous| previous == disk.as_str())
        && confirmed != Some(disk.as_str())
        && text != disk.as_str()
    {
        return Ok(SaveOutcome::Conflict(disk));
    }
    file.persist(target)?;
    Ok(SaveOutcome::Saved)
}

const HISTORY_LIMIT: usize = 1000;
const TYPING_PAUSE: Duration = Duration::from_millis(750);

use editing::EditDelta;

struct Change {
    before: Rope,
    selection: Selection,
    after: Rope,
    after_selection: Selection,
    deltas: Vec<EditDelta>,
}

enum History {
    Undo,
    Redo,
}

struct Document {
    text: Rope,
    saved: Option<Rope>,
    clean: Rope,
    undo: VecDeque<Change>,
    redo: Vec<Change>,
    last_typed: Option<Instant>,
    source: OnceCell<String>,
    markdown: OnceCell<markdown::Preview>,
}

impl Document {
    fn untitled() -> Self {
        Self::from_stdin(String::new())
    }

    fn from_stdin(source: String) -> Self {
        Self {
            saved: None,
            ..Self::new(source)
        }
    }

    fn new(source: String) -> Self {
        let text = Rope::from(source.as_str());
        Self {
            saved: Some(text.clone()),
            clean: text.clone(),
            text,
            undo: VecDeque::new(),
            redo: Vec::new(),
            last_typed: None,
            source: OnceCell::from(source),
            markdown: OnceCell::new(),
        }
    }

    fn source(&self) -> &str {
        self.source.get_or_init(|| self.text.to_string())
    }

    fn preview(
        &self,
        syntax: &mut markdown::SyntaxCache,
    ) -> &markdown::Preview {
        self.markdown
            .get_or_init(|| markdown::Preview::new(self.source(), syntax))
    }

    fn details_blocks_if_present(
        &self,
        syntax: &mut markdown::SyntaxCache,
    ) -> Vec<markdown::DetailsBlock> {
        if let Some(preview) = self.markdown.get() {
            return preview.details_blocks();
        }
        let has_frontmatter = self
            .text
            .chunks()
            .next()
            .is_some_and(|c| c.starts_with("---"));
        if has_frontmatter || self.text.chunks().any(|c| c.contains('<')) {
            return self.preview(syntax).details_blocks();
        }
        Vec::new()
    }

    fn save(
        &mut self,
        path: &Path,
        confirmed: Option<&str>,
    ) -> io::Result<SaveOutcome> {
        self.save_with_baseline(path, true, confirmed)
    }

    fn save_as(
        &mut self,
        path: &Path,
        confirmed: Option<&str>,
    ) -> io::Result<SaveOutcome> {
        self.save_with_baseline(path, false, confirmed)
    }

    fn save_with_baseline(
        &mut self,
        path: &Path,
        use_saved: bool,
        confirmed: Option<&str>,
    ) -> io::Result<SaveOutcome> {
        self.last_typed = None;
        let baseline = use_saved.then_some(self.saved.as_ref()).flatten();
        let outcome = save(path, &self.text, baseline, confirmed)?;
        if outcome == SaveOutcome::Saved {
            self.saved = Some(self.text.clone());
            self.clean = self.text.clone();
        }
        Ok(outcome)
    }

    fn dirty(&self) -> bool {
        self.text != self.clean
    }

    #[cfg(test)]
    fn restore(
        &mut self,
        direction: History,
    ) -> Option<Selection> {
        self.restore_with_deltas(direction)
            .map(|(selection, _)| selection)
    }

    fn restore_with_deltas(
        &mut self,
        direction: History,
    ) -> Option<(Selection, Vec<EditDelta>)> {
        self.last_typed = None;
        let (selection, adjustments) = match direction {
            History::Undo => {
                let change = self.undo.pop_back()?;
                self.text = change.before.clone();
                let selection = change.selection;
                let mut shift: isize = 0;
                let mut adjustments = Vec::with_capacity(change.deltas.len());
                for d in &change.deltas {
                    let after_start = d.start.saturating_add_signed(shift);
                    adjustments.push(EditDelta {
                        start: after_start,
                        removed_len: d.inserted_len,
                        inserted_len: d.removed_len,
                    });
                    shift += d.inserted_len as isize - d.removed_len as isize;
                }
                adjustments.reverse();
                self.redo.push(change);
                (selection, adjustments)
            }
            History::Redo => {
                let change = self.redo.pop()?;
                self.text = change.after.clone();
                let selection = change.after_selection;
                let adjustments = change.deltas.iter().rev().cloned().collect();
                self.undo.push_back(change);
                (selection, adjustments)
            }
        };
        self.source.take();
        self.markdown.take();
        Some((selection, adjustments))
    }

    fn replace(
        &mut self,
        selection: Selection,
        range: Range<usize>,
        insert: &str,
        typed_at: Option<Instant>,
    ) -> usize {
        self.replace_with_selection(selection, range, insert, None, typed_at)
            .cursor
    }

    fn replace_with_deltas(
        &mut self,
        selection: Selection,
        range: Range<usize>,
        insert: &str,
        deltas: Vec<EditDelta>,
    ) -> usize {
        self.replace_inner(selection, range, insert, None, None, Some(deltas))
            .cursor
    }

    fn replace_with_selection_and_deltas(
        &mut self,
        selection: Selection,
        range: Range<usize>,
        insert: &str,
        after_selection: Option<Selection>,
        deltas: Vec<EditDelta>,
    ) -> Selection {
        self.replace_inner(
            selection,
            range,
            insert,
            after_selection,
            None,
            Some(deltas),
        )
    }

    fn snap_selection(
        &self,
        sel: Selection,
    ) -> Selection {
        let len = self.text.byte_len();
        let a = sel.anchor.min(len);
        let c = sel.cursor.min(len);
        if a == c {
            return Selection::at(self.snap_cursor(c));
        }
        if a < c {
            Selection {
                anchor: self.snap_boundary(a, false),
                cursor: self.snap_boundary(c, true),
                drag_reveal: None,
            }
        } else {
            Selection {
                anchor: self.snap_boundary(a, true),
                cursor: self.snap_boundary(c, false),
                drag_reveal: None,
            }
        }
    }

    fn replace_with_selection(
        &mut self,
        selection: Selection,
        range: Range<usize>,
        insert: &str,
        after_selection: Option<Selection>,
        typed_at: Option<Instant>,
    ) -> Selection {
        self.replace_inner(selection, range, insert, after_selection, typed_at, None)
    }

    fn replace_inner(
        &mut self,
        selection: Selection,
        range: Range<usize>,
        insert: &str,
        after_selection: Option<Selection>,
        typed_at: Option<Instant>,
        explicit_deltas: Option<Vec<EditDelta>>,
    ) -> Selection {
        let previous = self.last_typed.take();
        let end = range.start + insert.len();
        if self.text.byte_slice(range.clone()) == insert {
            return after_selection
                .map(|s| self.snap_selection(s))
                .unwrap_or_else(|| Selection::at(self.snap_cursor(end)));
        }
        let continuing = explicit_deltas.is_none()
            && after_selection.is_none()
            && range.is_empty()
            && previous
                .zip(typed_at)
                .is_some_and(|(last, now)| now.duration_since(last) < TYPING_PAUSE);
        self.last_typed = typed_at;
        let before = self.text.clone();
        self.text.replace(range.clone(), insert);
        self.source.take();
        if let Some(preview) = self.markdown.get_mut()
            && !preview.update(&before, &self.text, range.clone(), insert.len())
        {
            self.markdown.take();
        }
        let cursor = self.snap_cursor(end);
        let final_selection = after_selection
            .map(|s| self.snap_selection(s))
            .unwrap_or_else(|| Selection::at(cursor));
        self.redo.clear();
        if continuing
            && let Some(change) = self.undo.back_mut()
            && change.deltas.len() == 1
            && change.after_selection == Selection::at(selection.cursor)
            && range.start == change.deltas[0].start + change.deltas[0].inserted_len
        {
            change.after = self.text.clone();
            change.after_selection = final_selection;
            change.deltas[0].inserted_len += insert.len();
            return final_selection;
        }
        if self.undo.len() == HISTORY_LIMIT {
            self.undo.pop_front();
        }
        let deltas = explicit_deltas.unwrap_or_else(|| {
            vec![EditDelta {
                start: range.start,
                removed_len: range.len(),
                inserted_len: insert.len(),
            }]
        });
        self.undo.push_back(Change {
            before,
            selection,
            after: self.text.clone(),
            after_selection: final_selection,
            deltas,
        });
        final_selection
    }

    fn snap_cursor(
        &self,
        end: usize,
    ) -> usize {
        self.snap_boundary(end, true)
    }

    fn snap_boundary(
        &self,
        offset: usize,
        forward: bool,
    ) -> usize {
        // An edit can join neighboring graphemes, for example around a ZWJ.
        let line = self.text.line_of_byte(offset);
        let start = self.text.byte_of_line(line);
        let stop = self.text.byte_of_line((line + 1).min(self.text.line_len()));
        let source = self.text.byte_slice(start..stop).to_string();
        let mut cursor = GraphemeCursor::new(offset - start, source.len(), true);
        if cursor.is_boundary(&source, 0).expect("complete source") {
            offset
        } else if forward {
            start
                + cursor
                    .next_boundary(&source, 0)
                    .expect("complete source")
                    .unwrap_or(source.len())
        } else {
            start
                + cursor
                    .prev_boundary(&source, 0)
                    .expect("complete source")
                    .unwrap_or(0)
        }
    }

    fn snap_range(
        &self,
        range: Range<usize>,
    ) -> Range<usize> {
        self.snap_boundary(range.start, false)..self.snap_boundary(range.end, true)
    }
}

fn active_highlights<'a>(
    find: &'a find::Find,
    tab: &'a Tab,
) -> find::Highlights<'a> {
    let mut highlights = find.highlights();
    if highlights.active.is_none()
        && let Some(matched) = tab.last_match.as_ref()
        && (tab.selection.drag_reveal.is_some() || matched.selection == tab.selection.range())
    {
        highlights.active = Some(&matched.exact);
    }
    highlights
}

fn set_details_open(
    overrides: &mut std::collections::HashMap<usize, bool>,
    open_tag_start: usize,
    default_open: bool,
    next_open: bool,
) {
    if next_open == default_open {
        overrides.remove(&open_tag_start);
    } else {
        overrides.insert(open_tag_start, next_open);
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_find(
    outcome: find::FindOutcome,
    tabs: &mut [Tab],
    active: &mut usize,
    first_visible: &mut Option<usize>,
    find: &mut find::Find,
    syntax: &mut markdown::SyntaxCache,
    follow: &mut bool,
    scrolled: &mut bool,
) {
    match outcome {
        find::FindOutcome::Stay => *follow = false,
        find::FindOutcome::Closed => *follow = !*scrolled,
        find::FindOutcome::Jump(range) => {
            let tab = &mut tabs[*active];
            let blocks = tab.document.details_blocks_if_present(syntax);
            tab.expand_details_for(&blocks, &range);
            let snapped = tab.document.snap_range(range.clone());
            tab.selection = Selection {
                anchor: snapped.start,
                cursor: snapped.end,
                drag_reveal: None,
            };
            tab.last_match = Some(find::MatchReveal {
                exact: range,
                selection: snapped,
            });
            tab.preferred_caret = None;
            tab.revealed_inline_image = None;
            *follow = true;
            *scrolled = false;
        }
        find::FindOutcome::RestoreOrigin { selection, reveal } => {
            let tab = &mut tabs[*active];
            tab.selection = Selection {
                anchor: tab.document.snap_boundary(selection.anchor, false),
                cursor: tab.document.snap_boundary(selection.cursor, true),
                drag_reveal: None,
            };
            let restored = tab.selection.range();
            tab.last_match = reveal.map(|exact| find::MatchReveal {
                exact,
                selection: restored,
            });
            tab.preferred_caret = None;
            tab.revealed_inline_image = None;
            *follow = true;
            *scrolled = false;
        }
        find::FindOutcome::Copy
        | find::FindOutcome::Cut
        | find::FindOutcome::Paste
        | find::FindOutcome::ReplaceOne { .. }
        | find::FindOutcome::ReplaceAll { .. } => {
            unreachable!("editor-owned find outcomes are handled by Editor")
        }
        find::FindOutcome::NextTab | find::FindOutcome::PrevTab => {
            let count = tabs.len();
            *first_visible = None;
            *active = if outcome == find::FindOutcome::NextTab {
                (*active + 1) % count
            } else {
                (*active + count - 1) % count
            };
            let tab = &tabs[*active];
            let switched = find.switch_tab(
                &tab.document.text,
                tab.selection,
                tab.active_match().cloned(),
            );
            apply_find(
                switched,
                tabs,
                active,
                first_visible,
                find,
                syntax,
                follow,
                scrolled,
            );
        }
    }
}

struct Conflict {
    path: PathBuf,
    disk: String,
}

struct Editor {
    tabs: Vec<Tab>,
    active: usize,
    first_visible: Option<usize>,
    clicks: Clicks,
    drag_scroll: DragScroll,
    follow: bool,
    scrolled: bool,
    confirm: Option<char>,
    conflict: Option<Conflict>,
    message: String,
    find: find::Find,
    save_as: save_as::SavePrompt,
    syntax: markdown::SyntaxCache,
    images: images::ImageStore,
    clipboard: clipboard::Clipboard,
    cell: images::CellSize,
    kitty: bool,
    kitty_graphics: bool,
}

impl Editor {
    #[cfg(test)]
    fn new(
        tabs: Vec<Tab>,
        kitty: bool,
    ) -> Self {
        Self::with_capabilities(
            tabs,
            TerminalCapabilities {
                sizing: kitty,
                graphics: kitty,
            },
        )
    }

    fn with_capabilities(
        tabs: Vec<Tab>,
        caps: TerminalCapabilities,
    ) -> Self {
        Self {
            tabs,
            active: 0,
            first_visible: None,
            clicks: Clicks::default(),
            drag_scroll: DragScroll::default(),
            follow: true,
            scrolled: false,
            confirm: None,
            conflict: None,
            message: String::new(),
            find: find::Find::default(),
            save_as: save_as::SavePrompt::default(),
            syntax: markdown::SyntaxCache::default(),
            images: images::ImageStore::default(),
            #[cfg(test)]
            clipboard: clipboard::Clipboard::in_memory(),
            #[cfg(not(test))]
            clipboard: clipboard::Clipboard::system(),
            cell: images::CellSize::default(),
            kitty: caps.sizing,
            kitty_graphics: caps.graphics,
        }
    }

    fn apply_pending_open_error(&mut self) {
        if self.is_dragging() {
            return;
        }
        // Keep active modal footers and foreground status messages (such as a
        // save failure) visible instead of consuming a deferred background
        // image error before the user sees them.
        if self.conflict.is_none()
            && self.confirm.is_none()
            && !self.find.is_open()
            && !self.save_as.is_open()
            && self.message.is_empty()
            && let Some(err) = self.images.take_open_error()
        {
            self.message = format!(" Cannot open image: {err}");
        }
    }

    #[cfg(test)]
    fn poll_async_image_updates(&mut self) {
        if self.is_dragging() {
            return;
        }
        self.images.poll_finished();
        self.apply_pending_open_error();
    }

    #[cfg(test)]
    fn status(&self) -> String {
        self.status_for(None)
    }

    fn status_for(
        &self,
        link: Option<&markdown::Target>,
    ) -> String {
        if let Some(key) = self.confirm {
            if key == 'w' {
                " Unsaved edits. Press Ctrl-W again to discard this tab or Ctrl-S to save.".into()
            } else if key == 'r' {
                " Unsaved edits. Press Ctrl-R again to reload from disk and discard edits.".into()
            } else {
                " Unsaved edits. Press Ctrl-Q again to discard edits in ALL tabs.".into()
            }
        } else if self.message.is_empty() {
            let count = self.tabs.len();
            let indicator = if count > 1 {
                format!("[{}/{count}] ^N Next ^P Prev ^W Close | ", self.active + 1)
            } else {
                String::new()
            };
            let tab = &self.tabs[self.active];
            let dirty = if tab.document.dirty() { " *" } else { "" };
            if let Some(target) = link {
                let preview = match target {
                    markdown::Target::Url(url) => format!("-> {url}"),
                    markdown::Target::Definition(name) | markdown::Target::Reference(name) => {
                        format!("-> [^{name}]")
                    }
                };
                format!(" {indicator}{}{dirty}  |  {preview}", tab.display_path())
            } else {
                format!(
                    " {indicator}{}{dirty}  |  ^F Find  ^S Save  ^Q Quit  ^Z Undo  ^Y Redo  ^A \
                     Select all",
                    tab.display_path()
                )
            }
        } else {
            self.message.clone()
        }
    }

    fn reload_active(
        &mut self,
        confirmed: bool,
        was_scrolled: bool,
    ) {
        let active = self.active;
        let Some(path) = self.tabs[active].path.clone() else {
            self.tabs[active].stable_image_preview = None;
            self.images.refresh();
            self.follow = !was_scrolled;
            self.scrolled = was_scrolled;
            self.message = " Refreshed images; [stdin] has no file to reload.".into();
            return;
        };
        if self.tabs[active].document.dirty() && !confirmed {
            self.confirm = Some('r');
            self.follow = !was_scrolled;
            self.scrolled = was_scrolled;
            return;
        }
        match fs::read_to_string(&path) {
            Ok(text) => {
                let tab = &mut self.tabs[active];
                let old_cursor = tab.selection.cursor;
                let old_top = tab.top.offset;
                let newline = if text.contains("\r\n") { "\r\n" } else { "\n" };
                tab.document = Document::new(text);
                tab.newline = newline;
                let source = tab.document.source();
                let safe_cursor = source.floor_char_boundary(old_cursor.min(source.len()));
                let safe_top = source.floor_char_boundary(old_top.min(source.len()));
                let top_line = tab.document.text.line_of_byte(safe_top);
                let top_offset = tab.document.text.byte_of_line(top_line);
                let cursor = tab.document.snap_cursor(safe_cursor);
                tab.selection = Selection::at(cursor);
                tab.top.offset = top_offset;
                tab.last_match = None;
                tab.preferred_caret = None;
                tab.revealed_inline_image = None;
                tab.revealed_details = None;
                tab.details_open.clear();
                tab.stable_image_preview = None;
                self.images.refresh();
                self.follow = !was_scrolled;
                self.scrolled = was_scrolled;
                self.message = format!(" Reloaded {}", path.display());
            }
            Err(e) => {
                self.follow = !was_scrolled;
                self.scrolled = was_scrolled;
                self.message = format!(" Reload failed: {e}");
            }
        }
    }

    fn save_active_to(
        &mut self,
        path: PathBuf,
        confirmed: Option<&str>,
    ) {
        let active = self.active;
        let target_key = startup_path_key(&path);
        let is_new_target = self.tabs[active]
            .path
            .as_deref()
            .is_none_or(|current| startup_path_key(current) != target_key);
        if is_new_target {
            let duplicate = self.tabs.iter().enumerate().any(|(i, tab)| {
                i != active
                    && tab
                        .path
                        .as_deref()
                        .is_some_and(|existing| startup_path_key(existing) == target_key)
            });
            if duplicate {
                self.message = format!(" Already open in another tab: {}", path.display());
                return;
            }
        }
        let outcome = if is_new_target {
            self.tabs[active].document.save_as(&path, confirmed)
        } else {
            self.tabs[active].document.save(&path, confirmed)
        };
        match outcome {
            Ok(SaveOutcome::Saved) => {
                if is_new_target {
                    self.tabs[active].path = Some(path.clone());
                    self.tabs[active].stable_image_preview = None;
                    self.save_as.reset();
                }
                self.message = format!(" Saved {}", path.display());
            }
            Ok(SaveOutcome::Conflict(disk)) => {
                self.message = if confirmed.is_some() {
                    " File changed again on disk. Ctrl-O to overwrite, Esc to cancel.".into()
                } else if is_new_target {
                    " File already exists on disk. Ctrl-O to overwrite, Esc to cancel.".into()
                } else {
                    " File changed on disk. Ctrl-O to overwrite, Esc to cancel.".into()
                };
                self.conflict = Some(Conflict { path, disk });
            }
            Err(e) => self.message = format!(" Save failed: {e}"),
        }
    }

    fn open_file_tab(
        &mut self,
        path: PathBuf,
    ) {
        let target_key = startup_path_key(&path);
        if let Some(index) = self.tabs.iter().position(|tab| {
            tab.path
                .as_deref()
                .is_some_and(|existing| startup_path_key(existing) == target_key)
        }) {
            self.active = index;
            self.first_visible = None;
            self.message = format!(" Switched to {}", path.display());
            return;
        }
        let document = match fs::read_to_string(&path) {
            Ok(text) => Document::new(text),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Document::untitled(),
            Err(e) => {
                self.message = format!(" Open failed: {e}");
                return;
            }
        };
        let tab = Tab::new(path.clone(), document);
        if self.tabs[self.active].is_empty_untitled() {
            self.tabs[self.active] = tab;
        } else {
            self.tabs.push(tab);
            self.active = self.tabs.len() - 1;
            self.first_visible = None;
        }
        self.message = format!(" Opened {}", path.display());
    }

    fn new_untitled_tab(&mut self) {
        self.tabs.push(Tab::untitled(Document::untitled()));
        self.active = self.tabs.len() - 1;
        self.first_visible = None;
    }

    fn footer_height(
        &self,
        total_height: u16,
        bar_height: u16,
    ) -> u16 {
        if !self.save_as.is_open()
            && self.find.is_replace()
            && total_height >= bar_height.saturating_add(4)
        {
            2
        } else {
            1
        }
    }

    fn copy_text(
        &mut self,
        text: &str,
    ) -> bool {
        match self.clipboard.copy(text) {
            Ok(()) => {
                self.message = " Copied".into();
                true
            }
            Err(e) => {
                self.message = format!(" Copy failed: {e}");
                false
            }
        }
    }

    fn cut_active(&mut self) {
        let range = self.tabs[self.active].selection.range();
        if range.is_empty() {
            return;
        }
        let selected = self.tabs[self.active]
            .document
            .text
            .byte_slice(range.clone())
            .to_string();
        if !self.copy_text(&selected) {
            return;
        }
        let tab = &mut self.tabs[self.active];
        tab.adjust_details_after_edit(&range, 0);
        update_stable_preview(
            &mut tab.stable_image_preview,
            &range,
            "",
            &tab.document.text,
        );
        tab.selection = Selection::at(tab.document.replace(tab.selection, range, "", None));
        tab.last_match = None;
        tab.preferred_caret = None;
        tab.revealed_inline_image = None;
        self.message = " Cut".into();
    }

    fn replace_one_match(
        &mut self,
        range: Range<usize>,
        replacement: &str,
    ) {
        let tab = &mut self.tabs[self.active];
        if range.end > tab.document.text.byte_len() {
            return;
        }
        tab.adjust_details_after_edit(&range, replacement.len());
        update_stable_preview(
            &mut tab.stable_image_preview,
            &range,
            replacement,
            &tab.document.text,
        );
        let search_from = range.start + replacement.len();
        let end = tab
            .document
            .replace(tab.selection, range, replacement, None);
        tab.selection = Selection::at(end);
        tab.last_match = None;
        tab.preferred_caret = None;
        tab.revealed_inline_image = None;
        let outcome = self
            .find
            .after_replace(&tab.document.text, search_from, end);
        apply_find(
            outcome,
            &mut self.tabs,
            &mut self.active,
            &mut self.first_visible,
            &mut self.find,
            &mut self.syntax,
            &mut self.follow,
            &mut self.scrolled,
        );
    }

    fn replace_all_matches(
        &mut self,
        matches: &[Range<usize>],
        replacement: &str,
    ) {
        let Some(first) = matches.first() else {
            return;
        };
        let last = matches.last().expect("non-empty matches");
        let tab = &mut self.tabs[self.active];
        if last.end > tab.document.text.byte_len() {
            return;
        }
        let span = first.start..last.end;
        let mut built = String::with_capacity(span.len());
        let mut cursor = span.start;
        for m in matches {
            if m.start > cursor {
                for chunk in tab.document.text.byte_slice(cursor..m.start).chunks() {
                    built.push_str(chunk);
                }
            }
            built.push_str(replacement);
            cursor = m.end;
        }
        for m in matches.iter().rev() {
            tab.adjust_details_after_edit(m, replacement.len());
        }
        update_stable_preview(
            &mut tab.stable_image_preview,
            &span,
            &built,
            &tab.document.text,
        );
        let deltas: Vec<EditDelta> = matches
            .iter()
            .map(|m| EditDelta {
                start: m.start,
                removed_len: m.len(),
                inserted_len: replacement.len(),
            })
            .collect();
        let search_from = span.start + built.len();
        let end = tab
            .document
            .replace_with_deltas(tab.selection, span, &built, deltas);
        tab.selection = Selection::at(end);
        tab.last_match = None;
        tab.preferred_caret = None;
        tab.revealed_inline_image = None;
        let outcome = self
            .find
            .after_replace(&tab.document.text, search_from, end);
        apply_find(
            outcome,
            &mut self.tabs,
            &mut self.active,
            &mut self.first_visible,
            &mut self.find,
            &mut self.syntax,
            &mut self.follow,
            &mut self.scrolled,
        );
        self.message = format!(
            " Replaced {} match{}",
            matches.len(),
            if matches.len() == 1 { "" } else { "es" }
        );
    }

    fn paste_into_active(
        &mut self,
        value: &str,
    ) {
        let tab = &mut self.tabs[self.active];
        let normalized = value
            .replace("\r\n", "\n")
            .replace('\r', "\n")
            .replace('\n', tab.newline);
        let range = tab.selection.range();
        tab.adjust_details_after_edit(&range, normalized.len());
        update_stable_preview(
            &mut tab.stable_image_preview,
            &range,
            &normalized,
            &tab.document.text,
        );
        tab.selection =
            Selection::at(
                tab.document
                    .replace(tab.selection, range, &normalized, None),
            );
        tab.last_match = None;
        tab.preferred_caret = None;
        tab.revealed_inline_image = None;
    }

    fn apply_edit(
        &mut self,
        op: editing::EditOp,
    ) {
        let tab = &mut self.tabs[self.active];
        let deltas = op.deltas.unwrap_or_else(|| {
            if op.range.is_empty() && op.replacement.is_empty() {
                Vec::new()
            } else {
                vec![EditDelta {
                    start: op.range.start,
                    removed_len: op.range.len(),
                    inserted_len: op.replacement.len(),
                }]
            }
        });
        for d in deltas.iter().rev() {
            tab.adjust_details_after_edit(&(d.start..d.start + d.removed_len), d.inserted_len);
        }
        update_stable_preview(
            &mut tab.stable_image_preview,
            &op.range,
            &op.replacement,
            &tab.document.text,
        );
        tab.selection = tab.document.replace_with_selection_and_deltas(
            tab.selection,
            op.range,
            &op.replacement,
            Some(op.selection),
            deltas,
        );
        tab.last_match = None;
        tab.preferred_caret = None;
        tab.revealed_inline_image = None;
    }

    fn toggle_task(
        &mut self,
        task: &markdown::Task,
    ) {
        let tab = &mut self.tabs[self.active];
        let check_range = task.range.start + 1..task.range.start + 2;
        if check_range.end > tab.document.text.byte_len() {
            return;
        }
        let replacement = if task.checked { " " } else { "x" };
        tab.adjust_details_after_edit(&check_range, replacement.len());
        update_stable_preview(
            &mut tab.stable_image_preview,
            &check_range,
            replacement,
            &tab.document.text,
        );
        tab.selection = tab.document.replace_with_selection(
            tab.selection,
            check_range,
            replacement,
            Some(Selection::at(task.range.start)),
            None,
        );
        tab.last_match = None;
        tab.preferred_caret = None;
        tab.revealed_inline_image = None;
    }

    fn follow_link(
        &mut self,
        target: markdown::Target,
        new_tab: bool,
    ) {
        self.clicks.followed();
        let base_dir = self.tabs[self.active]
            .path
            .as_deref()
            .and_then(Path::parent);
        if let markdown::Target::Url(ref url) = target
            && let Some(open_target) = images::local_image_open_target(url, base_dir)
        {
            if let Err(e) = self.images.request_open(open_target) {
                self.message = format!(" Cannot open image: {e}");
            }
            return;
        }
        self.first_visible = None;
        if let Err(e) = tabs::follow(&mut self.tabs, &mut self.active, target, new_tab) {
            self.message = format!(" Cannot follow link: {e}");
        } else {
            let tab = &mut self.tabs[self.active];
            let cursor = tab.selection.cursor;
            let blocks = tab.document.preview(&mut self.syntax).details_blocks();
            tab.expand_details_for(&blocks, &(cursor..cursor.saturating_add(1)));
        }
    }

    fn dispatch(
        &mut self,
        input: Event,
        bar: &render::TabBar,
        view: layout::View,
        page: layout::Page<'_>,
        top: usize,
        now: Instant,
    ) -> bool {
        let count = self.tabs.len();
        let height = view.height;
        let active = self.active;
        let dirty = self.tabs[active].document.dirty();
        if let Event::Mouse(m) = input
            && m.row < bar.height()
        {
            if m.kind == MouseEventKind::Down(MouseButton::Left)
                && let Some(first) = bar.scroll_target(m.column)
            {
                self.first_visible = Some(first);
                self.clicks = Clicks::default();
                self.tabs[active].selection.drag_reveal = None;
                self.drag_scroll.reset();
                return false;
            }
            if m.kind == MouseEventKind::Up(MouseButton::Left)
                && self.tabs[active].selection.drag_reveal.is_none()
            {
                return false;
            }
        }
        if matches!(input, Event::Resize(..)) {
            self.first_visible = None;
        }
        // Scrolling leaves the editing cursor in place, possibly far outside
        // the displayed window. Keyboard movement needs its neighboring rows.
        let caret_window;
        let caret_page;
        let page = if !self.follow
            && !self.find.is_open()
            && !self.save_as.is_open()
            && matches!(input, Event::Key(_))
        {
            let tab = &self.tabs[active];
            let index = tab.document.preview(&mut self.syntax);
            caret_window = view.window_with_state(
                &tab.document.text,
                index,
                tab.selection.cursor,
                tab.stable_image_preview.as_ref(),
                &tab.details_open,
            );
            let mut img_ctx = layout::ImageContext {
                store: &mut self.images,
                base_dir: tab.path.as_deref().and_then(Path::parent),
                cell: self.cell,
                revealed_inline: tab.revealed_inline_image,
                stable_preview: tab.stable_image_preview.as_ref(),
                kitty_graphics: self.kitty_graphics,
            };
            let details_ctx = layout::DetailsContext {
                open: &tab.details_open,
                revealed: tab.revealed_details,
            };
            let mut next = view.page_with_state(
                &caret_window,
                index,
                tab.selection,
                active_highlights(&self.find, tab),
                Some(&mut img_ctx),
                Some(&details_ctx),
            );
            next.prefer_hint(tab.preferred_caret, tab.selection.cursor);
            caret_page = next;
            &caret_page
        } else {
            &page
        };
        let typed_at = match input {
            Event::Key(k)
                if !self.find.is_open()
                    && !self.save_as.is_open()
                    && matches!(k.code, KeyCode::Char(_))
                    && !k.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                Some(now)
            }
            _ => {
                self.tabs[active].document.last_typed = None;
                None
            }
        };
        if !matches!(input, Event::Mouse(m) if is_selection_event(m.kind)) {
            self.clicks = Clicks::default();
            if !matches!(input, Event::Mouse(_)) {
                self.tabs[active].selection.drag_reveal = None;
                self.drag_scroll.reset();
            }
        }
        if matches!(
            input,
            Event::Resize(..) | Event::FocusLost | Event::FocusGained
        ) {
            self.follow = true;
            self.scrolled = false;
            return false;
        }
        let quitting = self.confirm.take();
        let pending = self.conflict.take();
        self.message.clear();
        if self.save_as.is_open() {
            match input {
                Event::Key(k) => {
                    if let save_as::SavePromptKey::Handled(outcome) = self.save_as.handle_key(k) {
                        match outcome {
                            save_as::SavePromptOutcome::Stay => self.follow = false,
                            save_as::SavePromptOutcome::Closed => {}
                            save_as::SavePromptOutcome::Submit(path) => {
                                self.save_active_to(path, None);
                            }
                            save_as::SavePromptOutcome::SubmitOpen(path) => {
                                self.open_file_tab(path);
                            }
                            save_as::SavePromptOutcome::Copy => {
                                if let Some(selected) =
                                    self.save_as.selected_text().map(str::to_owned)
                                {
                                    self.copy_text(&selected);
                                }
                                self.follow = false;
                            }
                            save_as::SavePromptOutcome::Cut => {
                                if let Some(selected) =
                                    self.save_as.selected_text().map(str::to_owned)
                                    && self.copy_text(&selected)
                                {
                                    let _ = self.save_as.cut_selected();
                                    self.message = " Cut".into();
                                }
                                self.follow = false;
                            }
                            save_as::SavePromptOutcome::Paste => {
                                match self.clipboard.paste() {
                                    Ok(value) if !value.is_empty() => self.save_as.paste(&value),
                                    Ok(_) => {}
                                    Err(e) => self.message = format!(" Paste failed: {e}"),
                                }
                                self.follow = false;
                            }
                        }
                        return false;
                    }
                }
                Event::Paste(value) => {
                    self.save_as.paste(&value);
                    self.follow = false;
                    return false;
                }
                Event::Mouse(m)
                    if m.row < bar.height()
                        && m.kind == MouseEventKind::Down(MouseButton::Left) =>
                {
                    if bar.hit(m.column).is_some() {
                        self.save_as.close();
                    } else {
                        self.follow = false;
                        return false;
                    }
                }
                Event::Mouse(m)
                    if is_selection_event(m.kind)
                        && (m.row >= bar.height() + height
                            || (m.row >= bar.height()
                                && matches!(
                                    m.kind,
                                    MouseEventKind::Drag(MouseButton::Left)
                                        | MouseEventKind::Up(MouseButton::Left)
                                ))) =>
                {
                    self.follow = false;
                    return false;
                }
                Event::Mouse(m)
                    if m.row >= bar.height()
                        && m.kind == MouseEventKind::Down(MouseButton::Left) =>
                {
                    self.save_as.close();
                }
                _ => {}
            }
        }
        if self.find.is_open() {
            match input {
                Event::Key(k) => {
                    if let find::FindKey::Handled(outcome) =
                        self.find.handle_key(k, &self.tabs[active].document.text)
                    {
                        match outcome {
                            find::FindOutcome::Copy => {
                                if let Some(selected) = self.find.selected_text().map(str::to_owned)
                                {
                                    self.copy_text(&selected);
                                }
                                self.follow = false;
                            }
                            find::FindOutcome::Cut => {
                                if let Some(selected) = self.find.selected_text().map(str::to_owned)
                                    && self.copy_text(&selected)
                                    && let Some((_, outcome)) =
                                        self.find.cut_selected(&self.tabs[active].document.text)
                                {
                                    apply_find(
                                        outcome,
                                        &mut self.tabs,
                                        &mut self.active,
                                        &mut self.first_visible,
                                        &mut self.find,
                                        &mut self.syntax,
                                        &mut self.follow,
                                        &mut self.scrolled,
                                    );
                                    self.message = " Cut".into();
                                } else {
                                    self.follow = false;
                                }
                            }
                            find::FindOutcome::ReplaceOne { range, replacement } => {
                                self.replace_one_match(range, &replacement);
                            }
                            find::FindOutcome::ReplaceAll {
                                matches,
                                replacement,
                            } => {
                                self.replace_all_matches(&matches, &replacement);
                            }
                            find::FindOutcome::Paste => match self.clipboard.paste() {
                                Ok(value) if !value.is_empty() => {
                                    let outcome =
                                        self.find.paste(&value, &self.tabs[active].document.text);
                                    apply_find(
                                        outcome,
                                        &mut self.tabs,
                                        &mut self.active,
                                        &mut self.first_visible,
                                        &mut self.find,
                                        &mut self.syntax,
                                        &mut self.follow,
                                        &mut self.scrolled,
                                    );
                                }
                                Ok(_) => self.follow = false,
                                Err(e) => {
                                    self.message = format!(" Paste failed: {e}");
                                    self.follow = false;
                                }
                            },
                            other => apply_find(
                                other,
                                &mut self.tabs,
                                &mut self.active,
                                &mut self.first_visible,
                                &mut self.find,
                                &mut self.syntax,
                                &mut self.follow,
                                &mut self.scrolled,
                            ),
                        }
                        return false;
                    }
                }
                Event::Paste(value) => {
                    let outcome = self.find.paste(&value, &self.tabs[active].document.text);
                    apply_find(
                        outcome,
                        &mut self.tabs,
                        &mut self.active,
                        &mut self.first_visible,
                        &mut self.find,
                        &mut self.syntax,
                        &mut self.follow,
                        &mut self.scrolled,
                    );
                    return false;
                }
                Event::Mouse(m)
                    if is_selection_event(m.kind)
                        && (m.row >= bar.height() + height
                            || (m.row >= bar.height()
                                && matches!(
                                    m.kind,
                                    MouseEventKind::Drag(MouseButton::Left)
                                        | MouseEventKind::Up(MouseButton::Left)
                                ))) =>
                {
                    self.follow = false;
                    return false;
                }
                Event::Mouse(m)
                    if m.row >= bar.height()
                        && m.kind == MouseEventKind::Down(MouseButton::Left) =>
                {
                    self.find.close();
                }
                _ => {}
            }
        }
        let was_scrolled = self.scrolled;
        self.follow = true;
        self.scrolled = false;
        match input {
            Event::Mouse(m) => match m.kind {
                kind if is_selection_event(kind) => {
                    if m.row < bar.height() && m.kind == MouseEventKind::Down(MouseButton::Left) {
                        self.clicks = Clicks::default();
                        self.tabs[active].selection.drag_reveal = None;
                        self.drag_scroll.reset();
                        if let Some(index) = bar.hit(m.column) {
                            self.first_visible = Some(bar.first);
                            self.active = index;
                            if self.find.is_open() {
                                let tab = &self.tabs[self.active];
                                let outcome = self.find.switch_tab(
                                    &tab.document.text,
                                    tab.selection,
                                    tab.active_match().cloned(),
                                );
                                apply_find(
                                    outcome,
                                    &mut self.tabs,
                                    &mut self.active,
                                    &mut self.first_visible,
                                    &mut self.find,
                                    &mut self.syntax,
                                    &mut self.follow,
                                    &mut self.scrolled,
                                );
                            }
                        }
                        return false;
                    }
                    if m.kind == MouseEventKind::Drag(MouseButton::Left) {
                        if self.is_dragging() {
                            let bounds = page_scroll_bounds(
                                page,
                                top,
                                height,
                                self.tabs[active].document.text.byte_len(),
                            );
                            match self.drag_scroll.on_drag(
                                m.column,
                                m.row,
                                bar.height(),
                                height,
                                bounds,
                                now,
                            ) {
                                DragAction::Step(step) => {
                                    self.apply_drag_scroll(
                                        page,
                                        top,
                                        height,
                                        step.direction,
                                        step.column,
                                        step.outside_body,
                                        true,
                                    );
                                    return false;
                                }
                                DragAction::HoldOutside { direction, column } => {
                                    self.apply_drag_scroll(
                                        page, top, height, direction, column, true, false,
                                    );
                                    return false;
                                }
                                DragAction::Body => {}
                            }
                        } else {
                            self.drag_scroll.reset();
                        }
                    } else if m.kind == MouseEventKind::Up(MouseButton::Left) {
                        self.drag_scroll.reset();
                    }
                    let body_row = m.row.checked_sub(bar.height());
                    let is_drag_target = matches!(
                        m.kind,
                        MouseEventKind::Drag(MouseButton::Left)
                            | MouseEventKind::Up(MouseButton::Left)
                    ) && self.tabs[active].selection.drag_reveal.is_some()
                        && !self.clicks.is_click_release(m);
                    let hit = body_row
                        .and_then(|row| page.hit(m.column, row, top, height))
                        .map(|(row_idx, offset)| {
                            // Revealed preview rows sit below the editable
                            // source, so drags across them target the trailing
                            // boundary while clicks keep targeting the image
                            // start.
                            if is_drag_target && page.rows[row_idx].preview_only {
                                (row_idx, page.rows[row_idx].end())
                            } else {
                                (row_idx, offset)
                            }
                        });
                    let on_row = body_row.and_then(|row| page.hit_row(row, top, height));
                    let image_hit = hit
                        .filter(|(row_idx, _)| on_row == Some(*row_idx))
                        .and_then(|h| page.image_at(m.column, h))
                        .cloned();
                    let on_rendered_image = hit
                        .is_some_and(|(row_idx, _)| page.rows[row_idx].block_image.is_some())
                        || image_hit.as_ref().is_some_and(|h| !h.revealed);
                    let select_image_range = on_rendered_image
                        .then(|| image_hit.as_ref().map(|h| h.range.clone()))
                        .flatten();
                    let tab = &mut self.tabs[active];
                    let before_sel = tab.selection;
                    if let Some(index) = tab.selection.mouse_with_image(
                        m,
                        hit,
                        select_image_range,
                        tab.document.source(),
                        &mut self.clicks,
                        now,
                    ) {
                        if m.kind == MouseEventKind::Down(MouseButton::Left) {
                            if tab.selection.drag_reveal.is_some() {
                                self.drag_scroll = DragScroll::begin(m.row);
                            } else {
                                self.drag_scroll.reset();
                            }
                        }
                        // Keep any forced find reveal stationary until release,
                        // matching Selection::drag_reveal.
                        if tab.selection.drag_reveal.is_none() {
                            tab.last_match = None;
                        } else {
                            // Keep the viewport stationary until MouseUp so the
                            // release resolves against the same rows even when
                            // pressing a preview slice whose source is
                            // offscreen.
                            self.follow = false;
                        }
                        tab.preferred_caret = (!page.rows[index].preview_only)
                            .then(|| page.caret_hint(index, m.column, tab.selection.cursor));
                        if let Some(hit) = hit
                            && let Some(modifiers) = self.clicks.released(m, hit.1)
                        {
                            if on_row == Some(hit.0)
                                && m.column < page.rows[hit.0].width
                                && let Some((open_tag_start, default_open, currently_open)) =
                                    page.details_header_at(hit.0)
                            {
                                if modifiers.is_empty() {
                                    set_details_open(
                                        &mut tab.details_open,
                                        open_tag_start,
                                        default_open,
                                        !currently_open,
                                    );
                                    tab.revealed_details = None;
                                    tab.selection = Selection::at(page.rows[hit.0].hit(0));
                                    self.clicks.followed();
                                } else if modifiers == KeyModifiers::SHIFT {
                                    if !currently_open {
                                        set_details_open(
                                            &mut tab.details_open,
                                            open_tag_start,
                                            default_open,
                                            true,
                                        );
                                    }
                                    tab.revealed_details = Some(open_tag_start);
                                    tab.selection = Selection::at(page.rows[hit.0].hit(0));
                                    self.clicks.followed();
                                }
                            } else if on_row == Some(hit.0)
                                && let Some(task) = page.task_at(m.column, hit).cloned()
                            {
                                if modifiers.is_empty() {
                                    self.toggle_task(&task);
                                    self.clicks.followed();
                                } else if modifiers == KeyModifiers::SHIFT {
                                    tab.selection = Selection::at(task.range.start + 1);
                                    tab.last_match = None;
                                    tab.preferred_caret = None;
                                    self.clicks.followed();
                                }
                            } else if modifiers == KeyModifiers::CONTROL {
                                if let Some(target) = page.link(m.column, hit).cloned() {
                                    self.follow_link(target, true);
                                } else if let Some(target) =
                                    image_hit.as_ref().and_then(|h| h.open_target.as_ref())
                                {
                                    self.clicks.followed();
                                    if let Err(e) = self.images.request_open(target.clone()) {
                                        self.message = format!(" Cannot open image: {e}");
                                    }
                                }
                            } else if modifiers.is_empty() {
                                if let Some(img) = &image_hit {
                                    if img.mode == images::ImageMode::Inline && !img.revealed {
                                        tab.revealed_inline_image = Some(img.range.start);
                                    } else if img.mode == images::ImageMode::Inline
                                        && let Some(target) = page.link(m.column, hit).cloned()
                                    {
                                        self.follow_link(target, false);
                                    }
                                } else if let Some(target) = page.link(m.column, hit).cloned() {
                                    self.follow_link(target, false);
                                }
                            }
                        }
                    } else if tab.selection != before_sel && tab.selection.drag_reveal.is_none() {
                        tab.last_match = None;
                        tab.preferred_caret = None;
                        self.drag_scroll.reset();
                    } else {
                        if m.kind == MouseEventKind::Down(MouseButton::Left) {
                            self.drag_scroll.reset();
                        }
                        self.follow = false;
                    }
                }
                MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                    self.drag_scroll.stop_scrolling();
                    self.follow = false;
                    self.scrolled = true;
                    self.tabs[active].top = page.anchor(if m.kind == MouseEventKind::ScrollUp {
                        top.saturating_sub(3)
                    } else {
                        (top + 3).min(page.first_visible_above(page.rows.len() - 1, height))
                    });
                }
                _ => {}
            },
            Event::Paste(value) => {
                self.paste_into_active(&value);
            }
            Event::Key(k)
                if k.modifiers.contains(KeyModifiers::CONTROL)
                    && matches!(k.code, KeyCode::Home | KeyCode::End) =>
            {
                let tab = &mut self.tabs[active];
                let offset = if k.code == KeyCode::Home {
                    0
                } else {
                    tab.document.text.byte_len()
                };
                tab.selection
                    .move_to(offset, k.modifiers.contains(KeyModifiers::SHIFT));
                tab.last_match = None;
                tab.preferred_caret = None;
                tab.revealed_inline_image = None;
            }
            Event::Key(k)
                if !k.modifiers.contains(KeyModifiers::CONTROL) && k.code == KeyCode::F(3) =>
            {
                let forward = !k.modifiers.contains(KeyModifiers::SHIFT);
                let tab = &mut self.tabs[active];
                if let Some((range, index, total)) = self.find.step_closed(
                    &tab.document.text,
                    tab.selection,
                    tab.active_match(),
                    forward,
                ) {
                    let blocks = tab.document.preview(&mut self.syntax).details_blocks();
                    tab.expand_details_for(&blocks, &range);
                    let snapped = tab.document.snap_range(range.clone());
                    tab.selection = Selection {
                        anchor: snapped.start,
                        cursor: snapped.end,
                        drag_reveal: None,
                    };
                    tab.last_match = Some(find::MatchReveal {
                        exact: range,
                        selection: snapped,
                    });
                    tab.preferred_caret = None;
                    tab.revealed_inline_image = None;
                    self.message = format!(" Match {index}/{total}");
                } else if self.find.has_query() {
                    self.message = " No matches".into();
                }
            }
            Event::Key(k)
                if !k.modifiers.contains(KeyModifiers::CONTROL)
                    && matches!(k.code, KeyCode::PageUp | KeyCode::PageDown) =>
            {
                let tab = &mut self.tabs[active];
                let (row, x) = page.page_jump(k.code == KeyCode::PageDown, height);
                let offset = page.rows[row].hit(x);
                tab.selection
                    .move_to(offset, k.modifiers.contains(KeyModifiers::SHIFT));
                tab.last_match = None;
                tab.preferred_caret = Some(page.caret_hint(row, x, tab.selection.cursor));
            }
            Event::Key(k)
                if k.modifiers.contains(KeyModifiers::CONTROL)
                    && !matches!(k.code, KeyCode::Left | KeyCode::Right) =>
            {
                match k.code {
                    KeyCode::Char('q' | 'Q') => {
                        if quitting == Some('q') || !self.tabs.iter().any(|t| t.document.dirty()) {
                            return true;
                        }
                        self.confirm = Some('q');
                    }
                    KeyCode::Char('c' | 'C') => {
                        let range = self.tabs[active].selection.range();
                        if !range.is_empty() {
                            let selected = self.tabs[active]
                                .document
                                .text
                                .byte_slice(range)
                                .to_string();
                            self.copy_text(&selected);
                        }
                    }
                    KeyCode::Char('x' | 'X') => {
                        self.cut_active();
                    }
                    KeyCode::Char('v' | 'V') => match self.clipboard.paste() {
                        Ok(value) if !value.is_empty() => self.paste_into_active(&value),
                        Ok(_) => {}
                        Err(e) => self.message = format!(" Paste failed: {e}"),
                    },
                    KeyCode::Char('n') | KeyCode::Tab => {
                        self.first_visible = None;
                        self.active = (active + 1) % count;
                    }
                    KeyCode::Char('p') | KeyCode::BackTab => {
                        self.first_visible = None;
                        self.active = (active + count - 1) % count;
                    }
                    KeyCode::Char('w') => {
                        if dirty && quitting != Some('w') {
                            self.confirm = Some('w');
                        } else if count == 1 {
                            return true;
                        } else {
                            self.tabs.remove(active);
                            self.first_visible = None;
                            self.active = active.min(self.tabs.len() - 1);
                        }
                    }
                    KeyCode::Char('f' | 'F') => {
                        self.scrolled = was_scrolled;
                        let tab = &self.tabs[active];
                        let outcome = self.find.open(
                            &tab.document.text,
                            tab.selection,
                            tab.active_match().cloned(),
                        );
                        apply_find(
                            outcome,
                            &mut self.tabs,
                            &mut self.active,
                            &mut self.first_visible,
                            &mut self.find,
                            &mut self.syntax,
                            &mut self.follow,
                            &mut self.scrolled,
                        );
                    }
                    KeyCode::Char('h' | 'H') => {
                        self.scrolled = was_scrolled;
                        let tab = &self.tabs[active];
                        let outcome = self.find.open_replace(
                            &tab.document.text,
                            tab.selection,
                            tab.active_match().cloned(),
                        );
                        apply_find(
                            outcome,
                            &mut self.tabs,
                            &mut self.active,
                            &mut self.first_visible,
                            &mut self.find,
                            &mut self.syntax,
                            &mut self.follow,
                            &mut self.scrolled,
                        );
                    }
                    KeyCode::Char('a' | 'A') => {
                        let tab = &mut self.tabs[active];
                        tab.selection = Selection {
                            cursor: tab.document.text.byte_len(),
                            ..Selection::default()
                        };
                        tab.last_match = None;
                        tab.preferred_caret = None;
                        tab.revealed_inline_image = None;
                    }
                    KeyCode::Char(c @ ('z' | 'Z' | 'y' | 'Y')) => {
                        let tab = &mut self.tabs[active];
                        let direction = if c == 'z' && !k.modifiers.contains(KeyModifiers::SHIFT) {
                            History::Undo
                        } else {
                            History::Redo
                        };
                        if let Some((restored, deltas)) =
                            tab.document.restore_with_deltas(direction)
                        {
                            for d in deltas {
                                tab.adjust_details_after_edit(
                                    &(d.start..d.start + d.removed_len),
                                    d.inserted_len,
                                );
                            }
                            tab.selection = restored;
                            tab.last_match = None;
                            tab.preferred_caret = None;
                            tab.revealed_inline_image = None;
                            tab.revealed_details = None;
                            tab.stable_image_preview = None;
                            let cursor = restored.cursor;
                            let blocks = tab.document.details_blocks_if_present(&mut self.syntax);
                            tab.expand_details_for(&blocks, &(cursor..cursor.saturating_add(1)));
                        }
                    }
                    KeyCode::Char('o' | 'O') => {
                        if let Some(conflict) = pending {
                            self.save_active_to(conflict.path, Some(&conflict.disk));
                        } else {
                            let dir = self.tabs[active]
                                .path
                                .as_deref()
                                .and_then(Path::parent)
                                .map(Path::to_path_buf);
                            self.save_as.open_file(dir.as_deref());
                            self.follow = false;
                        }
                    }
                    KeyCode::Char('t' | 'T') => {
                        self.new_untitled_tab();
                    }
                    KeyCode::Char('r' | 'R') => {
                        self.reload_active(quitting == Some('r'), was_scrolled);
                    }
                    KeyCode::Char('b' | 'B') => {
                        let tab = &self.tabs[active];
                        let op = editing::toggle_inline(tab.document.source(), tab.selection, "**");
                        self.apply_edit(op);
                    }
                    KeyCode::Char('i' | 'I') => {
                        let tab = &self.tabs[active];
                        let op = editing::toggle_inline(tab.document.source(), tab.selection, "*");
                        self.apply_edit(op);
                    }
                    KeyCode::Char('e' | 'E') => {
                        let tab = &self.tabs[active];
                        let op = editing::toggle_code(tab.document.source(), tab.selection);
                        self.apply_edit(op);
                    }
                    KeyCode::Char('k' | 'K') => {
                        let tab = &self.tabs[active];
                        let op = editing::insert_link(tab.document.source(), tab.selection);
                        self.apply_edit(op);
                    }
                    KeyCode::Char(d @ '1'..='6') => {
                        let level = (d as u8 - b'0') as usize;
                        let tab = &self.tabs[active];
                        let op = editing::set_heading(tab.document.source(), tab.selection, level);
                        self.apply_edit(op);
                    }
                    KeyCode::Char('s' | 'S') if k.modifiers.contains(KeyModifiers::SHIFT) => {
                        let current = self.tabs[active].path.clone();
                        self.save_as.open_save_as(current.as_deref());
                        self.follow = false;
                    }
                    KeyCode::Char('s') => {
                        if let Some(path) = self.tabs[active].path.clone() {
                            self.save_active_to(path, None);
                        } else {
                            self.save_as.open();
                            self.follow = false;
                        }
                    }
                    _ => {}
                }
            }
            Event::Key(k)
                if k.modifiers.contains(KeyModifiers::ALT)
                    && !k.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                match k.code {
                    KeyCode::Char('i' | 'I') => {
                        let tab = &self.tabs[active];
                        let op = editing::toggle_inline(tab.document.source(), tab.selection, "*");
                        self.apply_edit(op);
                    }
                    KeyCode::Char('s' | 'S') => {
                        let current = self.tabs[active].path.clone();
                        self.save_as.open_save_as(current.as_deref());
                        self.follow = false;
                    }
                    KeyCode::Char(d @ '1'..='6') => {
                        let level = (d as u8 - b'0') as usize;
                        let tab = &self.tabs[active];
                        let op = editing::set_heading(tab.document.source(), tab.selection, level);
                        self.apply_edit(op);
                    }
                    _ => {}
                }
            }
            Event::Key(k)
                if !k.modifiers.contains(KeyModifiers::CONTROL)
                    && !k.modifiers.contains(KeyModifiers::ALT)
                    && k.code == KeyCode::F(12) =>
            {
                let current = self.tabs[active].path.clone();
                self.save_as.open_save_as(current.as_deref());
                self.follow = false;
            }
            Event::Key(k) => {
                if self.tabs[active].selection.range().is_empty()
                    && !k.modifiers.contains(KeyModifiers::SHIFT)
                    && !k.modifiers.contains(KeyModifiers::CONTROL)
                    && k.code == KeyCode::Char(' ')
                    && let Some(task) = page
                        .task_at_cursor(self.tabs[active].selection.cursor)
                        .cloned()
                {
                    self.toggle_task(&task);
                    return false;
                }
                let tab = &mut self.tabs[active];
                if tab.selection.range().is_empty()
                    && !k.modifiers.contains(KeyModifiers::SHIFT)
                    && !k.modifiers.contains(KeyModifiers::CONTROL)
                    && let Some((open_tag_start, default_open, currently_open)) =
                        page.details_header_at(page.caret.0)
                {
                    match k.code {
                        KeyCode::Enter | KeyCode::Char(' ') => {
                            set_details_open(
                                &mut tab.details_open,
                                open_tag_start,
                                default_open,
                                !currently_open,
                            );
                            tab.revealed_details = None;
                            tab.selection = Selection::at(page.rows[page.caret.0].hit(0));
                            tab.last_match = None;
                            tab.preferred_caret = None;
                            return false;
                        }
                        KeyCode::Right => {
                            if currently_open {
                                tab.revealed_details = Some(open_tag_start);
                                tab.last_match = None;
                                tab.preferred_caret = None;
                                return false;
                            }
                            let block_end = page.rows[page.caret.0].end();
                            if tab.selection.cursor < block_end {
                                tab.selection = Selection::at(block_end);
                                tab.last_match = None;
                                tab.preferred_caret = None;
                                return false;
                            }
                        }
                        KeyCode::Left if !currently_open => {
                            let block_start = page.rows[page.caret.0].hit(0);
                            if tab.selection.cursor > block_start {
                                tab.selection = Selection::at(block_start);
                                tab.last_match = None;
                                tab.preferred_caret = None;
                                return false;
                            }
                        }
                        _ => {}
                    }
                }
                if !k.modifiers.contains(KeyModifiers::CONTROL)
                    && matches!(k.code, KeyCode::Enter | KeyCode::Tab | KeyCode::BackTab)
                {
                    let smart = {
                        let tab = &self.tabs[active];
                        let preview = tab.document.preview(&mut self.syntax);
                        match k.code {
                            KeyCode::Enter if !k.modifiers.contains(KeyModifiers::SHIFT) => {
                                editing::smart_enter(
                                    &tab.document.text,
                                    tab.selection,
                                    tab.newline,
                                    preview,
                                )
                            }
                            KeyCode::Tab if !k.modifiers.contains(KeyModifiers::SHIFT) => {
                                editing::indent_list(
                                    &tab.document.text,
                                    tab.selection,
                                    false,
                                    preview,
                                )
                            }
                            KeyCode::BackTab => editing::indent_list(
                                &tab.document.text,
                                tab.selection,
                                true,
                                preview,
                            ),
                            KeyCode::Tab if k.modifiers.contains(KeyModifiers::SHIFT) => {
                                editing::indent_list(
                                    &tab.document.text,
                                    tab.selection,
                                    true,
                                    preview,
                                )
                            }
                            _ => None,
                        }
                    };
                    if let Some(op) = smart {
                        self.apply_edit(op);
                        return false;
                    }
                }
                let tab = &mut self.tabs[active];
                match key_action(
                    k.code,
                    page,
                    || tab.document.source(),
                    tab.selection,
                    tab.newline,
                    k.modifiers,
                ) {
                    Action::Ignore => {}
                    Action::Move(offset) => {
                        let (row, x) = page.caret;
                        tab.preferred_caret = match k.code {
                            KeyCode::Home => Some((row, 0)),
                            KeyCode::End => Some((row, u16::MAX)),
                            KeyCode::Up => page.row_above(row).map(|i| (i, x)),
                            KeyCode::Down => page.row_below(row).map(|i| (i, x)),
                            _ => None,
                        }
                        .map(|(i, col)| page.caret_hint(i, col, offset));
                        tab.selection.move_to(
                            offset,
                            k.modifiers.contains(KeyModifiers::SHIFT) && k.code != KeyCode::Esc,
                        );
                        tab.last_match = None;
                    }
                    Action::Replace(range, value) => {
                        tab.preferred_caret = None;
                        tab.last_match = None;
                        if tab
                            .revealed_inline_image
                            .is_some_and(|start| range.start < start)
                        {
                            tab.revealed_inline_image = None;
                        }
                        tab.adjust_details_after_edit(&range, value.len());
                        update_stable_preview(
                            &mut tab.stable_image_preview,
                            &range,
                            &value,
                            &tab.document.text,
                        );
                        tab.selection = Selection::at(tab.document.replace(
                            tab.selection,
                            range,
                            &value,
                            typed_at,
                        ));
                    }
                }
            }
            _ => {}
        }
        false
    }

    fn is_dragging(&self) -> bool {
        self.tabs[self.active].selection.drag_reveal.is_some()
    }

    fn drag_scroll_deadline(&self) -> Option<Instant> {
        self.is_dragging()
            .then(|| self.drag_scroll.deadline())
            .flatten()
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_drag_scroll(
        &mut self,
        page: &layout::Page<'_>,
        top: usize,
        height: u16,
        direction: ScrollDirection,
        column: u16,
        outside_body: bool,
        step: bool,
    ) {
        if height == 0 {
            self.drag_scroll.stop_scrolling();
            return;
        }
        let tab = &mut self.tabs[self.active];
        let doc_len = tab.document.text.byte_len();
        let target = drag_scroll_target(
            page,
            top,
            height,
            doc_len,
            direction,
            column,
            outside_body,
            step,
        );
        tab.top = page.anchor(target.next_top);
        tab.selection.cursor = target.offset;
        tab.preferred_caret = (!page.rows[target.row_index].preview_only)
            .then(|| page.caret_hint(target.row_index, target.hint_column, target.offset));
        self.clicks = Clicks::default();
        self.follow = false;
        if !target.can_scroll_more {
            self.drag_scroll.stop_scrolling();
        }
    }

    fn tick_drag_scroll(
        &mut self,
        page: &layout::Page<'_>,
        top: usize,
        height: u16,
        now: Instant,
    ) {
        if !self.is_dragging() || height == 0 {
            self.drag_scroll.reset();
            return;
        }
        let Some(step) = self.drag_scroll.on_tick(now) else {
            return;
        };
        self.apply_drag_scroll(
            page,
            top,
            height,
            step.direction,
            step.column,
            step.outside_body,
            true,
        );
    }

    #[cfg(test)]
    fn send(
        &mut self,
        input: Event,
        width: u16,
        height: u16,
        now: Instant,
    ) -> bool {
        // Keep image geometry and decode completions frozen while a mouse
        // gesture is in progress so row heights and hit targets stay stationary
        // until MouseUp resolves.
        let dragging = self.is_dragging();
        self.images.set_gesture_frozen(dragging);
        if !dragging {
            self.images.poll_finished();
        }
        let bar = render::TabBar::new(&self.tabs, self.active, self.first_visible, width, height);
        let body_height =
            height.saturating_sub(self.footer_height(height, bar.height()) + bar.height());
        let view = layout::View {
            width,
            height: body_height,
            kitty: self.kitty,
        };
        let window;
        let mut page;
        let top;
        let dragging = self.is_dragging();
        {
            let tab = &mut self.tabs[self.active];
            let index = tab.document.preview(&mut self.syntax);
            let focus = if self.follow {
                tab.selection.cursor
            } else {
                tab.top.offset
            };
            window = view.window_with_state(
                &tab.document.text,
                index,
                focus,
                tab.stable_image_preview.as_ref(),
                &tab.details_open,
            );
            let mut img_ctx = layout::ImageContext {
                store: &mut self.images,
                base_dir: tab.path.as_deref().and_then(Path::parent),
                cell: self.cell,
                revealed_inline: tab.revealed_inline_image,
                stable_preview: tab.stable_image_preview.as_ref(),
                kitty_graphics: self.kitty_graphics,
            };
            let details_ctx = layout::DetailsContext {
                open: &tab.details_open,
                revealed: tab.revealed_details,
            };
            page = view.page_with_state(
                &window,
                index,
                tab.selection,
                active_highlights(&self.find, tab),
                Some(&mut img_ctx),
                Some(&details_ctx),
            );
            page.prefer_hint(tab.preferred_caret, tab.selection.cursor);
            let mut resolved = page.resolve(tab.top);
            if self.follow {
                resolved = if self.find.is_open() {
                    page.follow_match(resolved, body_height)
                } else {
                    page.follow(resolved, body_height)
                };
            } else if !dragging && page.start + page.source.len() == tab.document.text.byte_len() {
                resolved = resolved.min(page.first_visible_above(page.rows.len() - 1, body_height));
            }
            page.prepare_visible_images(&mut self.images, resolved, body_height);
            sync_tab_image_state(tab, &page);
            tab.top = page.anchor(resolved);
            top = resolved;
        }
        let quit = self.dispatch(input, &bar, view, page, top, now);
        self.images.set_gesture_frozen(self.is_dragging());
        quit
    }
}

fn update_stable_preview(
    preview: &mut Option<layout::StableBlockPreview>,
    range: &Range<usize>,
    inserted: &str,
    before: &Rope,
) {
    let Some(active) = preview.as_mut() else {
        return;
    };
    if inserted.contains(['\r', '\n'])
        || range.start < active.line_start
        || range.end > active.line_end
        || (range.start == active.line_start && range.end == active.line_end)
        || before
            .byte_slice(range.clone())
            .chunks()
            .any(|c| c.contains(['\r', '\n']))
    {
        *preview = None;
        return;
    }
    active.line_end = active.line_end - range.len() + inserted.len();
}

fn sync_tab_image_state(
    tab: &mut Tab,
    page: &layout::Page<'_>,
) {
    if tab.selection.drag_reveal.is_some() || !page.contains_cursor {
        return;
    }
    // Preserve an active multi-line stable preview when scrolling leaves part
    // of its source range outside the layout window so plan_images could not
    // evaluate it.
    let keep_partial_stable = tab.stable_image_preview.as_ref().is_some_and(|stable| {
        (stable.line_start..=stable.line_end).contains(&tab.selection.cursor)
            && (stable.line_start < page.start || stable.line_end > page.start + page.source.len())
    });
    if !keep_partial_stable {
        tab.stable_image_preview = page.active_block_preview.clone();
    }
    if let Some(start) = tab.revealed_inline_image
        && !page.keeps_inline_reveal(start, tab.selection.cursor)
    {
        tab.revealed_inline_image = None;
    }
    if let Some(start) = tab.revealed_details
        && !page.keeps_details_reveal(start, tab.selection.cursor)
    {
        tab.revealed_details = None;
    }
}

fn step_editor<D, P, R, N>(
    editor: &mut Editor,
    size: ratatui::layout::Size,
    mut draw_fn: D,
    mut poll_fn: P,
    read_fn: R,
    mut now_fn: N,
) -> io::Result<bool>
where
    D: FnMut(&mut Editor, &layout::Page<'_>, usize, u16, u16, &render::TabBar) -> io::Result<()>,
    P: FnMut(Duration) -> io::Result<bool>,
    R: FnMut() -> io::Result<Event>,
    N: FnMut() -> Instant,
{
    // Preserve existing image geometry while a mouse drag is active or while
    // additional terminal input is already queued so filesystem changes cannot
    // shift click targets before queued input drains.
    let freeze_images = editor.is_dragging() || poll_fn(Duration::ZERO)?;
    editor.images.set_gesture_frozen(freeze_images);
    // Surface already-polled open errors without draining worker completions
    // here: decode completions wait until queued terminal input has been
    // drained inside `poll_next_input_or_image`.
    editor.apply_pending_open_error();
    let bar = render::TabBar::new(
        &editor.tabs,
        editor.active,
        editor.first_visible,
        size.width,
        size.height,
    );
    let height = size
        .height
        .saturating_sub(editor.footer_height(size.height, bar.height()) + bar.height());
    let view = layout::View {
        width: size.width,
        height,
        kitty: editor.kitty,
    };
    let window;
    let mut page;
    let top;
    {
        let dragging = editor.is_dragging();
        let tab = &mut editor.tabs[editor.active];
        let index = tab.document.preview(&mut editor.syntax);
        let focus = if editor.follow {
            tab.selection.cursor
        } else {
            tab.top.offset
        };
        window = view.window_with_state(
            &tab.document.text,
            index,
            focus,
            tab.stable_image_preview.as_ref(),
            &tab.details_open,
        );
        let mut img_ctx = layout::ImageContext {
            store: &mut editor.images,
            base_dir: tab.path.as_deref().and_then(Path::parent),
            cell: editor.cell,
            revealed_inline: tab.revealed_inline_image,
            stable_preview: tab.stable_image_preview.as_ref(),
            kitty_graphics: editor.kitty_graphics,
        };
        let details_ctx = layout::DetailsContext {
            open: &tab.details_open,
            revealed: tab.revealed_details,
        };
        page = view.page_with_state(
            &window,
            index,
            tab.selection,
            active_highlights(&editor.find, tab),
            Some(&mut img_ctx),
            Some(&details_ctx),
        );
        page.prefer_hint(tab.preferred_caret, tab.selection.cursor);
        let mut resolved = page.resolve(tab.top);
        if editor.follow {
            resolved = if editor.find.is_open() {
                page.follow_match(resolved, height)
            } else {
                page.follow(resolved, height)
            };
        } else if !dragging && page.start + page.source.len() == tab.document.text.byte_len() {
            resolved = resolved.min(page.first_visible_above(page.rows.len() - 1, height));
        }
        page.prepare_visible_images(&mut editor.images, resolved, height);
        sync_tab_image_state(tab, &page);
        tab.top = page.anchor(resolved);
        top = resolved;
    }
    draw_fn(editor, &page, top, size.width, height, &bar)?;
    let defer_images = editor.is_dragging();
    let drag_scroll_at = editor.drag_scroll_deadline();
    match poll_next_event(
        &mut editor.images,
        defer_images,
        drag_scroll_at,
        poll_fn,
        read_fn,
        &mut now_fn,
    )? {
        LoopEvent::ImageUpdate => Ok(false),
        LoopEvent::DragScrollTick => {
            editor.tick_drag_scroll(&page, top, height, now_fn());
            Ok(false)
        }
        LoopEvent::Input(input) => {
            if matches!(input, Event::Resize(..)) {
                editor.cell = images::CellSize::detect();
            }
            let quit = editor.dispatch(input, &bar, view, page, top, now_fn());
            Ok(quit)
        }
    }
}

fn edit(
    terminal: &mut DefaultTerminal,
    tabs: Vec<Tab>,
    caps: TerminalCapabilities,
    late_probe_filter: Option<LateProbeFilter>,
) -> io::Result<()> {
    let keyboard_enhancement = execute!(
        io::stdout(),
        PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
    )
    .is_ok();
    let _capture = Capture {
        kitty_graphics: caps.graphics,
        keyboard_enhancement,
    };
    execute!(
        io::stdout(),
        EnableMouseCapture,
        EnableShiftClick,
        EnableBracketedPaste
    )?;
    let mut editor = Editor::with_capabilities(tabs, caps);
    editor.cell = images::CellSize::detect();
    let late_filter = std::cell::RefCell::new(late_probe_filter);
    loop {
        let size = terminal.size()?;
        let quit = step_editor(
            &mut editor,
            size,
            |editor, page, top, width, height, bar| {
                let kitty_graphics = editor.kitty_graphics;
                let footer_rows = editor.footer_height(size.height, bar.height());
                if editor.save_as.is_open() {
                    let save_bar = render::SaveBar::new(&editor.save_as.view(), width);
                    render::draw(
                        terminal,
                        page,
                        top,
                        height,
                        render::Footer::Save(&save_bar),
                        bar,
                        kitty_graphics,
                        kitty_graphics.then_some(&mut editor.images),
                    )
                } else if editor.find.is_open() {
                    let find_bar = render::FindBar::new(&editor.find.view(), width, footer_rows);
                    render::draw(
                        terminal,
                        page,
                        top,
                        height,
                        render::Footer::Find(&find_bar),
                        bar,
                        kitty_graphics,
                        kitty_graphics.then_some(&mut editor.images),
                    )
                } else {
                    let link = page.link_at_cursor(editor.tabs[editor.active].selection.cursor);
                    let status = editor.status_for(link);
                    render::draw(
                        terminal,
                        page,
                        top,
                        height,
                        render::Footer::Status(&status),
                        bar,
                        kitty_graphics,
                        kitty_graphics.then_some(&mut editor.images),
                    )
                }
            },
            |timeout| match late_filter.borrow().as_ref() {
                Some(filter) => filter.poll(timeout, event::poll),
                None => event::poll(timeout),
            },
            || match late_filter.borrow_mut().as_mut() {
                Some(filter) => filter.read(event::poll, event::read),
                None => event::read(),
            },
            Instant::now,
        )?;
        if quit {
            return Ok(());
        }
    }
}

fn is_selection_event(kind: MouseEventKind) -> bool {
    matches!(
        kind,
        MouseEventKind::Down(MouseButton::Left)
            | MouseEventKind::Drag(MouseButton::Left)
            | MouseEventKind::Up(MouseButton::Left)
    )
}

fn page_scroll_bounds(
    page: &layout::Page<'_>,
    top: usize,
    height: u16,
    doc_len: usize,
) -> ScrollBounds {
    if height == 0 {
        return ScrollBounds {
            can_up: false,
            can_down: false,
        };
    }
    let max_top = page
        .first_visible_above(page.rows.len() - 1, height)
        .max(top);
    let page_reaches_eof = page.start + page.source.len() == doc_len;
    ScrollBounds {
        can_up: top > 0 || page.start > 0,
        can_down: top < max_top || !page_reaches_eof,
    }
}

struct DragScrollTarget {
    next_top: usize,
    row_index: usize,
    offset: usize,
    hint_column: u16,
    can_scroll_more: bool,
}

#[allow(clippy::too_many_arguments)]
fn drag_scroll_target(
    page: &layout::Page<'_>,
    top: usize,
    height: u16,
    doc_len: usize,
    direction: ScrollDirection,
    column: u16,
    outside_body: bool,
    step: bool,
) -> DragScrollTarget {
    let max_top = page
        .first_visible_above(page.rows.len() - 1, height)
        .max(top);
    let page_reaches_eof = page.start + page.source.len() == doc_len;
    match direction {
        ScrollDirection::Up => {
            let next_top = if step { top.saturating_sub(1) } else { top };
            let at_bof = next_top == 0 && page.start == 0;
            let row_index = next_top;
            let (offset, hint_column) = if outside_body && at_bof {
                (0, 0)
            } else if page.rows[row_index].preview_only {
                (page.rows[row_index].end(), column)
            } else {
                (page.rows[row_index].hit(column), column)
            };
            DragScrollTarget {
                next_top,
                row_index,
                offset,
                hint_column,
                can_scroll_more: !at_bof,
            }
        }
        ScrollDirection::Down => {
            let next_top = if step { (top + 1).min(max_top) } else { top };
            let at_eof = next_top == max_top && page_reaches_eof;
            let row_index = page
                .visible(next_top, height)
                .last()
                .map_or(next_top, |(i, _, _)| i);
            let (offset, hint_column) = if outside_body && at_eof {
                (page.rows[row_index].end(), u16::MAX)
            } else if page.rows[row_index].preview_only {
                (page.rows[row_index].end(), column)
            } else {
                (page.rows[row_index].hit(column), column)
            };
            DragScrollTarget {
                next_top,
                row_index,
                offset,
                hint_column,
                can_scroll_more: !at_eof,
            }
        }
    }
}

enum LoopEvent {
    Input(Event),
    ImageUpdate,
    DragScrollTick,
}

#[cfg(test)]
fn poll_next_input_or_image<P, R>(
    images: &mut images::ImageStore,
    defer_images: bool,
    poll_fn: P,
    read_fn: R,
) -> io::Result<Option<Event>>
where
    P: FnMut(Duration) -> io::Result<bool>,
    R: FnMut() -> io::Result<Event>,
{
    match poll_next_event(images, defer_images, None, poll_fn, read_fn, Instant::now)? {
        LoopEvent::Input(event) => Ok(Some(event)),
        LoopEvent::ImageUpdate | LoopEvent::DragScrollTick => Ok(None),
    }
}

fn poll_next_event<P, R, N>(
    images: &mut images::ImageStore,
    defer_images: bool,
    drag_scroll_at: Option<Instant>,
    mut poll_fn: P,
    mut read_fn: R,
    mut now_fn: N,
) -> io::Result<LoopEvent>
where
    P: FnMut(Duration) -> io::Result<bool>,
    R: FnMut() -> io::Result<Event>,
    N: FnMut() -> Instant,
{
    loop {
        // Always drain already-queued terminal input before applying completed
        // or failed background image updates or drag-scroll ticks so a mouse
        // release or move targets the rendered rows it was issued against and
        // rapid typing is never delayed by image decode bursts.
        if !poll_fn(Duration::ZERO)? {
            if let Some(deadline) = drag_scroll_at {
                let remaining = deadline.saturating_duration_since(now_fn());
                if remaining.is_zero() {
                    return Ok(LoopEvent::DragScrollTick);
                }
                if !poll_fn(remaining)? {
                    continue;
                }
            } else if !defer_images {
                if images.poll_finished() {
                    return Ok(LoopEvent::ImageUpdate);
                }
                let retry_wait = if let Some(deadline) = images.next_retry_at() {
                    let remaining = deadline.saturating_duration_since(now_fn());
                    if remaining.is_zero() {
                        return Ok(LoopEvent::ImageUpdate);
                    }
                    Some(remaining)
                } else {
                    None
                };
                let pending_wait = images.has_pending().then_some(Duration::from_millis(16));
                let wait = match (pending_wait, retry_wait) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (a, b) => a.or(b),
                };
                if let Some(timeout) = wait
                    && !poll_fn(timeout)?
                {
                    continue;
                }
            }
        }
        match read_fn()? {
            Event::Key(k) if k.kind == KeyEventKind::Release => continue,
            Event::Key(k)
                if !(KeyModifiers::SHIFT | KeyModifiers::CONTROL | KeyModifiers::ALT)
                    .contains(k.modifiers) =>
            {
                continue;
            }
            Event::Mouse(m)
                if !is_selection_event(m.kind)
                    && !matches!(
                        m.kind,
                        MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
                    ) =>
            {
                continue;
            }
            input => return Ok(LoopEvent::Input(input)),
        }
    }
}

enum Action {
    Ignore,
    Move(usize),
    Replace(Range<usize>, String),
}

fn key_action<'a>(
    code: KeyCode,
    page: &layout::Page,
    source: impl FnOnce() -> &'a str,
    selection: Selection,
    newline: &str,
    modifiers: KeyModifiers,
) -> Action {
    let extend = modifiers.contains(KeyModifiers::SHIFT);
    let cursor = selection.cursor;
    let range = selection.range();
    let (index, x) = page.caret;
    let row = &page.rows[index];
    let text = page.source;
    debug_assert!(page.contains_cursor);
    let local = cursor - page.start;
    debug_assert!(local > 0 || page.start == 0);
    let previous = || {
        text[..local]
            .grapheme_indices(true)
            .next_back()
            .map_or(page.start, |(i, _)| page.start + i)
    };
    let next = || cursor + text[local..].graphemes(true).next().map_or(0, str::len);
    match code {
        KeyCode::Left | KeyCode::Right if modifiers.contains(KeyModifiers::CONTROL) => {
            Action::Move(selection::word_jump(
                source(),
                cursor,
                code == KeyCode::Right,
            ))
        }
        KeyCode::Esc => Action::Move(cursor),
        KeyCode::Left if !extend && !range.is_empty() => Action::Move(range.start),
        KeyCode::Right if !extend && !range.is_empty() => Action::Move(range.end),
        KeyCode::Left => Action::Move(previous()),
        KeyCode::Right => Action::Move(next()),
        KeyCode::Up => match page.row_above(index) {
            Some(prev) => Action::Move(page.rows[prev].hit(x)),
            None => Action::Ignore,
        },
        KeyCode::Down => match page.row_below(index) {
            Some(next) => Action::Move(page.rows[next].hit(x)),
            None => Action::Ignore,
        },
        KeyCode::Home => Action::Move(row.home()),
        KeyCode::End => Action::Move(row.hit(u16::MAX)),
        KeyCode::Backspace | KeyCode::Delete if !range.is_empty() => {
            Action::Replace(range, String::new())
        }
        KeyCode::Backspace if cursor > 0 => Action::Replace(previous()..cursor, String::new()),
        KeyCode::Delete if local < text.len() => Action::Replace(cursor..next(), String::new()),
        KeyCode::Char(c) if !c.is_control() => Action::Replace(range, c.to_string()),
        KeyCode::Enter => Action::Replace(range, newline.into()),
        KeyCode::Tab => Action::Replace(range, "\t".into()),
        _ => Action::Ignore,
    }
}
