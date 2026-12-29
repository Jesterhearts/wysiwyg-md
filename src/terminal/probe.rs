use std::env;
#[cfg(all(unix, not(target_os = "macos")))]
use std::fs;
use std::io;
#[cfg(unix)]
use std::io::IsTerminal;
use std::io::Write;
use std::time::Duration;
#[cfg(unix)]
use std::time::Instant;

use crossterm::event::Event;

use super::TerminalCapabilities;
use super::TerminalTheme;
#[cfg(unix)]
use super::raw_input::PendingProbes;
#[cfg(unix)]
use super::raw_input::RawInputFd;
#[cfg(unix)]
use super::raw_input::RawLateProbeReader;
#[cfg(unix)]
use super::raw_input::RawPoll;
#[cfg(unix)]
use super::raw_input::RawRead;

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
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ProbeMode {
    /// Expects CPR #1 for `w=2` (explicit width) and CPR #2 for `s=2` (sizing).
    FullCapabilities,
    /// Expects a single trailing sentinel CPR after theme queries.
    ThemeOnly,
}

#[cfg(any(unix, test))]
pub(crate) struct CapabilityProbeActor {
    mode: ProbeMode,
    pub(crate) sizing: bool,
    pub(crate) explicit_width: bool,
    pub(crate) graphics: bool,
    pub(crate) dsr_theme: Option<TerminalTheme>,
    pub(crate) osc11_theme: Option<TerminalTheme>,
    pub(crate) cprs_seen: u8,
    pub(crate) saw_probe_reply: bool,
    pub(crate) saw_dsr_theme: bool,
    pub(crate) saw_osc11_theme: bool,
}

#[cfg(any(unix, test))]
impl CapabilityProbeActor {
    pub(crate) fn new(mode: ProbeMode) -> Self {
        Self {
            mode,
            sizing: false,
            explicit_width: false,
            graphics: false,
            dsr_theme: None,
            osc11_theme: None,
            cprs_seen: 0,
            saw_probe_reply: false,
            saw_dsr_theme: false,
            saw_osc11_theme: false,
        }
    }

    pub(crate) fn expected_cprs(&self) -> u8 {
        match self.mode {
            ProbeMode::FullCapabilities => 2,
            ProbeMode::ThemeOnly => 1,
        }
    }

    pub(crate) fn cprs_complete(&self) -> bool {
        self.cprs_seen >= self.expected_cprs()
    }
}

pub(crate) fn parse_osc_rgb(spec: &[u8]) -> Option<(f32, f32, f32)> {
    let text = std::str::from_utf8(spec).ok()?.trim();
    if let Some(rest) = text
        .strip_prefix("rgb:")
        .or_else(|| text.strip_prefix("RGB:"))
    {
        let mut parts = rest.split('/');
        let r = parse_scaled_hex(parts.next()?)?;
        let g = parse_scaled_hex(parts.next()?)?;
        let b = parse_scaled_hex(parts.next()?)?;
        if parts.next().is_some() {
            return None;
        }
        return Some((r, g, b));
    }
    if let Some(rest) = text
        .strip_prefix("rgba:")
        .or_else(|| text.strip_prefix("RGBA:"))
    {
        let mut parts = rest.split('/');
        let r = parse_scaled_hex(parts.next()?)?;
        let g = parse_scaled_hex(parts.next()?)?;
        let b = parse_scaled_hex(parts.next()?)?;
        let _a = parse_scaled_hex(parts.next()?)?;
        if parts.next().is_some() {
            return None;
        }
        return Some((r, g, b));
    }
    if let Some(hex) = text.strip_prefix('#') {
        if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let step = match hex.len() {
            3 => 1,
            6 => 2,
            9 => 3,
            12 => 4,
            _ => return None,
        };
        let r = parse_scaled_hex(&hex[0..step])?;
        let g = parse_scaled_hex(&hex[step..2 * step])?;
        let b = parse_scaled_hex(&hex[2 * step..3 * step])?;
        return Some((r, g, b));
    }
    None
}

fn parse_scaled_hex(component: &str) -> Option<f32> {
    let len = component.len();
    if !(1..=4).contains(&len) || !component.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let value = u32::from_str_radix(component, 16).ok()?;
    let max = (1u32 << (len * 4)) - 1;
    Some(value as f32 / max as f32)
}

pub(crate) fn theme_from_rgb(
    r: f32,
    g: f32,
    b: f32,
) -> TerminalTheme {
    let luma = 0.2126 * r + 0.7152 * g + 0.0722 * b;
    if luma >= 0.5 {
        TerminalTheme::Light
    } else {
        TerminalTheme::Dark
    }
}

pub(crate) fn theme_from_colorfgbg(value: Option<&str>) -> Option<TerminalTheme> {
    let bg = value?.rsplit(';').next()?.trim().parse::<u8>().ok()?;
    match bg {
        0..=6 | 8 => Some(TerminalTheme::Dark),
        7 | 9..=15 => Some(TerminalTheme::Light),
        _ => None,
    }
}

