use std::collections::VecDeque;
#[cfg(all(unix, not(target_os = "macos")))]
use std::fs;
use std::io;
#[cfg(unix)]
use std::io::IsTerminal;
use std::io::Write;
use std::time::Duration;
use std::time::Instant;

use crossterm::event::Event;
use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use crossterm::event::KeyEventKind;
use crossterm::event::KeyModifiers;

use super::TerminalCapabilities;

#[cfg(any(unix, test))]
pub(crate) fn kitty_graphics_probe_reply(data: &[u8]) -> Option<bool> {
    let body = std::str::from_utf8(data).ok()?;
    let rest = body.strip_prefix('G')?;
    let (header, payload) = rest.split_once(';')?;
    if !header.split(',').any(|kv| kv == "i=31") {
        return None;
    }
    Some(payload == "OK")
}

#[cfg(test)]
pub(crate) fn is_kitty_graphics_probe_ok(data: &[u8]) -> bool {
    kitty_graphics_probe_reply(data) == Some(true)
}

#[cfg(any(unix, test))]
#[derive(Default)]
pub(crate) struct CapabilityProbeActor {
    pub(crate) sizing: bool,
    pub(crate) graphics: bool,
    pub(crate) saw_cpr: bool,
    pub(crate) saw_probe_reply: bool,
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
pub struct LateProbeFilter {
    buffered: VecDeque<Event>,
    state: LateProbeState,
    active: bool,
    split_esc_deadline: Option<Instant>,
}

impl LateProbeFilter {
    #[cfg(any(unix, test))]
    pub fn new() -> Self {
        Self {
            buffered: VecDeque::new(),
            state: LateProbeState::Idle,
            active: true,
            split_esc_deadline: Some(Instant::now() + Duration::from_secs(2)),
        }
    }

