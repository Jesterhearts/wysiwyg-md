use std::collections::VecDeque;
#[cfg(not(target_os = "macos"))]
use std::fs;
use std::io;
use std::os::fd::AsFd;
use std::os::fd::BorrowedFd;
#[cfg(test)]
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::time::Duration;
use std::time::Instant;

use crossterm::event::Event;
use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use crossterm::event::KeyEventKind;
use crossterm::event::KeyEventState;
use crossterm::event::KeyModifiers;
use crossterm::event::MediaKeyCode;
use crossterm::event::ModifierKeyCode;
use crossterm::event::MouseButton;
use crossterm::event::MouseEvent;
use crossterm::event::MouseEventKind;
use rustix::event::PollFd;
use rustix::event::PollFlags;
use rustix::event::Timespec;
use vtparse::CsiParam;
use vtparse::VTActor;
use vtparse::VTParser;

use super::TerminalTheme;
use super::probe::kitty_graphics_probe_reply;
use super::probe::parse_osc_rgb;
use super::probe::theme_from_rgb;

const ESC_TIMEOUT: Duration = Duration::from_millis(50);
const PARTIAL_SEQ_TIMEOUT: Duration = Duration::from_millis(250);
const MAX_DRAIN_BYTES: usize = 4096;

pub(super) enum RawInputFd {
    Stdin(io::Stdin),
    #[cfg(not(target_os = "macos"))]
    File(fs::File),
    #[cfg(test)]
    Owned(OwnedFd),
}