pub(crate) fn resolve_theme(
    dsr_theme: Option<TerminalTheme>,
    osc11_theme: Option<TerminalTheme>,
    colorfgbg: Option<&str>,
) -> TerminalTheme {
    dsr_theme
        .or(osc11_theme)
        .or_else(|| theme_from_colorfgbg(colorfgbg))
        .unwrap_or(TerminalTheme::Dark)
}

fn fallback_theme() -> TerminalTheme {
    let colorfgbg = env::var("COLORFGBG").ok();
    resolve_theme(None, None, colorfgbg.as_deref())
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
        params: &[&[u8]],
    ) {
        if let [b"11", color, ..] = params {
            self.saw_osc11_theme = true;
            if let Some((r, g, b)) = parse_osc_rgb(color) {
                self.osc11_theme = Some(theme_from_rgb(r, g, b));
            }
        }
    }

    fn csi_dispatch(
        &mut self,
        params: &[vtparse::CsiParam],
        parameters_truncated: bool,
        byte: u8,
    ) {
        if parameters_truncated {
            return;
        }
        if byte == b'R'
            && let [
                vtparse::CsiParam::Integer(row),
                vtparse::CsiParam::P(b';'),
                vtparse::CsiParam::Integer(col),
            ] = params
        {
            let widened = *row == 1 && *col == 3;
            if self.mode == ProbeMode::FullCapabilities {
                match self.cprs_seen {
                    0 => self.explicit_width = widened,
                    1 => self.sizing = widened,
                    _ => {}
                }
            }
            self.cprs_seen = self.cprs_seen.saturating_add(1);
            return;
        }
        // DEC private DSR color scheme report: CSI ? 997 ; 1 n (dark) or
        // CSI ? 997 ; 2 n (light).
        if byte == b'n'
            && let [
                vtparse::CsiParam::P(b'?'),
                vtparse::CsiParam::Integer(997),
                vtparse::CsiParam::P(b';'),
                vtparse::CsiParam::Integer(mode),
            ] = params
        {
            self.saw_dsr_theme = true;
            match *mode {
                1 => self.dsr_theme = Some(TerminalTheme::Dark),
                2 => self.dsr_theme = Some(TerminalTheme::Light),
                _ => {}
            }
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

/// Active when the startup graphics or theme probes have not yet received
/// replies or when `vtparse` timed out mid-sequence. On Unix it reads directly
/// from the TTY fd through `vtparse` before Crossterm initializes its input
/// reader so late `CSI ? 997`, `OSC 11`, and Kitty `APC` replies never stall
/// Crossterm's CSI parser or leak into the document.
pub struct LateProbeFilter {
    #[cfg(unix)]
    raw: Option<RawLateProbeReader>,
    pending_theme: Option<TerminalTheme>,
}

impl LateProbeFilter {
    #[cfg(unix)]
    fn from_raw(reader: RawLateProbeReader) -> Self {
        Self {
            raw: Some(reader),
            pending_theme: None,
        }
    }

    fn ignored_event() -> Event {
        Event::Key(crossterm::event::KeyEvent::new_with_kind(
            crossterm::event::KeyCode::Null,
            crossterm::event::KeyModifiers::NONE,
            crossterm::event::KeyEventKind::Release,
        ))
    }

    pub fn take_theme_update(&mut self) -> Option<TerminalTheme> {
        self.pending_theme.take()
    }

    #[cfg(all(unix, test))]
    fn is_active(&self) -> bool {
        self.raw.is_some()
    }

    #[cfg(all(unix, test))]
    fn pending(&self) -> Option<PendingProbes> {
        self.raw.as_ref().map(RawLateProbeReader::pending)
    }

    pub fn poll<P>(
        &mut self,
        timeout: Duration,
        mut raw_poll: P,
    ) -> io::Result<bool>
    where
        P: FnMut(Duration) -> io::Result<bool>,
    {
        if self.pending_theme.is_some() {
            return Ok(true);
        }
        #[cfg(unix)]
        if let Some(reader) = self.raw.as_mut() {
            return match reader.poll_event(timeout)? {
                RawPoll::Ready => Ok(true),
                RawPoll::Theme { theme, handoff } => {
                    self.pending_theme = Some(theme);
                    if handoff {
                        self.raw = None;
                    }
                    Ok(true)
                }
                RawPoll::Timeout => Ok(false),
                RawPoll::Handoff(remaining) => {
                    self.raw = None;
                    raw_poll(remaining)
                }
            };
        }
        raw_poll(timeout)
    }

    pub fn read<R>(
        &mut self,
        mut raw_read: R,
    ) -> io::Result<Event>
    where
        R: FnMut() -> io::Result<Event>,
    {
        if self.pending_theme.is_some() {
            return Ok(Self::ignored_event());
        }
        #[cfg(unix)]
        if let Some(reader) = self.raw.as_mut() {
            match reader.read_event()? {
                RawRead::Event(ev) => return Ok(ev),
                RawRead::Theme { theme, handoff } => {
                    self.pending_theme = Some(theme);
                    if handoff {
                        self.raw = None;
                    }
                    return Ok(Self::ignored_event());
                }
                RawRead::Handoff => {
                    self.raw = None;
                }
            }
        }
        raw_read()
    }
}

#[cfg(unix)]
fn run_unix_probe_on_fd(
    fd: RawInputFd,
    out: &mut impl Write,
    probe: &[u8],
    mode: ProbeMode,
    probe_timeout: Duration,
) -> Option<(CapabilityProbeActor, Option<LateProbeFilter>)> {
    use rustix::event::PollFd;
    use rustix::event::PollFlags;
    use rustix::event::Timespec;

    if out.write_all(probe).is_err() || out.flush().is_err() {
        return None;
    }

    // Match `crossterm::cursor::position()`'s 2-second timeout so slow SSH
    // links finish probing cleanly; local terminals exit as soon as all CPRs
    // arrive (typically ~1 ms). If a sequence is mid-flight at the deadline,
    // allow a short bounded grace period so `vtparse` finishes consuming it.
    let deadline = Instant::now() + probe_timeout;
    let mut seq_deadline: Option<Instant> = None;
    let mut parser = vtparse::VTParser::new();
    let mut actor = CapabilityProbeActor::new(mode);
    let mut byte = [0u8; 1];
    let mut total_bytes = 0usize;
    let mut partial_seq = Vec::new();
    const MAX_PROBE_BYTES: usize = 8192;

    while !(actor.cprs_complete() && parser.is_ground()) && total_bytes < MAX_PROBE_BYTES {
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
        let raw_fd = fd.as_fd();
        let mut fds = [PollFd::new(&raw_fd, PollFlags::IN)];
        match rustix::event::poll(&mut fds, Some(&ts)) {
            Ok(0) => break,
            Ok(_) => {
                let revents = fds[0].revents();
                if revents.intersects(PollFlags::ERR | PollFlags::HUP | PollFlags::NVAL)
                    && !revents.contains(PollFlags::IN)
                {
                    break;
                }
                match rustix::io::read(raw_fd, &mut byte) {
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

    let pending = PendingProbes {
        apc: mode == ProbeMode::FullCapabilities && !actor.saw_probe_reply,
        osc11: !actor.saw_osc11_theme,
        dsr: !actor.saw_dsr_theme,
        cpr: actor.expected_cprs().saturating_sub(actor.cprs_seen),
    };
    let partial_was_bare_esc = !parser.is_ground() && partial_seq == b"\x1b";
    let late_filter = (pending.any() || !parser.is_ground()).then(|| {
        LateProbeFilter::from_raw(RawLateProbeReader::new(
            fd,
            parser,
            partial_was_bare_esc,
            pending,
            actor.dsr_theme,
            actor.osc11_theme,
        ))
    });
    Some((actor, late_filter))
}

#[cfg(unix)]
fn run_unix_probe(
    probe: &[u8],
    mode: ProbeMode,
) -> Option<(CapabilityProbeActor, Option<LateProbeFilter>)> {
    let stdin = io::stdin();
    let fd = if stdin.is_terminal() {
        RawInputFd::Stdin(stdin)
    } else {
        // On macOS, `poll()` does not support `/dev/tty`.
        #[cfg(target_os = "macos")]
        {
            return None;
        }
        #[cfg(not(target_os = "macos"))]
        {
            RawInputFd::File(fs::File::open("/dev/tty").ok()?)
        }
    };
    run_unix_probe_on_fd(
        fd,
        &mut io::stdout(),
        probe,
        mode,
        Duration::from_millis(2000),
    )
}

#[cfg(unix)]
pub fn detect_kitty_capabilities() -> (TerminalCapabilities, Option<LateProbeFilter>) {
    // Measure OSC 66 explicit-width (`w=2`) and text-sizing (`s=2`) advances
    // separately, query Kitty graphics support, query DEC color scheme
    // preference (CSI ? 996 n), and query OSC 11 background color in a single
    // round-trip before Crossterm initializes its event reader. Reading one
    // byte at a time stops immediately on the trailing CPR (`R`) byte so any
    // keyboard input arriving right after the probe stays in the terminal
    // buffer for Crossterm.
    let probe = b"\x1b[H\x1b]66;w=2; \x1b\\\x1b[6n\x1b[H\x1b]66;s=2;X\x1b\\\x1b_Gi=31,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\\x1b[?996n\x1b]11;?\x1b\\\x1b[6n";
    let Some((actor, late_filter)) = run_unix_probe(probe, ProbeMode::FullCapabilities) else {
        #[cfg(target_os = "macos")]
        {
            return (detect_text_sizing_only(), None);
        }
        #[cfg(not(target_os = "macos"))]
        {
            return (
                TerminalCapabilities {
                    theme: fallback_theme(),
                    ..TerminalCapabilities::PLAIN
                },
                None,
            );
        }
    };
    let colorfgbg = env::var("COLORFGBG").ok();
    let theme = resolve_theme(actor.dsr_theme, actor.osc11_theme, colorfgbg.as_deref());
    (
        TerminalCapabilities {
            sizing: actor.sizing,
            explicit_width: actor.explicit_width,
            graphics: actor.graphics,
            curly_underlines: true,
            theme,
        },
        late_filter,
    )
}

#[cfg(unix)]
pub fn detect_theme_capabilities() -> (TerminalTheme, Option<LateProbeFilter>) {
    let probe = b"\x1b[?996n\x1b]11;?\x1b\\\x1b[6n";
    let Some((actor, late_filter)) = run_unix_probe(probe, ProbeMode::ThemeOnly) else {
        return (fallback_theme(), None);
    };
    let colorfgbg = env::var("COLORFGBG").ok();
    let theme = resolve_theme(actor.dsr_theme, actor.osc11_theme, colorfgbg.as_deref());
    (theme, late_filter)
}

#[cfg(any(not(unix), target_os = "macos"))]
fn detect_text_sizing_only() -> TerminalCapabilities {
    let mut out = io::stdout();
    let theme = fallback_theme();
    if out.write_all(b"\x1b[H\x1b]66;w=2; \x1b\\").is_err() || out.flush().is_err() {
        return TerminalCapabilities {
            theme,
            ..TerminalCapabilities::PLAIN
        };
    }
    let explicit_width = matches!(crossterm::cursor::position(), Ok((2, 0)));
    if out.write_all(b"\x1b[H\x1b]66;s=2;X\x1b\\").is_err() || out.flush().is_err() {
        return TerminalCapabilities {
            explicit_width,
            curly_underlines: true,
            theme,
            ..TerminalCapabilities::PLAIN
        };
    }
    let sizing = matches!(crossterm::cursor::position(), Ok((2, 0)));
    TerminalCapabilities {
        sizing,
        explicit_width,
        graphics: false,
        curly_underlines: true,
        theme,
    }
}

#[cfg(not(unix))]
pub fn detect_kitty_capabilities() -> (TerminalCapabilities, Option<LateProbeFilter>) {
    (detect_text_sizing_only(), None)
}

#[cfg(not(unix))]
pub fn detect_theme_capabilities() -> (TerminalTheme, Option<LateProbeFilter>) {
    (fallback_theme(), None)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;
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
        let mut actor = crate::terminal::CapabilityProbeActor::new(
            crate::terminal::ProbeMode::FullCapabilities,
        );
        for chunk in [
            &b"ignored"[..],
            &b"\x1b[1;3R"[..],
            &b"\x1b"[..],
            &b"_Gi="[..],
            &b"31;OK\x1b"[..],
            &b"\\\x1b[1;3R"[..],
        ] {
            vt.parse(chunk, &mut actor);
        }
        assert!(actor.cprs_complete());
        assert!(actor.explicit_width);
        assert!(actor.sizing);
        assert!(actor.graphics);
        assert!(vt.is_ground());

        // Foot-like terminal: supports explicit width (`w=2`) without text
        // sizing (`s=2`) or Kitty graphics.
        let mut vt_w_only = vtparse::VTParser::new();
        let mut actor_w_only = crate::terminal::CapabilityProbeActor::new(
            crate::terminal::ProbeMode::FullCapabilities,
        );
        vt_w_only.parse(b"\x1b[1;3R\x1b[1;2R", &mut actor_w_only);
        assert!(actor_w_only.cprs_complete());
        assert!(actor_w_only.explicit_width);
        assert!(!actor_w_only.sizing);
        assert!(!actor_w_only.graphics);
        assert!(vt_w_only.is_ground());

        let mut vt_plain = vtparse::VTParser::new();
        let mut actor_plain = crate::terminal::CapabilityProbeActor::new(
            crate::terminal::ProbeMode::FullCapabilities,
        );
        vt_plain.parse(
            b"\x1b[1;1R\x1b_Gi=31;ENOTSUP\x1b\\\x1b[1;2R",
            &mut actor_plain,
        );
        assert!(actor_plain.cprs_complete());
        assert!(!actor_plain.explicit_width);
        assert!(!actor_plain.sizing);
        assert!(!actor_plain.graphics);
        assert!(vt_plain.is_ground());

        let mut vt_gfx_only = vtparse::VTParser::new();
        let mut actor_gfx_only = crate::terminal::CapabilityProbeActor::new(
            crate::terminal::ProbeMode::FullCapabilities,
        );
        vt_gfx_only.parse(b"\x1b[1;1R\x1b_Gi=31;OK\x9c\x1b[1;2R", &mut actor_gfx_only);
        assert!(actor_gfx_only.cprs_complete());
        assert!(!actor_gfx_only.explicit_width);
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
                explicit_width: true,
                graphics: false,
                curly_underlines: true,
                theme: crate::terminal::TerminalTheme::Dark,
            },
        );
        ed.images = crate::images::ImageStore::synchronous();
        let mut rendered_out = Vec::new();
        let mut saw_placeholder = false;
        let mut saw_scaled_heading = false;
        let _ = crate::editor::step_editor(
            &mut ed,
            crate::style::Size::new(60, 12),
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
                    &mut rendered_out,
                    crate::style::Size::new(60, 12),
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

    #[cfg(unix)]
    #[test]
    fn raw_late_probe_filter_consumes_dsr_osc11_apc_and_hands_off_cleanly() {
        use std::io::Read;
        use std::io::Write;
        use std::os::fd::OwnedFd;
        use std::os::unix::net::UnixStream;

        use crossterm::event::Event;
        use crossterm::event::KeyEvent;
        use crossterm::event::MouseButton;
        use crossterm::event::MouseEvent;
        use crossterm::event::MouseEventKind;

        use super::run_unix_probe_on_fd;
        use crate::terminal::raw_input::PendingProbes;
        use crate::terminal::raw_input::RawInputFd;
        use crate::terminal::raw_input::RawLateProbeReader;

        // 1. CPR arrives first; late CSI ? 997 ; 1 n, OSC 11, and Kitty APC
        //    arrive afterward, followed by user input. All late probe replies
        //    are consumed at the raw byte layer and the filter hands off right
        //    before the user's bytes so Crossterm never sees `CSI ? 997`.
        let (reader_sock, mut writer_sock) = UnixStream::pair().unwrap();
        let mut handoff_sock = reader_sock.try_clone().unwrap();
        let reader_fd = OwnedFd::from(reader_sock);
        writer_sock.write_all(b"\x1b[1;3R\x1b[1;3R").unwrap();
        let mut sink = Vec::new();
        let (actor, filter) = run_unix_probe_on_fd(
            RawInputFd::Owned(reader_fd),
            &mut sink,
            b"\x1b[H\x1b]66;w=2; \x1b\\\x1b[6n\x1b[H\x1b]66;s=2;X\x1b\\\x1b[?996n\x1b]11;?\x1b\\\x1b[6n",
            crate::terminal::ProbeMode::FullCapabilities,
            Duration::from_millis(500),
        )
        .expect("probe result");
        assert!(actor.cprs_complete());
        assert!(actor.explicit_width);
        assert!(actor.sizing);
        let mut filter = filter.expect("late filter active when replies are pending");
        assert!(filter.is_active());

        // Send all three late probe replies followed by `hi` + Ctrl-Q.
        writer_sock
            .write_all(b"\x1b[?997;1n\x1b]11;rgb:ffff/ffff/ffff\x1b\\\x1b_Gi=31;OK\x1b\\hi\x11")
            .unwrap();

        let mut handed_off = false;
        let ready = filter
            .poll(Duration::from_millis(200), |_t| {
                handed_off = true;
                Ok(true)
            })
            .unwrap();
        assert!(ready);
        // Late `CSI ? 997 ; 1 n` surfaces a Dark theme update immediately; the
        // subsequent `OSC 11` (Light) does NOT override DSR, and then APC
        // finishes and triggers handoff right before `hi\x11`.
        assert_eq!(
            filter.take_theme_update(),
            Some(crate::terminal::TerminalTheme::Dark)
        );
        let ready2 = filter
            .poll(Duration::from_millis(200), |_t| {
                handed_off = true;
                Ok(true)
            })
            .unwrap();
        assert!(ready2);
        assert_eq!(
            filter.take_theme_update(),
            None,
            "late OSC 11 must not override an already-received DSR theme"
        );
        assert!(
            handed_off,
            "filter must hand off immediately once all awaited replies arrive"
        );
        assert!(!filter.is_active());
        let mut remaining = [0u8; 3];
        handoff_sock.read_exact(&mut remaining).unwrap();
        assert_eq!(
            &remaining, b"hi\x11",
            "handoff must stop right after the last late reply and leave user bytes for Crossterm"
        );

        // 2. When one probe never replies (e.g. OSC 11 unsupported), the late
        //    `CSI ? 997 ; 2 n` is still consumed at the raw byte layer AND
        //    surfaces a Light theme update while user typing, Ctrl-Q, Kitty CSI
        //    u, arrows, tilde keys, UTF-8, SGR mouse, and bracketed paste all
        //    decode immediately without stalling.
        let (reader_sock2, mut writer_sock2) = UnixStream::pair().unwrap();
        let mut filter2 = super::LateProbeFilter::from_raw(RawLateProbeReader::new(
            RawInputFd::Owned(OwnedFd::from(reader_sock2)),
            vtparse::VTParser::new(),
            false,
            PendingProbes {
                apc: true,
                osc11: true,
                dsr: true,
                cpr: 0,
            },
            None,
            None,
        ));
        writer_sock2
            .write_all(
                b"\x1b[?997;2n\x1b_Gi=31;OK\x9c\
                  a\xc3\xa9\x11\x1b[113;5u\x1b[1;5D\x1b[5D\x1b[2D\x1b[3C\x1b[3~\x1b[5~\x1b[<0;5;3M\x1b[<0;5;3m\
                  \x1b[200~hello\n\x1b[31mred\x1b[0m\x1b[201~\x7f\r",
            )
            .unwrap();
        // First read consumes `\x1b[?997;2n` and surfaces the Light theme
        // update.
        let _ignored = filter2.read(|| panic!("must stay in raw mode")).unwrap();
        assert_eq!(
            filter2.take_theme_update(),
            Some(crate::terminal::TerminalTheme::Light)
        );
        let expected = vec![
            Event::Key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE)),
            Event::Key(KeyEvent::new(KeyCode::Char('\u{00e9}'), KeyModifiers::NONE)),
            Event::Key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL)),
            Event::Key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL)),
            Event::Key(KeyEvent::new(KeyCode::Left, KeyModifiers::CONTROL)),
            Event::Key(KeyEvent::new(KeyCode::Left, KeyModifiers::CONTROL)),
            Event::Key(KeyEvent::new(KeyCode::Left, KeyModifiers::SHIFT)),
            Event::Key(KeyEvent::new(KeyCode::Right, KeyModifiers::ALT)),
            Event::Key(KeyEvent::new(KeyCode::Delete, KeyModifiers::NONE)),
            Event::Key(KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE)),
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 4,
                row: 2,
                modifiers: KeyModifiers::NONE,
            }),
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column: 4,
                row: 2,
                modifiers: KeyModifiers::NONE,
            }),
            Event::Paste("hello\n\x1b[31mred\x1b[0m".into()),
            Event::Key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE)),
            Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        ];
        for exp in expected {
            let got = filter2
                .read(|| panic!("must decode in raw mode while OSC 11 is still awaited"))
                .unwrap();
            assert_eq!(got, exp);
        }
        let pending = filter2.pending().expect("still awaiting osc11");
        assert!(!pending.dsr, "CSI ? 997 ; 2 n must clear dsr");
        assert!(!pending.apc, "C1-terminated APC must clear apc");
        assert!(pending.osc11);

        // Now send the remaining late OSC 11 (Dark, BEL terminated) followed by
        // 'z': DSR (Light) already won so OSC 11 must not override it, and
        // handoff leaves 'z' untouched in the socket for Crossterm.
        writer_sock2
            .write_all(b"\x1b]11;rgb:1e1e/1e1e/2e2e\x07z")
            .unwrap();
        let mut fallback_called = false;
        let ev = filter2
            .read(|| {
                fallback_called = true;
                Ok(Event::Key(KeyEvent::new(
                    KeyCode::Char('z'),
                    KeyModifiers::NONE,
                )))
            })
            .unwrap();
        assert!(fallback_called);
        assert_eq!(filter2.take_theme_update(), None);
        assert!(!filter2.is_active());
        assert_eq!(
            ev,
            Event::Key(KeyEvent::new(KeyCode::Char('z'), KeyModifiers::NONE))
        );

        // 3. Partial mid-sequence timeout (`run_unix_probe` ends mid-CSI or
        //    mid-OSC or mid-APC ST) seamlessly completes in RawLateProbeReader
        //    using the live VTParser state without leaking trailing bytes.
        for (before_timeout, after_timeout) in [
            (&b"\x1b[?997;"[..], &b"1nX"[..]),
            (&b"\x1b]11;rgb:ff/ff"[..], &b"/ff\x1b\\X"[..]),
            (&b"\x1b_Gi=31;OK\x1b"[..], &b"\\X"[..]),
            (&b"\x1b[1;3"[..], &b"RX"[..]),
            (&b"\x1b"[..], &b"[?997;1nX"[..]),
        ] {
            let (r_sock, mut w_sock) = UnixStream::pair().unwrap();
            let mut parser = vtparse::VTParser::new();
            let mut probe_actor =
                crate::terminal::CapabilityProbeActor::new(crate::terminal::ProbeMode::ThemeOnly);
            parser.parse(before_timeout, &mut probe_actor);
            let partial_was_bare_esc = !parser.is_ground() && before_timeout == b"\x1b";
            let mut f = super::LateProbeFilter::from_raw(RawLateProbeReader::new(
                RawInputFd::Owned(OwnedFd::from(r_sock)),
                parser,
                partial_was_bare_esc,
                PendingProbes {
                    apc: true,
                    osc11: true,
                    dsr: true,
                    cpr: probe_actor
                        .expected_cprs()
                        .saturating_sub(probe_actor.cprs_seen),
                },
                probe_actor.dsr_theme,
                probe_actor.osc11_theme,
            ));
            w_sock.write_all(after_timeout).unwrap();
            let mut got = f
                .read(|| panic!("must stay in raw mode until 'X' is decoded"))
                .unwrap();
            if f.take_theme_update().is_some() {
                got = f
                    .read(|| panic!("must stay in raw mode until 'X' is decoded"))
                    .unwrap();
            }
            assert_eq!(
                got,
                Event::Key(KeyEvent::new(KeyCode::Char('X'), KeyModifiers::SHIFT))
            );
        }

        // 4. Bare Esc pressed during the late-probe window resolves after the
        //    short escape timeout without blocking.
        let (esc_r, mut esc_w) = UnixStream::pair().unwrap();
        let mut esc_filter = super::LateProbeFilter::from_raw(RawLateProbeReader::new(
            RawInputFd::Owned(OwnedFd::from(esc_r)),
            vtparse::VTParser::new(),
            false,
            PendingProbes {
                apc: false,
                osc11: false,
                dsr: true,
                cpr: 0,
            },
            None,
            None,
        ));
        esc_w.write_all(b"\x1b").unwrap();
        let ev = esc_filter
            .read(|| panic!("must decode bare Esc before handoff"))
            .unwrap();
        assert_eq!(
            ev,
            Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
        );

        // 5. Outstanding probes remain filtered without timing out into
        //    Crossterm, and closing the stream hands off cleanly.
        let (eof_r, eof_w) = UnixStream::pair().unwrap();
        let mut eof_filter = super::LateProbeFilter::from_raw(RawLateProbeReader::new(
            RawInputFd::Owned(OwnedFd::from(eof_r)),
            vtparse::VTParser::new(),
            false,
            PendingProbes {
                apc: false,
                osc11: true,
                dsr: true,
                cpr: 0,
            },
            None,
            None,
        ));
        assert!(
            !eof_filter
                .poll(Duration::from_millis(20), |_| panic!("must not hand off"))
                .unwrap()
        );
        assert!(eof_filter.is_active());
        drop(eof_w);
        let mut saw_handoff = false;
        let ev = eof_filter
            .read(|| {
                saw_handoff = true;
                Ok(Event::Key(KeyEvent::new(
                    KeyCode::Char('q'),
                    KeyModifiers::CONTROL,
                )))
            })
            .unwrap();
        assert!(saw_handoff);
        assert!(!eof_filter.is_active());
        assert_eq!(
            ev,
            Event::Key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL))
        );

        // 6. End-to-end: CPR arrives before a light theme report (both DSR and
        //    OSC 11 cases); `step_editor_with_theme` wakes from idle and
        //    updates `editor.theme` from Dark to Light even when no key is
        //    pressed.
        for late_theme_reply in [
            &b"\x1b[?997;2n"[..],
            &b"\x1b]11;rgb:ffff/ffff/ffff\x1b\\"[..],
        ] {
            let (r_sock, mut w_sock) = UnixStream::pair().unwrap();
            w_sock.write_all(b"\x1b[1;3R").unwrap();
            let mut probe_sink = Vec::new();
            let (probe_actor, late) = run_unix_probe_on_fd(
                RawInputFd::Owned(OwnedFd::from(r_sock)),
                &mut probe_sink,
                b"\x1b[?996n\x1b]11;?\x1b\\\x1b[6n",
                crate::terminal::ProbeMode::ThemeOnly,
                Duration::from_millis(200),
            )
            .unwrap();
            let initial_theme =
                super::resolve_theme(probe_actor.dsr_theme, probe_actor.osc11_theme, None);
            assert_eq!(initial_theme, crate::terminal::TerminalTheme::Dark);
            let late_cell = std::cell::RefCell::new(late.expect("late filter"));
            let mut ed = crate::editor::Editor::with_capabilities(
                vec![Tab::new("math.md".into(), Document::new("$$x$$\n".into()))],
                crate::terminal::TerminalCapabilities {
                    sizing: true,
                    explicit_width: true,
                    graphics: true,
                    curly_underlines: true,
                    theme: initial_theme,
                },
            );
            ed.images = crate::images::ImageStore::synchronous();
            // Deliver the late light-theme report right after frame 0 draws
            // (while the editor is idle with no user keystrokes).
            let mut drawn_theme = crate::terminal::TerminalTheme::Dark;
            let quit = crate::editor::step_editor_with_theme(
                &mut ed,
                crate::style::Size::new(60, 10),
                |editor, _page, _top, _w, _h, _bar| {
                    drawn_theme = editor.theme;
                    w_sock.write_all(late_theme_reply).unwrap();
                    Ok(())
                },
                |t| late_cell.borrow_mut().poll(t, |_| Ok(false)),
                || {
                    late_cell
                        .borrow_mut()
                        .read(|| panic!("late theme reply must wake without user input"))
                },
                || late_cell.borrow_mut().take_theme_update(),
                Instant::now,
            )
            .unwrap();
            assert!(!quit);
            assert_eq!(drawn_theme, crate::terminal::TerminalTheme::Dark);
            assert_eq!(
                ed.theme,
                crate::terminal::TerminalTheme::Light,
                "late theme report must update editor.theme even when idle"
            );
        }
        // 7. When a 2-CPR FullCapabilities probe times out with 0 CPRs, the
        //    late filter consumes both late CPRs before handing off right
        //    before user input.
        let (r_cpr, mut w_cpr) = UnixStream::pair().unwrap();
        let mut cpr_handoff = r_cpr.try_clone().unwrap();
        let mut cpr_sink = Vec::new();
        let (cpr_actor, cpr_late) = run_unix_probe_on_fd(
            RawInputFd::Owned(OwnedFd::from(r_cpr)),
            &mut cpr_sink,
            b"\x1b[H\x1b]66;w=2; \x1b\\\x1b[6n\x1b[H\x1b]66;s=2;X\x1b\\\x1b[6n",
            crate::terminal::ProbeMode::FullCapabilities,
            Duration::from_millis(20),
        )
        .unwrap();
        assert_eq!(cpr_actor.cprs_seen, 0);
        let mut cpr_filter = cpr_late.expect("late filter active after CPR timeout");
        assert_eq!(cpr_filter.pending().unwrap().cpr, 2);
        w_cpr
            .write_all(
                b"\x1b[1;3R\x1b_Gi=31;OK\x1b\\\x1b[?997;1n\x1b]11;rgb:00/00/00\x1b\\\x1b[1;3Rk",
            )
            .unwrap();
        let mut handed_off_after_two = false;
        assert!(
            cpr_filter
                .poll(Duration::from_millis(200), |_| {
                    handed_off_after_two = true;
                    Ok(true)
                })
                .unwrap()
        );
        assert_eq!(
            cpr_filter.take_theme_update(),
            Some(crate::terminal::TerminalTheme::Dark)
        );
        assert!(
            cpr_filter
                .poll(Duration::from_millis(200), |_| {
                    handed_off_after_two = true;
                    Ok(true)
                })
                .unwrap()
        );
        assert!(handed_off_after_two);
        assert!(!cpr_filter.is_active());
        let mut next_byte = [0u8; 1];
        cpr_handoff.read_exact(&mut next_byte).unwrap();
        assert_eq!(&next_byte, b"k");
    }

    #[test]
    fn theme_probe_parses_dsr_color_scheme_osc11_and_colorfgbg() {
        use super::parse_osc_rgb;
        use super::resolve_theme;
        use super::theme_from_colorfgbg;
        use super::theme_from_rgb;
        use crate::terminal::TerminalTheme;

        // 1. CSI ? 997 ; 1 n (dark) and CSI ? 997 ; 2 n (light) via vtparse.
        let mut vt_dark = vtparse::VTParser::new();
        let mut actor_dark =
            crate::terminal::CapabilityProbeActor::new(crate::terminal::ProbeMode::ThemeOnly);
        for chunk in [&b"\x1b[?997;"[..], &b"1n\x1b[1;2R"[..]] {
            vt_dark.parse(chunk, &mut actor_dark);
        }
        assert_eq!(actor_dark.dsr_theme, Some(TerminalTheme::Dark));
        assert!(actor_dark.cprs_complete());

        let mut vt_light = vtparse::VTParser::new();
        let mut actor_light =
            crate::terminal::CapabilityProbeActor::new(crate::terminal::ProbeMode::ThemeOnly);
        vt_light.parse(b"\x1b[?997;2n\x1b[1;2R", &mut actor_light);
        assert_eq!(actor_light.dsr_theme, Some(TerminalTheme::Light));

        // 2. OSC 11 background RGB replies (ST and BEL terminators, 4-digit and
        //    2-digit hex, #RRGGBB).
        let mut vt_osc_light = vtparse::VTParser::new();
        let mut actor_osc_light =
            crate::terminal::CapabilityProbeActor::new(crate::terminal::ProbeMode::ThemeOnly);
        vt_osc_light.parse(
            b"\x1b]11;rgb:fdfd/f6f6/e3e3\x1b\\\x1b[1;2R",
            &mut actor_osc_light,
        );
        assert_eq!(actor_osc_light.osc11_theme, Some(TerminalTheme::Light));

        let mut vt_osc_dark = vtparse::VTParser::new();
        let mut actor_osc_dark =
            crate::terminal::CapabilityProbeActor::new(crate::terminal::ProbeMode::ThemeOnly);
        vt_osc_dark.parse(
            b"\x1b]11;rgb:1e1e/1e1e/2e2e\x07\x1b[1;2R",
            &mut actor_osc_dark,
        );
        assert_eq!(actor_osc_dark.osc11_theme, Some(TerminalTheme::Dark));

        let (r, g, b) = parse_osc_rgb(b"#ffffff").expect("hex rgb");
        assert_eq!(theme_from_rgb(r, g, b), TerminalTheme::Light);
        let (r, g, b) = parse_osc_rgb(b"rgb:00/2b/36").expect("2-digit rgb");
        assert_eq!(theme_from_rgb(r, g, b), TerminalTheme::Dark);
        let (r, g, b) = parse_osc_rgb(b"rgba:ff/ff/ff/ff").expect("rgba");
        assert_eq!(theme_from_rgb(r, g, b), TerminalTheme::Light);
        assert!(parse_osc_rgb(b"not-a-color").is_none());

        // 3. Precedence: DSR color scheme > OSC 11 > COLORFGBG > Dark default.
        assert_eq!(
            resolve_theme(
                Some(TerminalTheme::Light),
                Some(TerminalTheme::Dark),
                Some("15;0"),
            ),
            TerminalTheme::Light
        );
        assert_eq!(
            resolve_theme(None, Some(TerminalTheme::Light), Some("15;0")),
            TerminalTheme::Light
        );
        assert_eq!(
            resolve_theme(None, None, Some("0;15")),
            TerminalTheme::Light
        );
        assert_eq!(resolve_theme(None, None, Some("15;0")), TerminalTheme::Dark);
        assert_eq!(resolve_theme(None, None, None), TerminalTheme::Dark);
        assert_eq!(
            theme_from_colorfgbg(Some("0;7")),
            Some(TerminalTheme::Light)
        );
        assert_eq!(
            theme_from_colorfgbg(Some("15;8")),
            Some(TerminalTheme::Dark)
        );
        assert_eq!(theme_from_colorfgbg(Some("bad")), None);
    }
}