    #[cfg(any(unix, test))]
    pub fn from_partial_probe(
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

    pub fn poll<P>(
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

    pub fn read<P, R>(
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

    pub(crate) fn feed(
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
pub fn detect_kitty_capabilities() -> (TerminalCapabilities, Option<LateProbeFilter>) {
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
pub fn detect_kitty_capabilities() -> (TerminalCapabilities, Option<LateProbeFilter>) {
    (detect_text_sizing_only(), None)
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use crossterm::event::KeyCode;
    use crossterm::event::KeyModifiers;

    use crate::document::Document;
    use crate::images::write_test_png;
    use crate::tabs::Tab;

    #[test]
    fn kitty_capability_probe_parsing_and_sizing_only_rendering() {
        use crossterm::event::Event;

        // Kitty graphics probe response parsing recognizes only a matching
        // `i=31` `OK` reply, and `vtparse::VTParser` + `CapabilityProbeActor`
        // decodes split APC + CPR replies independently.
        assert!(crate::terminal::is_kitty_graphics_probe_ok(b"Gi=31;OK"));
        assert!(crate::terminal::is_kitty_graphics_probe_ok(b"Gi=31,p=0;OK"));
        assert!(!crate::terminal::is_kitty_graphics_probe_ok(
            b"Gi=31;ENOTSUP"
        ));
        assert!(!crate::terminal::is_kitty_graphics_probe_ok(b"Gi=99;OK"));
        assert!(!crate::terminal::is_kitty_graphics_probe_ok(b"not_kitty"));

        let mut vt = vtparse::VTParser::new();
        let mut actor = crate::terminal::CapabilityProbeActor::default();
        for chunk in [
            &b"ignored"[..],
            &b"\x1b"[..],
            &b"_Gi="[..],
            &b"31;OK\x1b"[..],
            &b"\\\x1b[1;3R"[..],
        ] {
            vt.parse(chunk, &mut actor);
        }
        assert!(actor.saw_cpr);
        assert!(actor.sizing);
        assert!(actor.graphics);
        assert!(vt.is_ground());

        let mut vt_plain = vtparse::VTParser::new();
        let mut actor_plain = crate::terminal::CapabilityProbeActor::default();
        vt_plain.parse(b"\x1b_Gi=31;ENOTSUP\x1b\\\x1b[1;2R", &mut actor_plain);
        assert!(actor_plain.saw_cpr);
        assert!(!actor_plain.sizing);
        assert!(!actor_plain.graphics);
        assert!(vt_plain.is_ground());

        let mut vt_gfx_only = vtparse::VTParser::new();
        let mut actor_gfx_only = crate::terminal::CapabilityProbeActor::default();
        vt_gfx_only.parse(b"\x1b_Gi=31;OK\x9c\x1b[1;2R", &mut actor_gfx_only);
        assert!(actor_gfx_only.saw_cpr);
        assert!(!actor_gfx_only.sizing);
        assert!(actor_gfx_only.graphics);
        assert!(vt_gfx_only.is_ground());

        // A terminal with text sizing only (no Kitty graphics) keeps scaled H1
        // headings while rendering images as placeholders with zero Kitty
        // graphics escapes.
        let dir = tempfile::tempdir().unwrap();
        write_test_png(&dir.path().join("demo.png"), 40, 40, [40, 120, 200, 255]);
        let note = dir.path().join("sizing_only.md");
        let src = "# Title\n\n![Demo](demo.png)\n";
        let mut ed = crate::editor::Editor::with_capabilities(
            vec![Tab::new(note, Document::new(src.into()))],
            crate::terminal::TerminalCapabilities {
                sizing: true,
                graphics: false,
            },
        );
        ed.images = crate::images::ImageStore::synchronous();
        let mut rendered_out = Vec::new();
        let backend = ratatui::backend::CrosstermBackend::new(Vec::<u8>::new());
        let mut terminal = ratatui::Terminal::with_options(
            backend,
            ratatui::TerminalOptions {
                viewport: ratatui::Viewport::Fixed(ratatui::layout::Rect::new(0, 0, 60, 12)),
            },
        )
        .unwrap();
        let mut saw_placeholder = false;
        let mut saw_scaled_heading = false;
        let _ = crate::editor::step_editor(
            &mut ed,
            ratatui::layout::Size::new(60, 12),
            |editor, page, top, _w, height, bar| {
                saw_scaled_heading = page.rows.iter().any(|r| r.scale > 1);
                saw_placeholder = page.rows.iter().any(|r| {
                    matches!(
                        &r.block_image,
                        Some(crate::layout::BlockImageRow::Label {
                            text,
                            kind: crate::layout::ImageLabelKind::Plain,
                            ..
                        }) if text == "[Image: Demo]"
                    )
                });
                let status = editor.status();
                let kitty_graphics = editor.kitty_graphics;
                let images = kitty_graphics.then_some(&mut editor.images);
                crate::render::draw_frame(
                    &mut terminal,
                    &mut rendered_out,
                    page,
                    top,
                    height,
                    crate::render::Footer::Status(&status),
                    bar,
                    kitty_graphics,
                    images,
                )
            },
            |_timeout| Ok(true),
            || {
                Ok(Event::Key(crossterm::event::KeyEvent::new(
                    KeyCode::Esc,
                    KeyModifiers::NONE,
                )))
            },
            Instant::now,
        )
        .unwrap();
        assert!(
            saw_scaled_heading,
            "sizing-only terminal must keep scaled headings"
        );
        assert!(
            saw_placeholder,
            "sizing-only terminal must render image placeholders instead of blank Kitty boxes"
        );
        let out_str = String::from_utf8_lossy(&rendered_out);
        assert!(
            !out_str.contains("\x1b_G"),
            "sizing-only terminal must not emit Kitty graphics escape sequences"
        );
    }

    #[test]
    fn late_probe_filter_consumes_partial_and_delayed_replies() {
        use crossterm::event::Event;

        // LateProbeFilter discards a late `Gi=31;OK` reply after probe timeout
        // while preserving user typing that follows it.
        let late = crate::terminal::LateProbeFilter::new();
        let late_raw = std::cell::RefCell::new(std::collections::VecDeque::from([
            Event::Key(crossterm::event::KeyEvent::new(
                KeyCode::Char('_'),
                KeyModifiers::ALT,
            )),
            Event::Key(crossterm::event::KeyEvent::new(
                KeyCode::Char('G'),
                KeyModifiers::SHIFT,
            )),
            Event::Key(crossterm::event::KeyEvent::new(
                KeyCode::Char('i'),
                KeyModifiers::NONE,
            )),
            Event::Key(crossterm::event::KeyEvent::new(
                KeyCode::Char('='),
                KeyModifiers::NONE,
            )),
            Event::Key(crossterm::event::KeyEvent::new(
                KeyCode::Char('3'),
                KeyModifiers::NONE,
            )),
            Event::Key(crossterm::event::KeyEvent::new(
                KeyCode::Char('1'),
                KeyModifiers::NONE,
            )),
            Event::Key(crossterm::event::KeyEvent::new(
                KeyCode::Char(';'),
                KeyModifiers::NONE,
            )),
            Event::Key(crossterm::event::KeyEvent::new(
                KeyCode::Char('O'),
                KeyModifiers::SHIFT,
            )),
            Event::Key(crossterm::event::KeyEvent::new(
                KeyCode::Char('K'),
                KeyModifiers::SHIFT,
            )),
            Event::Key(crossterm::event::KeyEvent::new(
                KeyCode::Char('\\'),
                KeyModifiers::ALT,
            )),
            Event::Key(crossterm::event::KeyEvent::new(
                KeyCode::Char('x'),
                KeyModifiers::NONE,
            )),
        ]));
        let mut late_store = crate::images::ImageStore::default();
        let late_cell = std::cell::RefCell::new(late);
        let ev = crate::terminal::poll_next_input_or_image(
            &mut late_store,
            false,
            |timeout| {
                late_cell
                    .borrow()
                    .poll(timeout, |_| Ok(!late_raw.borrow().is_empty()))
            },
            || {
                late_cell.borrow_mut().read(
                    |_| Ok(!late_raw.borrow().is_empty()),
                    || Ok(late_raw.borrow_mut().pop_front().expect("late")),
                )
            },
        )
        .unwrap();
        assert_eq!(
            ev,
            Some(Event::Key(crossterm::event::KeyEvent::new(
                KeyCode::Char('x'),
                KeyModifiers::NONE,
            )))
        );
        assert!(!late_cell.borrow().active);

        // A reply split across the probe timeout (`\x1b_Gi=31;` parsed by
        // vtparse, `OK\x1b\\` arriving later via Crossterm) discards the
        // trailing payload, and split ST (`\x1b` before `\`) or split CSI
        // (`\x1b[1;3` before `R`) also discards only its trailing byte.
        let partial = std::cell::RefCell::new(
            crate::terminal::LateProbeFilter::from_partial_probe(b"\x1b_Gi=31;", true),
        );
        let partial_raw = std::cell::RefCell::new(std::collections::VecDeque::from([
            Event::Key(crossterm::event::KeyEvent::new(
                KeyCode::Char('O'),
                KeyModifiers::SHIFT,
            )),
            Event::Key(crossterm::event::KeyEvent::new(
                KeyCode::Char('K'),
                KeyModifiers::SHIFT,
            )),
            Event::Key(crossterm::event::KeyEvent::new(
                KeyCode::Char('\\'),
                KeyModifiers::ALT,
            )),
            Event::Key(crossterm::event::KeyEvent::new(
                KeyCode::Char('y'),
                KeyModifiers::NONE,
            )),
        ]));
        let ev_partial = crate::terminal::poll_next_input_or_image(
            &mut late_store,
            false,
            |timeout| {
                partial
                    .borrow()
                    .poll(timeout, |_| Ok(!partial_raw.borrow().is_empty()))
            },
            || {
                partial.borrow_mut().read(
                    |_| Ok(!partial_raw.borrow().is_empty()),
                    || Ok(partial_raw.borrow_mut().pop_front().expect("partial")),
                )
            },
        )
        .unwrap();
        assert_eq!(
            ev_partial,
            Some(Event::Key(crossterm::event::KeyEvent::new(
                KeyCode::Char('y'),
                KeyModifiers::NONE,
            )))
        );
        assert!(!partial.borrow().active);

        // Split ST backslash after completed APC (`awaiting_apc = false`) and
        // split CSI final byte (`R`) are swallowed without leaking into the
        // doc.
        for (tail, awaiting, leaked_byte) in [
            (&b"\x1b_Gi=31;OK\x1b"[..], false, '\\'),
            (&b"\x1b[1;3"[..], false, 'R'),
        ] {
            let f = std::cell::RefCell::new(crate::terminal::LateProbeFilter::from_partial_probe(
                tail, awaiting,
            ));
            let q = std::cell::RefCell::new(std::collections::VecDeque::from([
                Event::Key(crossterm::event::KeyEvent::new(
                    KeyCode::Char(leaked_byte),
                    KeyModifiers::NONE,
                )),
                Event::Key(crossterm::event::KeyEvent::new(
                    KeyCode::Char('k'),
                    KeyModifiers::NONE,
                )),
            ]));
            let got = crate::terminal::poll_next_input_or_image(
                &mut late_store,
                false,
                |t| f.borrow().poll(t, |_| Ok(!q.borrow().is_empty())),
                || {
                    f.borrow_mut().read(
                        |_| Ok(!q.borrow().is_empty()),
                        || Ok(q.borrow_mut().pop_front().expect("tail")),
                    )
                },
            )
            .unwrap();
            assert_eq!(
                got,
                Some(Event::Key(crossterm::event::KeyEvent::new(
                    KeyCode::Char('k'),
                    KeyModifiers::NONE,
                )))
            );
        }

        // `InConfirmedBody` exits after `OK` when a raw 0x9c C1 ST was dropped
        // by Crossterm.
        let c1_filter = std::cell::RefCell::new(
            crate::terminal::LateProbeFilter::from_partial_probe(b"\x1b_Gi=31;", true),
        );
        let c1_raw = std::cell::RefCell::new(std::collections::VecDeque::from([
            Event::Key(crossterm::event::KeyEvent::new(
                KeyCode::Char('O'),
                KeyModifiers::SHIFT,
            )),
            Event::Key(crossterm::event::KeyEvent::new(
                KeyCode::Char('K'),
                KeyModifiers::SHIFT,
            )),
            Event::Key(crossterm::event::KeyEvent::new(
                KeyCode::Char('h'),
                KeyModifiers::NONE,
            )),
        ]));
        let ev_c1 = crate::terminal::poll_next_input_or_image(
            &mut late_store,
            false,
            |t| {
                c1_filter
                    .borrow()
                    .poll(t, |_| Ok(!c1_raw.borrow().is_empty()))
            },
            || {
                c1_filter.borrow_mut().read(
                    |_| Ok(!c1_raw.borrow().is_empty()),
                    || Ok(c1_raw.borrow_mut().pop_front().expect("c1")),
                )
            },
        )
        .unwrap();
        assert_eq!(
            ev_c1,
            Some(Event::Key(crossterm::event::KeyEvent::new(
                KeyCode::Char('h'),
                KeyModifiers::NONE,
            )))
        );

        // Partial ESC at probe timeout followed by `[1;3R` is swallowed even
        // when `awaiting_apc` is false (graphics reply already received).
        let partial_esc = std::cell::RefCell::new(
            crate::terminal::LateProbeFilter::from_partial_probe(b"\x1b_Gi=31;OK\x1b\\\x1b", false),
        );
        let partial_csi_q = std::cell::RefCell::new(std::collections::VecDeque::from(
            "[1;3RQ"
                .chars()
                .map(|c| {
                    Event::Key(crossterm::event::KeyEvent::new(
                        KeyCode::Char(c),
                        KeyModifiers::NONE,
                    ))
                })
                .collect::<Vec<_>>(),
        ));
        let got_after_csi = crate::terminal::poll_next_input_or_image(
            &mut late_store,
            false,
            |t| {
                partial_esc
                    .borrow()
                    .poll(t, |_| Ok(!partial_csi_q.borrow().is_empty()))
            },
            || {
                partial_esc.borrow_mut().read(
                    |_| Ok(!partial_csi_q.borrow().is_empty()),
                    || Ok(partial_csi_q.borrow_mut().pop_front().expect("csi")),
                )
            },
        )
        .unwrap();
        assert_eq!(
            got_after_csi,
            Some(Event::Key(crossterm::event::KeyEvent::new(
                KeyCode::Char('Q'),
                KeyModifiers::NONE,
            )))
        );
    }
}