impl RawInputFd {
    pub(super) fn as_fd(&self) -> BorrowedFd<'_> {
        match self {
            Self::Stdin(stdin) => stdin.as_fd(),
            #[cfg(not(target_os = "macos"))]
            Self::File(file) => file.as_fd(),
            #[cfg(test)]
            Self::Owned(fd) => fd.as_fd(),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct PendingProbes {
    pub(super) apc: bool,
    pub(super) osc11: bool,
    pub(super) dsr: bool,
    pub(super) cpr: bool,
}

impl PendingProbes {
    pub(super) fn any(self) -> bool {
        self.apc || self.osc11 || self.dsr || self.cpr
    }
}

pub(super) enum RawPoll {
    Ready,
    Theme { theme: TerminalTheme, handoff: bool },
    Timeout,
    Handoff(Duration),
}

pub(super) enum RawRead {
    Event(Event),
    Theme { theme: TerminalTheme, handoff: bool },
    Handoff,
}

#[derive(Clone, Debug)]
enum RawEscapeState {
    Ground,
    /// `run_unix_probe` ended right after a bare `0x1b`; finish the sequence
    /// if a sequence introducer arrives shortly after handoff.
    PendingPartialEsc {
        expires_at: Instant,
    },
    /// Saw a fresh `0x1b` while `vtparse` was in `Ground`. Wait briefly for a
    /// sequence introducer or an Alt-modified key before emitting bare `Esc`.
    PendingEsc {
        expires_at: Instant,
    },
    /// Saw `\x1bO` (SS3). Wait briefly for the final SS3 key byte.
    PendingSs3 {
        expires_at: Instant,
    },
    /// Saw `\x1b` followed by the lead byte of a UTF-8 sequence; attach `ALT`
    /// to the next decoded character.
    PendingAltUtf8,
    /// Saw `\x1b[M` (legacy X10 mouse); collect its 3 raw payload bytes.
    PendingNormalMouse {
        bytes: [u8; 3],
        len: usize,
        expires_at: Instant,
    },
    /// Saw `\x1b[[` (Linux virtual console F1-F5 prefix); wait briefly for
    /// the final `A`..=`E` byte.
    PendingLinuxFn {
        expires_at: Instant,
    },
    /// Saw `\x1b[200~` (bracketed paste start); collect raw bytes verbatim
    /// without interpreting escape sequences until `\x1b[201~`.
    InBracketedPaste(Vec<u8>),
}

struct RawInputActor {
    buffered: VecDeque<Event>,
    pending: PendingProbes,
    dsr_theme: Option<TerminalTheme>,
    osc11_theme: Option<TerminalTheme>,
    theme_update: Option<TerminalTheme>,
    alt_next: bool,
    start_paste: bool,
    start_normal_mouse: bool,
    start_linux_fn: bool,
}

impl RawInputActor {
    fn new(
        pending: PendingProbes,
        dsr_theme: Option<TerminalTheme>,
        osc11_theme: Option<TerminalTheme>,
    ) -> Self {
        Self {
            buffered: VecDeque::new(),
            pending,
            dsr_theme,
            osc11_theme,
            theme_update: None,
            alt_next: false,
            start_paste: false,
            start_normal_mouse: false,
            start_linux_fn: false,
        }
    }
}

struct WinchWatcher {
    receiver: UnixStream,
    sig_id: Option<signal_hook::SigId>,
}

impl WinchWatcher {
    fn register() -> Option<Self> {
        let (receiver, sender) = UnixStream::pair().ok()?;
        receiver.set_nonblocking(true).ok()?;
        sender.set_nonblocking(true).ok()?;
        let sig_id =
            signal_hook::low_level::pipe::register(signal_hook::consts::SIGWINCH, sender).ok()?;
        Some(Self {
            receiver,
            sig_id: Some(sig_id),
        })
    }

    #[cfg(test)]
    fn from_receiver(receiver: UnixStream) -> Self {
        let _ = receiver.set_nonblocking(true);
        Self {
            receiver,
            sig_id: None,
        }
    }

    fn drain(&self) -> bool {
        let mut saw_any = false;
        let mut buf = [0u8; 256];
        loop {
            match rustix::io::read(self.receiver.as_fd(), &mut buf) {
                Ok(0) => break,
                Ok(_) => saw_any = true,
                Err(rustix::io::Errno::INTR) => continue,
                Err(_) => break,
            }
        }
        saw_any
    }
}

impl Drop for WinchWatcher {
    fn drop(&mut self) {
        if let Some(id) = self.sig_id.take() {
            signal_hook::low_level::unregister(id);
        }
    }
}

/// Reads raw bytes from the TTY before Crossterm initializes its Unix event
/// reader so late probe replies (especially `CSI ? 997 ; 1/2 n`, which stalls
/// Crossterm 0.29's `parse_csi`, plus `OSC 11` and Kitty `APC` replies) are
/// consumed cleanly without leaking into the editor or blocking input. Also
/// watches `SIGWINCH` so terminal resizes and font-size changes still emit
/// `Event::Resize` while this reader owns input.
pub(super) struct RawLateProbeReader {
    fd: RawInputFd,
    winch: Option<WinchWatcher>,
    parser: VTParser,
    actor: RawInputActor,
    raw_state: RawEscapeState,
    seq_deadline: Option<Instant>,
}

impl RawLateProbeReader {
    pub(super) fn new(
        fd: RawInputFd,
        parser: VTParser,
        partial_was_bare_esc: bool,
        pending: PendingProbes,
        dsr_theme: Option<TerminalTheme>,
        osc11_theme: Option<TerminalTheme>,
    ) -> Self {
        Self::with_winch(
            fd,
            WinchWatcher::register(),
            parser,
            partial_was_bare_esc,
            pending,
            dsr_theme,
            osc11_theme,
        )
    }

    fn with_winch(
        fd: RawInputFd,
        winch: Option<WinchWatcher>,
        parser: VTParser,
        partial_was_bare_esc: bool,
        pending: PendingProbes,
        dsr_theme: Option<TerminalTheme>,
        osc11_theme: Option<TerminalTheme>,
    ) -> Self {
        let now = Instant::now();
        let (parser, raw_state, seq_deadline) = if partial_was_bare_esc {
            (
                VTParser::new(),
                RawEscapeState::PendingPartialEsc {
                    expires_at: now + PARTIAL_SEQ_TIMEOUT,
                },
                None,
            )
        } else if !parser.is_ground() {
            (
                parser,
                RawEscapeState::Ground,
                Some(now + PARTIAL_SEQ_TIMEOUT),
            )
        } else {
            (parser, RawEscapeState::Ground, None)
        };
        Self {
            fd,
            winch,
            parser,
            actor: RawInputActor::new(pending, dsr_theme, osc11_theme),
            raw_state,
            seq_deadline,
        }
    }

    #[cfg(test)]
    pub(super) fn pending(&self) -> PendingProbes {
        self.actor.pending
    }

    fn can_handoff(&self) -> bool {
        self.actor.buffered.is_empty()
            && self.parser.is_ground()
            && matches!(self.raw_state, RawEscapeState::Ground)
            && !self.actor.pending.any()
    }

    fn next_timer(&self) -> Option<Instant> {
        let state_timer = match &self.raw_state {
            RawEscapeState::PendingPartialEsc { expires_at }
            | RawEscapeState::PendingEsc { expires_at }
            | RawEscapeState::PendingSs3 { expires_at }
            | RawEscapeState::PendingNormalMouse { expires_at, .. }
            | RawEscapeState::PendingLinuxFn { expires_at } => Some(*expires_at),
            RawEscapeState::Ground
            | RawEscapeState::PendingAltUtf8
            | RawEscapeState::InBracketedPaste(_) => None,
        };
        [state_timer, self.seq_deadline].into_iter().flatten().min()
    }

    fn check_winch_nonblocking(&mut self) {
        if self.winch.as_ref().is_some_and(WinchWatcher::drain) {
            let (cols, rows) = crossterm::terminal::size().unwrap_or((0, 0));
            self.actor.buffered.push_back(Event::Resize(cols, rows));
        }
    }

    fn flush_timers(
        &mut self,
        now: Instant,
    ) {
        match self.raw_state {
            RawEscapeState::PendingEsc { expires_at } if now >= expires_at => {
                self.raw_state = RawEscapeState::Ground;
                self.actor
                    .buffered
                    .push_back(Event::Key(KeyCode::Esc.into()));
            }
            RawEscapeState::PendingPartialEsc { expires_at }
            | RawEscapeState::PendingSs3 { expires_at }
            | RawEscapeState::PendingNormalMouse { expires_at, .. }
            | RawEscapeState::PendingLinuxFn { expires_at }
                if now >= expires_at =>
            {
                self.raw_state = RawEscapeState::Ground;
            }
            _ => {}
        }
        if let Some(seq_at) = self.seq_deadline
            && now >= seq_at
        {
            self.parser = VTParser::new();
            self.seq_deadline = None;
            if matches!(self.raw_state, RawEscapeState::PendingAltUtf8) {
                self.raw_state = RawEscapeState::Ground;
                self.actor.alt_next = false;
            }
        }
    }

    fn feed_parser_byte(
        &mut self,
        byte: u8,
        now: Instant,
    ) {
        self.parser.parse_byte(byte, &mut self.actor);
        if self.actor.start_paste {
            self.actor.start_paste = false;
            self.raw_state = RawEscapeState::InBracketedPaste(Vec::new());
            self.seq_deadline = None;
            return;
        }
        if self.actor.start_normal_mouse {
            self.actor.start_normal_mouse = false;
            self.raw_state = RawEscapeState::PendingNormalMouse {
                bytes: [0; 3],
                len: 0,
                expires_at: now + ESC_TIMEOUT,
            };
        }
        if self.actor.start_linux_fn {
            self.actor.start_linux_fn = false;
            self.raw_state = RawEscapeState::PendingLinuxFn {
                expires_at: now + ESC_TIMEOUT,
            };
        }
        if self.parser.is_ground() {
            self.seq_deadline = None;
        } else {
            self.seq_deadline = Some(now + PARTIAL_SEQ_TIMEOUT);
        }
    }

    fn feed_byte(
        &mut self,
        byte: u8,
        now: Instant,
    ) {
        if let RawEscapeState::InBracketedPaste(buf) = &mut self.raw_state {
            buf.push(byte);
            if buf.ends_with(b"\x1b[201~") {
                buf.truncate(buf.len() - 6);
                let text = String::from_utf8_lossy(buf).into_owned();
                self.raw_state = RawEscapeState::Ground;
                self.actor.buffered.push_back(Event::Paste(text));
            }
            return;
        }

        match self.raw_state {
            RawEscapeState::PendingNormalMouse {
                mut bytes, mut len, ..
            } => {
                bytes[len] = byte;
                len += 1;
                if len == 3 {
                    self.raw_state = RawEscapeState::Ground;
                    if let Some(ev) = decode_normal_mouse(bytes) {
                        self.actor.buffered.push_back(ev);
                    }
                } else {
                    self.raw_state = RawEscapeState::PendingNormalMouse {
                        bytes,
                        len,
                        expires_at: now + ESC_TIMEOUT,
                    };
                }
                return;
            }
            RawEscapeState::PendingPartialEsc { .. } => {
                self.raw_state = RawEscapeState::Ground;
                if matches!(byte, b'[' | b']' | b'_' | b'P' | b'X' | b'^') {
                    self.feed_parser_byte(0x1b, now);
                    self.feed_parser_byte(byte, now);
                    return;
                }
            }
            RawEscapeState::PendingEsc { .. } => {
                self.raw_state = RawEscapeState::Ground;
                match byte {
                    b'[' | b']' | b'_' | b'P' | b'X' | b'^' => {
                        self.feed_parser_byte(0x1b, now);
                        self.feed_parser_byte(byte, now);
                    }
                    b'O' => {
                        self.raw_state = RawEscapeState::PendingSs3 {
                            expires_at: now + ESC_TIMEOUT,
                        };
                    }
                    0x1b => {
                        self.actor
                            .buffered
                            .push_back(Event::Key(KeyCode::Esc.into()));
                        self.raw_state = RawEscapeState::PendingEsc {
                            expires_at: now + ESC_TIMEOUT,
                        };
                    }
                    0x7f => {
                        self.actor.buffered.push_back(Event::Key(KeyEvent::new(
                            KeyCode::Backspace,
                            KeyModifiers::ALT,
                        )));
                    }
                    c @ 0x00..=0x1f => {
                        if let Some(mut ev) = decode_c0_key(c) {
                            ev.modifiers |= KeyModifiers::ALT;
                            self.actor.buffered.push_back(Event::Key(ev));
                        }
                    }
                    c @ 0x20..=0x7e => {
                        let mut ev = char_code_to_event(c as char);
                        ev.modifiers |= KeyModifiers::ALT;
                        self.actor.buffered.push_back(Event::Key(ev));
                    }
                    0x80..=0xff => {
                        self.actor.alt_next = true;
                        self.raw_state = RawEscapeState::PendingAltUtf8;
                        self.feed_parser_byte(byte, now);
                        if self.parser.is_ground() {
                            self.raw_state = RawEscapeState::Ground;
                            self.actor.alt_next = false;
                        }
                    }
                }
                return;
            }
            RawEscapeState::PendingSs3 { .. } => {
                self.raw_state = RawEscapeState::Ground;
                if let Some(code) = decode_ss3_key(byte) {
                    self.actor.buffered.push_back(Event::Key(code.into()));
                }
                return;
            }
            RawEscapeState::PendingLinuxFn { .. } => {
                self.raw_state = RawEscapeState::Ground;
                if let val @ b'A'..=b'E' = byte {
                    self.actor
                        .buffered
                        .push_back(Event::Key(KeyCode::F(1 + val - b'A').into()));
                }
                return;
            }
            RawEscapeState::PendingAltUtf8 => {
                self.feed_parser_byte(byte, now);
                if self.parser.is_ground() {
                    self.raw_state = RawEscapeState::Ground;
                    self.actor.alt_next = false;
                }
                return;
            }
            RawEscapeState::Ground | RawEscapeState::InBracketedPaste(_) => {}
        }

        if self.parser.is_ground() {
            if byte == 0x1b {
                self.raw_state = RawEscapeState::PendingEsc {
                    expires_at: now + ESC_TIMEOUT,
                };
                return;
            }
            if byte == 0x7f {
                self.actor
                    .buffered
                    .push_back(Event::Key(KeyCode::Backspace.into()));
                return;
            }
        }
        self.feed_parser_byte(byte, now);
    }

    fn poll_once(
        &self,
        wait: Option<Duration>,
    ) -> io::Result<PollOutcome> {
        let ts = wait.map(|d| Timespec {
            tv_sec: d.as_secs() as _,
            tv_nsec: d.subsec_nanos() as _,
        });
        let tty_fd = self.fd.as_fd();
        loop {
            if let Some(winch) = &self.winch {
                let winch_fd = winch.receiver.as_fd();
                let mut fds = [
                    PollFd::new(&tty_fd, PollFlags::IN),
                    PollFd::new(&winch_fd, PollFlags::IN),
                ];
                match rustix::event::poll(&mut fds, ts.as_ref()) {
                    Ok(0) => return Ok(PollOutcome::Timeout),
                    Ok(_) => {
                        let tty_revents = fds[0].revents();
                        let winch_ready = fds[1].revents().contains(PollFlags::IN);
                        if winch_ready {
                            winch.drain();
                            return Ok(PollOutcome::Resized);
                        }
                        if tty_revents.intersects(PollFlags::ERR | PollFlags::HUP | PollFlags::NVAL)
                            && !tty_revents.contains(PollFlags::IN)
                        {
                            return Ok(PollOutcome::Closed);
                        }
                        if tty_revents.contains(PollFlags::IN) {
                            return Ok(PollOutcome::Readable);
                        }
                    }
                    Err(rustix::io::Errno::INTR) => continue,
                    Err(err) => return Err(io::Error::from_raw_os_error(err.raw_os_error())),
                }
            } else {
                let mut fds = [PollFd::new(&tty_fd, PollFlags::IN)];
                match rustix::event::poll(&mut fds, ts.as_ref()) {
                    Ok(0) => return Ok(PollOutcome::Timeout),
                    Ok(_) => {
                        let revents = fds[0].revents();
                        if revents.intersects(PollFlags::ERR | PollFlags::HUP | PollFlags::NVAL)
                            && !revents.contains(PollFlags::IN)
                        {
                            return Ok(PollOutcome::Closed);
                        }
                        return Ok(PollOutcome::Readable);
                    }
                    Err(rustix::io::Errno::INTR) => continue,
                    Err(err) => return Err(io::Error::from_raw_os_error(err.raw_os_error())),
                }
            }
        }
    }

    fn read_one_byte(&self) -> io::Result<Option<u8>> {
        let fd = self.fd.as_fd();
        let mut byte = [0u8; 1];
        loop {
            match rustix::io::read(fd, &mut byte) {
                Ok(0) => return Ok(None),
                Ok(_) => return Ok(Some(byte[0])),
                Err(rustix::io::Errno::INTR) => continue,
                Err(rustix::io::Errno::AGAIN) => return Ok(None),
                Err(err) => return Err(io::Error::from_raw_os_error(err.raw_os_error())),
            }
        }
    }

    pub(super) fn poll_event(
        &mut self,
        timeout: Duration,
    ) -> io::Result<RawPoll> {
        let end = Instant::now() + timeout;
        let mut drained = 0usize;
        loop {
            let now = Instant::now();
            self.flush_timers(now);
            self.check_winch_nonblocking();
            if let Some(theme) = self.actor.theme_update.take() {
                return Ok(RawPoll::Theme {
                    theme,
                    handoff: self.can_handoff(),
                });
            }
            if !self.actor.buffered.is_empty() {
                return Ok(RawPoll::Ready);
            }
            if self.can_handoff() {
                return Ok(RawPoll::Handoff(end.saturating_duration_since(now)));
            }
            let remaining = end.saturating_duration_since(now);
            let wait = match self.next_timer() {
                Some(timer) => remaining.min(timer.saturating_duration_since(now)),
                None => remaining,
            };
            match self.poll_once(Some(wait))? {
                PollOutcome::Resized => {
                    let (cols, rows) = crossterm::terminal::size().unwrap_or((0, 0));
                    self.actor.buffered.push_back(Event::Resize(cols, rows));
                    return Ok(RawPoll::Ready);
                }
                PollOutcome::Readable => {
                    let Some(byte) = self.read_one_byte()? else {
                        return Ok(RawPoll::Handoff(
                            end.saturating_duration_since(Instant::now()),
                        ));
                    };
                    self.feed_byte(byte, Instant::now());
                    drained += 1;
                    if drained >= MAX_DRAIN_BYTES {
                        if let Some(theme) = self.actor.theme_update.take() {
                            return Ok(RawPoll::Theme {
                                theme,
                                handoff: self.can_handoff(),
                            });
                        }
                        return Ok(if self.actor.buffered.is_empty() {
                            RawPoll::Timeout
                        } else {
                            RawPoll::Ready
                        });
                    }
                }
                PollOutcome::Closed => {
                    return Ok(RawPoll::Handoff(
                        end.saturating_duration_since(Instant::now()),
                    ));
                }
                PollOutcome::Timeout => {
                    let after = Instant::now();
                    self.flush_timers(after);
                    self.check_winch_nonblocking();
                    if let Some(theme) = self.actor.theme_update.take() {
                        return Ok(RawPoll::Theme {
                            theme,
                            handoff: self.can_handoff(),
                        });
                    }
                    if !self.actor.buffered.is_empty() {
                        return Ok(RawPoll::Ready);
                    }
                    if self.can_handoff() {
                        return Ok(RawPoll::Handoff(end.saturating_duration_since(after)));
                    }
                    if after >= end {
                        return Ok(RawPoll::Timeout);
                    }
                }
            }
        }
    }

    pub(super) fn read_event(&mut self) -> io::Result<RawRead> {
        loop {
            let now = Instant::now();
            self.flush_timers(now);
            self.check_winch_nonblocking();
            if let Some(theme) = self.actor.theme_update.take() {
                return Ok(RawRead::Theme {
                    theme,
                    handoff: self.can_handoff(),
                });
            }
            if let Some(ev) = self.actor.buffered.pop_front() {
                return Ok(RawRead::Event(ev));
            }
            if self.can_handoff() {
                return Ok(RawRead::Handoff);
            }
            let wait = self.next_timer().map(|t| t.saturating_duration_since(now));
            match self.poll_once(wait)? {
                PollOutcome::Resized => {
                    let (cols, rows) = crossterm::terminal::size().unwrap_or((0, 0));
                    return Ok(RawRead::Event(Event::Resize(cols, rows)));
                }
                PollOutcome::Readable => {
                    let Some(byte) = self.read_one_byte()? else {
                        return Ok(RawRead::Handoff);
                    };
                    self.feed_byte(byte, Instant::now());
                }
                PollOutcome::Closed => return Ok(RawRead::Handoff),
                PollOutcome::Timeout => {}
            }
        }
    }
}

enum PollOutcome {
    Readable,
    Resized,
    Timeout,
    Closed,
}

impl VTActor for RawInputActor {
    fn print(
        &mut self,
        ch: char,
    ) {
        let mut ev = char_code_to_event(ch);
        if std::mem::take(&mut self.alt_next) {
            ev.modifiers |= KeyModifiers::ALT;
        }
        self.buffered.push_back(Event::Key(ev));
    }

    fn execute_c0_or_c1(
        &mut self,
        control: u8,
    ) {
        if let Some(mut ev) = decode_c0_key(control) {
            if std::mem::take(&mut self.alt_next) {
                ev.modifiers |= KeyModifiers::ALT;
            }
            self.buffered.push_back(Event::Key(ev));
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
        _intermediates: &[u8],
        _ignored_excess_intermediates: bool,
        _byte: u8,
    ) {
    }

    fn osc_dispatch(
        &mut self,
        params: &[&[u8]],
    ) {
        if let [b"11", color, ..] = params {
            self.pending.osc11 = false;
            if let Some((r, g, b)) = parse_osc_rgb(color) {
                let theme = theme_from_rgb(r, g, b);
                self.osc11_theme = Some(theme);
                // Keep DSR color scheme precedence over OSC 11.
                if self.dsr_theme.is_none() {
                    self.theme_update = Some(theme);
                }
            }
        }
    }

    fn apc_dispatch(
        &mut self,
        data: Vec<u8>,
    ) {
        if kitty_graphics_probe_reply(&data).is_some() {
            self.pending.apc = false;
        }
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
        if let Some(CsiParam::P(prefix)) = params.first() {
            match *prefix {
                b'?' => {
                    if byte == b'n'
                        && let [
                            CsiParam::P(b'?'),
                            CsiParam::Integer(997),
                            CsiParam::P(b';'),
                            CsiParam::Integer(mode),
                        ] = params
                    {
                        self.pending.dsr = false;
                        let theme = match *mode {
                            1 => Some(TerminalTheme::Dark),
                            2 => Some(TerminalTheme::Light),
                            _ => None,
                        };
                        if let Some(theme) = theme {
                            self.dsr_theme = Some(theme);
                            self.theme_update = Some(theme);
                        }
                    }
                    return;
                }
                b'<' => {
                    if let Some(ev) = decode_sgr_mouse(&params[1..], byte) {
                        self.buffered.push_back(ev);
                    }
                    return;
                }
                b'>' | b'=' => return,
                _ => {}
            }
        }

        if byte == b'~' && matches!(params, [CsiParam::Integer(200)]) {
            self.start_paste = true;
            return;
        }

        if byte == b'R'
            && self.pending.cpr
            && matches!(
                params,
                [
                    CsiParam::Integer(_),
                    CsiParam::P(b';'),
                    CsiParam::Integer(_),
                ]
            )
        {
            self.pending.cpr = false;
            return;
        }

        if params.is_empty() {
            match byte {
                b'I' => {
                    self.buffered.push_back(Event::FocusGained);
                    return;
                }
                b'O' => {
                    self.buffered.push_back(Event::FocusLost);
                    return;
                }
                b'M' => {
                    self.start_normal_mouse = true;
                    return;
                }
                b'[' => {
                    self.start_linux_fn = true;
                    return;
                }
                _ => {}
            }
        }

        if let Some(ev) = decode_csi_event(params, byte) {
            self.buffered.push_back(ev);
        }
    }
}

fn char_code_to_event(c: char) -> KeyEvent {
    let modifiers = if c.is_uppercase() {
        KeyModifiers::SHIFT
    } else {
        KeyModifiers::NONE
    };
    KeyEvent::new(KeyCode::Char(c), modifiers)
}

fn decode_c0_key(byte: u8) -> Option<KeyEvent> {
    match byte {
        b'\r' => Some(KeyCode::Enter.into()),
        b'\t' => Some(KeyCode::Tab.into()),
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

fn split_csi_groups(params: &[CsiParam]) -> Vec<Vec<Option<i64>>> {
    if params.is_empty() {
        return Vec::new();
    }
    let mut groups: Vec<Vec<Option<i64>>> = vec![Vec::new()];
    let mut current_sub: Option<i64> = None;
    for param in params {
        match param {
            CsiParam::Integer(v) => current_sub = Some(*v),
            CsiParam::P(b':') => {
                groups.last_mut().expect("group").push(current_sub.take());
            }
            CsiParam::P(b';') => {
                groups.last_mut().expect("group").push(current_sub.take());
                groups.push(Vec::new());
            }
            CsiParam::P(_) => {}
        }
    }
    groups.last_mut().expect("group").push(current_sub);
    groups
}

fn parse_modifiers(mask: u8) -> KeyModifiers {
    let bits = mask.saturating_sub(1);
    let mut modifiers = KeyModifiers::empty();
    if bits & 1 != 0 {
        modifiers |= KeyModifiers::SHIFT;
    }
    if bits & 2 != 0 {
        modifiers |= KeyModifiers::ALT;
    }
    if bits & 4 != 0 {
        modifiers |= KeyModifiers::CONTROL;
    }
    if bits & 8 != 0 {
        modifiers |= KeyModifiers::SUPER;
    }
    if bits & 16 != 0 {
        modifiers |= KeyModifiers::HYPER;
    }
    if bits & 32 != 0 {
        modifiers |= KeyModifiers::META;
    }
    modifiers
}

fn parse_modifiers_to_state(mask: u8) -> KeyEventState {
    let bits = mask.saturating_sub(1);
    let mut state = KeyEventState::empty();
    if bits & 64 != 0 {
        state |= KeyEventState::CAPS_LOCK;
    }
    if bits & 128 != 0 {
        state |= KeyEventState::NUM_LOCK;
    }
    state
}

fn parse_key_event_kind(kind: u8) -> KeyEventKind {
    match kind {
        2 => KeyEventKind::Repeat,
        3 => KeyEventKind::Release,
        _ => KeyEventKind::Press,
    }
}

fn modifier_and_kind_from_group(
    group: &[Option<i64>]
) -> Option<(KeyModifiers, KeyEventKind, KeyEventState)> {
    let mask = u8::try_from(group.first().copied().flatten()?).ok()?;
    let kind = group
        .get(1)
        .copied()
        .flatten()
        .and_then(|v| u8::try_from(v).ok())
        .unwrap_or(1);
    Some((
        parse_modifiers(mask),
        parse_key_event_kind(kind),
        parse_modifiers_to_state(mask),
    ))
}

fn decode_csi_event(
    params: &[CsiParam],
    byte: u8,
) -> Option<Event> {
    let groups = split_csi_groups(params);
    match byte {
        b'M' => decode_rxvt_mouse(&groups),
        b'u' => decode_csi_u(&groups),
        b'~' => decode_csi_tilde(&groups),
        b'Z' if groups.is_empty() => Some(Event::Key(KeyEvent::new_with_kind(
            KeyCode::BackTab,
            KeyModifiers::SHIFT,
            KeyEventKind::Press,
        ))),
        b'A' | b'B' | b'C' | b'D' | b'H' | b'F' | b'P' | b'Q' | b'R' | b'S' => {
            decode_csi_cursor_or_fn(&groups, byte)
        }
        _ => None,
    }
}

fn decode_csi_cursor_or_fn(
    groups: &[Vec<Option<i64>>],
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
            // Bare `CSI row;col R` with row != 1 is a cursor position report;
            // only treat `CSI 1;mod R` (with mod >= 2) as F3.
            let first = groups.first().and_then(|g| g.first().copied().flatten());
            let second = groups.get(1).and_then(|g| g.first().copied().flatten());
            if first != Some(1) || second.is_none_or(|m| m < 2) {
                return None;
            }
            KeyCode::F(3)
        }
        b'S' => KeyCode::F(4),
        _ => return None,
    };
    let (modifiers, kind, state) = groups
        .get(1)
        .or_else(|| groups.first())
        .and_then(|g| modifier_and_kind_from_group(g))
        .unwrap_or((KeyModifiers::NONE, KeyEventKind::Press, KeyEventState::NONE));
    Some(Event::Key(KeyEvent::new_with_kind_and_state(
        code, modifiers, kind, state,
    )))
}

fn decode_csi_tilde(groups: &[Vec<Option<i64>>]) -> Option<Event> {
    let first = u8::try_from(groups.first()?.first().copied().flatten()?).ok()?;
    let code = match first {
        1 | 7 => KeyCode::Home,
        2 => KeyCode::Insert,
        3 => KeyCode::Delete,
        4 | 8 => KeyCode::End,
        5 => KeyCode::PageUp,
        6 => KeyCode::PageDown,
        v @ 11..=15 => KeyCode::F(v - 10),
        v @ 17..=21 => KeyCode::F(v - 11),
        v @ 23..=26 => KeyCode::F(v - 12),
        v @ 28..=29 => KeyCode::F(v - 15),
        v @ 31..=34 => KeyCode::F(v - 17),
        _ => return None,
    };
    let (modifiers, kind, state) = groups
        .get(1)
        .and_then(|g| modifier_and_kind_from_group(g))
        .unwrap_or((KeyModifiers::NONE, KeyEventKind::Press, KeyEventState::NONE));
    Some(Event::Key(KeyEvent::new_with_kind_and_state(
        code, modifiers, kind, state,
    )))
}

fn translate_functional_key_code(codepoint: u32) -> Option<(KeyCode, KeyEventState)> {
    let keypad = match codepoint {
        57399 => Some(KeyCode::Char('0')),
        57400 => Some(KeyCode::Char('1')),
        57401 => Some(KeyCode::Char('2')),
        57402 => Some(KeyCode::Char('3')),
        57403 => Some(KeyCode::Char('4')),
        57404 => Some(KeyCode::Char('5')),
        57405 => Some(KeyCode::Char('6')),
        57406 => Some(KeyCode::Char('7')),
        57407 => Some(KeyCode::Char('8')),
        57408 => Some(KeyCode::Char('9')),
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
        57427 => Some(KeyCode::KeypadBegin),
        _ => None,
    };
    if let Some(code) = keypad {
        return Some((code, KeyEventState::KEYPAD));
    }
    let other = match codepoint {
        57358 => Some(KeyCode::CapsLock),
        57359 => Some(KeyCode::ScrollLock),
        57360 => Some(KeyCode::NumLock),
        57361 => Some(KeyCode::PrintScreen),
        57362 => Some(KeyCode::Pause),
        57363 => Some(KeyCode::Menu),
        57376..=57398 => Some(KeyCode::F((codepoint - 57376 + 13) as u8)),
        57428 => Some(KeyCode::Media(MediaKeyCode::Play)),
        57429 => Some(KeyCode::Media(MediaKeyCode::Pause)),
        57430 => Some(KeyCode::Media(MediaKeyCode::PlayPause)),
        57431 => Some(KeyCode::Media(MediaKeyCode::Reverse)),
        57432 => Some(KeyCode::Media(MediaKeyCode::Stop)),
        57433 => Some(KeyCode::Media(MediaKeyCode::FastForward)),
        57434 => Some(KeyCode::Media(MediaKeyCode::Rewind)),
        57435 => Some(KeyCode::Media(MediaKeyCode::TrackNext)),
        57436 => Some(KeyCode::Media(MediaKeyCode::TrackPrevious)),
        57437 => Some(KeyCode::Media(MediaKeyCode::Record)),
        57438 => Some(KeyCode::Media(MediaKeyCode::LowerVolume)),
        57439 => Some(KeyCode::Media(MediaKeyCode::RaiseVolume)),
        57440 => Some(KeyCode::Media(MediaKeyCode::MuteVolume)),
        57441 => Some(KeyCode::Modifier(ModifierKeyCode::LeftShift)),
        57442 => Some(KeyCode::Modifier(ModifierKeyCode::LeftControl)),
        57443 => Some(KeyCode::Modifier(ModifierKeyCode::LeftAlt)),
        57444 => Some(KeyCode::Modifier(ModifierKeyCode::LeftSuper)),
        57445 => Some(KeyCode::Modifier(ModifierKeyCode::LeftHyper)),
        57446 => Some(KeyCode::Modifier(ModifierKeyCode::LeftMeta)),
        57447 => Some(KeyCode::Modifier(ModifierKeyCode::RightShift)),
        57448 => Some(KeyCode::Modifier(ModifierKeyCode::RightControl)),
        57449 => Some(KeyCode::Modifier(ModifierKeyCode::RightAlt)),
        57450 => Some(KeyCode::Modifier(ModifierKeyCode::RightSuper)),
        57451 => Some(KeyCode::Modifier(ModifierKeyCode::RightHyper)),
        57452 => Some(KeyCode::Modifier(ModifierKeyCode::RightMeta)),
        57453 => Some(KeyCode::Modifier(ModifierKeyCode::IsoLevel3Shift)),
        57454 => Some(KeyCode::Modifier(ModifierKeyCode::IsoLevel5Shift)),
        _ => None,
    };
    other.map(|code| (code, KeyEventState::empty()))
}

fn decode_csi_u(groups: &[Vec<Option<i64>>]) -> Option<Event> {
    let first_group = groups.first()?;
    let codepoint = u32::try_from(first_group.first().copied().flatten()?).ok()?;
    let (mut modifiers, kind, state_from_modifiers) = groups
        .get(1)
        .and_then(|g| modifier_and_kind_from_group(g))
        .unwrap_or((KeyModifiers::NONE, KeyEventKind::Press, KeyEventState::NONE));

    let (mut keycode, state_from_keycode) =
        if let Some((code, state)) = translate_functional_key_code(codepoint) {
            (code, state)
        } else {
            let ch = char::from_u32(codepoint)?;
            let code = match ch {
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
                _ => KeyCode::Char(ch),
            };
            (code, KeyEventState::empty())
        };

    if let KeyCode::Modifier(modifier_key) = keycode {
        match modifier_key {
            ModifierKeyCode::LeftAlt | ModifierKeyCode::RightAlt => {
                modifiers.insert(KeyModifiers::ALT);
            }
            ModifierKeyCode::LeftControl | ModifierKeyCode::RightControl => {
                modifiers.insert(KeyModifiers::CONTROL);
            }
            ModifierKeyCode::LeftShift | ModifierKeyCode::RightShift => {
                modifiers.insert(KeyModifiers::SHIFT);
            }
            ModifierKeyCode::LeftSuper | ModifierKeyCode::RightSuper => {
                modifiers.insert(KeyModifiers::SUPER);
            }
            ModifierKeyCode::LeftHyper | ModifierKeyCode::RightHyper => {
                modifiers.insert(KeyModifiers::HYPER);
            }
            ModifierKeyCode::LeftMeta | ModifierKeyCode::RightMeta => {
                modifiers.insert(KeyModifiers::META);
            }
            _ => {}
        }
    }

    if modifiers.contains(KeyModifiers::SHIFT)
        && let Some(shifted) = first_group
            .get(1)
            .copied()
            .flatten()
            .and_then(|cp| u32::try_from(cp).ok())
            .and_then(char::from_u32)
    {
        keycode = KeyCode::Char(shifted);
        modifiers.remove(KeyModifiers::SHIFT);
    }

    Some(Event::Key(KeyEvent::new_with_kind_and_state(
        keycode,
        modifiers,
        kind,
        state_from_keycode | state_from_modifiers,
    )))
}

fn parse_mouse_cb(cb: u8) -> Option<(MouseEventKind, KeyModifiers)> {
    let button = (cb & 0b0000_0011) | ((cb & 0b1100_0000) >> 4);
    let dragging = cb & 0b0010_0000 != 0;
    let kind = match (button, dragging) {
        (0, false) => MouseEventKind::Down(MouseButton::Left),
        (1, false) => MouseEventKind::Down(MouseButton::Middle),
        (2, false) => MouseEventKind::Down(MouseButton::Right),
        (0, true) => MouseEventKind::Drag(MouseButton::Left),
        (1, true) => MouseEventKind::Drag(MouseButton::Middle),
        (2, true) => MouseEventKind::Drag(MouseButton::Right),
        (3, false) => MouseEventKind::Up(MouseButton::Left),
        (3..=5, true) => MouseEventKind::Moved,
        (4, false) => MouseEventKind::ScrollUp,
        (5, false) => MouseEventKind::ScrollDown,
        (6, false) => MouseEventKind::ScrollLeft,
        (7, false) => MouseEventKind::ScrollRight,
        _ => return None,
    };
    let mut modifiers = KeyModifiers::empty();
    if cb & 0b0000_0100 != 0 {
        modifiers |= KeyModifiers::SHIFT;
    }
    if cb & 0b0000_1000 != 0 {
        modifiers |= KeyModifiers::ALT;
    }
    if cb & 0b0001_0000 != 0 {
        modifiers |= KeyModifiers::CONTROL;
    }
    Some((kind, modifiers))
}

fn decode_sgr_mouse(
    params: &[CsiParam],
    byte: u8,
) -> Option<Event> {
    if !matches!(byte, b'M' | b'm') {
        return None;
    }
    let groups = split_csi_groups(params);
    let cb = u8::try_from(groups.first()?.first().copied().flatten()?).ok()?;
    let cx = u16::try_from(groups.get(1)?.first().copied().flatten()?)
        .ok()?
        .checked_sub(1)?;
    let cy = u16::try_from(groups.get(2)?.first().copied().flatten()?)
        .ok()?
        .checked_sub(1)?;
    let (mut kind, modifiers) = parse_mouse_cb(cb)?;
    if byte == b'm'
        && let MouseEventKind::Down(button) = kind
    {
        kind = MouseEventKind::Up(button);
    }
    Some(Event::Mouse(MouseEvent {
        kind,
        column: cx,
        row: cy,
        modifiers,
    }))
}

fn decode_rxvt_mouse(groups: &[Vec<Option<i64>>]) -> Option<Event> {
    let cb = u8::try_from(groups.first()?.first().copied().flatten()?)
        .ok()?
        .checked_sub(32)?;
    let cx = u16::try_from(groups.get(1)?.first().copied().flatten()?)
        .ok()?
        .checked_sub(1)?;
    let cy = u16::try_from(groups.get(2)?.first().copied().flatten()?)
        .ok()?
        .checked_sub(1)?;
    let (kind, modifiers) = parse_mouse_cb(cb)?;
    Some(Event::Mouse(MouseEvent {
        kind,
        column: cx,
        row: cy,
        modifiers,
    }))
}

fn decode_normal_mouse(bytes: [u8; 3]) -> Option<Event> {
    let cb = bytes[0].checked_sub(32)?;
    let cx = u16::from(bytes[1].checked_sub(32)?).checked_sub(1)?;
    let cy = u16::from(bytes[2].checked_sub(32)?).checked_sub(1)?;
    let (kind, modifiers) = parse_mouse_cb(cb)?;
    Some(Event::Mouse(MouseEvent {
        kind,
        column: cx,
        row: cy,
        modifiers,
    }))
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;
    use std::time::Duration;
    use std::time::Instant;

    use crossterm::event::Event;
    use crossterm::event::KeyCode;
    use crossterm::event::KeyEvent;
    use crossterm::event::KeyModifiers;
    use vtparse::VTParser;

    use super::PendingProbes;
    use super::RawInputFd;
    use super::RawLateProbeReader;
    use super::RawPoll;
    use super::RawRead;
    use super::WinchWatcher;

    #[test]
    fn raw_reader_preserves_paste_modifiers_outstanding_probes_and_winch_resize() {
        let (r_sock, _w_sock) = UnixStream::pair().unwrap();
        let (winch_r, mut winch_w) = UnixStream::pair().unwrap();
        let mut reader = RawLateProbeReader::with_winch(
            RawInputFd::Owned(OwnedFd::from(r_sock)),
            Some(WinchWatcher::from_receiver(winch_r)),
            VTParser::new(),
            false,
            PendingProbes {
                apc: false,
                osc11: true,
                dsr: true,
                cpr: false,
            },
            None,
            None,
        );
        let start = Instant::now();
        // Start a bracketed paste with literal ANSI escapes.
        for &b in b"\x1b[200~\x1b[31mred" {
            reader.feed_byte(b, start);
        }
        assert!(
            !reader.can_handoff(),
            "must not hand off while a bracketed paste is open"
        );
        assert_eq!(
            reader.next_timer(),
            None,
            "idle or open paste must not schedule a zero-timeout timer"
        );

        // Finish the paste and verify literal ANSI bytes were preserved intact.
        for &b in b"\x1b[0m\x1b[201~" {
            reader.feed_byte(b, start);
        }
        assert_eq!(
            reader.actor.buffered.pop_front(),
            Some(Event::Paste("\x1b[31mred\x1b[0m".into()))
        );
        // Outstanding probes stay filtered rather than timing out into
        // Crossterm, and SIGWINCH wakes both poll_event and read_event with
        // Event::Resize.
        assert!(
            !reader.can_handoff(),
            "outstanding theme probes must keep raw filtering active"
        );
        winch_w.write_all(&[1]).unwrap();
        assert!(matches!(
            reader.poll_event(Duration::from_millis(50)).unwrap(),
            RawPoll::Ready
        ));
        assert!(matches!(
            reader.read_event().unwrap(),
            RawRead::Event(Event::Resize(..))
        ));

        // Verify single-parameter modified cursor keys preserve modifiers and
        // single-parameter tilde keys stay unmodified.
        let (r2, _w2) = UnixStream::pair().unwrap();
        let mut reader2 = RawLateProbeReader::with_winch(
            RawInputFd::Owned(OwnedFd::from(r2)),
            None,
            VTParser::new(),
            false,
            PendingProbes {
                apc: false,
                osc11: true,
                dsr: false,
                cpr: false,
            },
            None,
            None,
        );
        for (wire, expected) in [
            (
                &b"\x1b[5D"[..],
                KeyEvent::new(KeyCode::Left, KeyModifiers::CONTROL),
            ),
            (
                &b"\x1b[2D"[..],
                KeyEvent::new(KeyCode::Left, KeyModifiers::SHIFT),
            ),
            (
                &b"\x1b[3C"[..],
                KeyEvent::new(KeyCode::Right, KeyModifiers::ALT),
            ),
            (
                &b"\x1b[1A"[..],
                KeyEvent::new(KeyCode::Up, KeyModifiers::NONE),
            ),
            (
                &b"\x1b[3~"[..],
                KeyEvent::new(KeyCode::Delete, KeyModifiers::NONE),
            ),
            (
                &b"\x1b[5~"[..],
                KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE),
            ),
            (
                &b"\x1b[6~"[..],
                KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE),
            ),
            (
                &b"\x1b[3;2~"[..],
                KeyEvent::new(KeyCode::Delete, KeyModifiers::SHIFT),
            ),
            (
                &b"\x1b[3;5~"[..],
                KeyEvent::new(KeyCode::Delete, KeyModifiers::CONTROL),
            ),
            (
                &b"\x1b[127;5u"[..],
                KeyEvent::new(KeyCode::Backspace, KeyModifiers::CONTROL),
            ),
            (
                &b"\x1b[5;5~"[..],
                KeyEvent::new(KeyCode::PageUp, KeyModifiers::CONTROL),
            ),
            (
                &b"\x1b[[A"[..],
                KeyEvent::new(KeyCode::F(1), KeyModifiers::NONE),
            ),
            (
                &b"\x1b[[C"[..],
                KeyEvent::new(KeyCode::F(3), KeyModifiers::NONE),
            ),
            (
                &b"\x1b[[E"[..],
                KeyEvent::new(KeyCode::F(5), KeyModifiers::NONE),
            ),
        ] {
            for &b in wire {
                reader2.feed_byte(b, start);
            }
            assert_eq!(
                reader2.actor.buffered.pop_front(),
                Some(Event::Key(expected))
            );
        }
    }
}
